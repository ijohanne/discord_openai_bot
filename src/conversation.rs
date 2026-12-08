use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crate::confirmation::Proposal;
use serde_json::{Value, json};

use crate::{mcp::trim_bytes, workflow::App};

const LIFETIME: Duration = Duration::from_secs(10 * 60);
const MAX_CONVERSATIONS: usize = 256;
const MAX_EXCHANGES: usize = 3;
const MAX_TEXT_BYTES: usize = 4096;

#[derive(Clone, Copy)]
pub struct DiscordTurn<'a> {
    pub quote: Option<&'a str>,
    pub channel: u64,
    pub message: u64,
    pub parent: Option<u64>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Scope {
    pub revision: u64,
    pub guild: Option<u64>,
    pub prompt_version: i64,
    pub groups: Vec<String>,
    pub tools: Vec<(String, String, bool)>,
}

type ConversationKey = (u64, u64);

pub struct PendingTurn {
    key: ConversationKey,
    message: u64,
    scope: Scope,
    used_history: bool,
    input: String,
    history: VecDeque<Exchange>,
    pub proposal: Option<Arc<Proposal>>,
}

#[derive(Clone)]
struct Exchange {
    input: String,
    reply: String,
}

struct Conversation {
    scope: Scope,
    expires: Instant,
    key: ConversationKey,
    deliveries: Vec<u64>,
    proposal: Option<Arc<Proposal>>,
    exchanges: VecDeque<Exchange>,
}

#[derive(Default)]
struct State {
    revision: u64,
    entries: HashMap<u64, Conversation>,
}

impl State {
    fn prune(&mut self, now: Instant) {
        self.entries.retain(|_, entry| entry.expires > now);
    }
}

#[derive(Default)]
pub struct Conversations(Mutex<State>);

impl Conversations {
    pub fn revision(&self) -> u64 {
        self.0.lock().expect("lock conversations").revision
    }

    pub fn invalidate(&self) {
        let mut state = self.0.lock().expect("lock conversations");
        state.revision = state.revision.wrapping_add(1);
        state.entries.clear();
    }

    pub fn begin(
        &self,
        user: u64,
        turn: DiscordTurn<'_>,
        scope: Scope,
        input: &str,
    ) -> (Vec<Value>, PendingTurn) {
        let key = (turn.channel, user);
        let mut state = self.0.lock().expect("lock conversations");
        state.prune(Instant::now());
        let previous = state
            .entries
            .iter()
            .filter(|(id, entry)| {
                entry.key == key
                    && **id < turn.message
                    && entry.scope == scope
                    && state.revision == scope.revision
                    && turn.parent.is_none_or(|id| entry.deliveries.contains(&id))
            })
            .max_by_key(|(id, _)| **id)
            .map(|(_, entry)| entry);
        let mut history: Vec<_> = previous
            .into_iter()
            .flat_map(|entry| entry.exchanges.iter())
            .flat_map(|exchange| {
                [
                    json!({"role": "user", "content": exchange.input}),
                    json!({"role": "assistant", "content": exchange.reply}),
                ]
            })
            .collect();
        let mut exchanges = previous.map(|e| e.exchanges.clone()).unwrap_or_default();
        if history.is_empty()
            && turn.parent.is_some()
            && let Some(text) = turn.quote.filter(|t| !t.is_empty())
        {
            let quote = trim_bytes(text, MAX_TEXT_BYTES);
            history.push(json!({"role":"assistant","content":quote}));
            exchanges.push_back(Exchange {
                input: "Referenced Discord message".into(),
                reply: quote,
            });
        }
        let pending = PendingTurn {
            key,
            message: turn.message,
            scope,
            used_history: !history.is_empty(),
            input: trim_bytes(input, MAX_TEXT_BYTES),
            history: exchanges,
            proposal: None,
        };
        (history, pending)
    }

    pub fn can_deliver(&self, turn: &PendingTurn) -> bool {
        (!turn.used_history && turn.proposal.is_none()) || self.revision() == turn.scope.revision
    }

    pub fn referenced_scope(&self, user: u64, channel: u64, parent: u64) -> Option<Option<u64>> {
        let state = self.0.lock().expect("lock conversations");
        state
            .entries
            .values()
            .find(|e| {
                e.key == (channel, user)
                    && e.expires > Instant::now()
                    && e.deliveries.contains(&parent)
            })
            .map(|e| e.scope.guild)
    }

    pub fn proposal(&self, turn: &PendingTurn, parent: u64) -> Option<Arc<Proposal>> {
        let state = self.0.lock().expect("lock conversations");
        state
            .entries
            .values()
            .find(|e| {
                e.key == turn.key
                    && e.scope == turn.scope
                    && e.expires > Instant::now()
                    && e.deliveries.contains(&parent)
            })?
            .proposal
            .clone()
    }

    pub fn remember(&self, mut turn: PendingTurn, reply: &str, deliveries: Vec<u64>) {
        let mut state = self.0.lock().expect("lock conversations");
        if state.revision != turn.scope.revision {
            return;
        }
        let now = Instant::now();
        state.prune(now);
        if state.entries.len() >= MAX_CONVERSATIONS
            && let Some(oldest) = state
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.expires)
                .map(|(id, _)| *id)
        {
            state.entries.remove(&oldest);
        }
        if turn.history.len() == MAX_EXCHANGES {
            turn.history.pop_front();
        }
        turn.history.push_back(Exchange {
            input: turn.input,
            reply: trim_bytes(reply, MAX_TEXT_BYTES),
        });
        state.entries.insert(
            turn.message,
            Conversation {
                scope: turn.scope,
                expires: now + LIFETIME,
                key: turn.key,
                deliveries,
                proposal: turn.proposal,
                exchanges: turn.history,
            },
        );
    }
}

pub async fn expire(app: Arc<App>) {
    let mut timer = tokio::time::interval(Duration::from_secs(30));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        timer.tick().await;
        app.conversations
            .0
            .lock()
            .expect("lock conversations")
            .prune(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn begin(cache: &Conversations, message: u64) -> (Vec<Value>, PendingTurn) {
        cache.begin(
            7,
            DiscordTurn {
                channel: 9,
                message,
                parent: None,
                quote: None,
            },
            Scope {
                revision: cache.revision(),
                prompt_version: 1,
                guild: None,
                groups: Vec::new(),
                tools: Vec::new(),
            },
            "A question",
        )
    }

    #[test]
    fn invalidation_discards_history_and_prevents_pending_turns_from_restoring_it() {
        let cache = Conversations::default();
        let (_, first) = begin(&cache, 1);
        cache.remember(first, "First reply", vec![]);
        let (history, pending) = begin(&cache, 2);
        assert_eq!(history.len(), 2);
        assert!(cache.can_deliver(&pending));

        cache.invalidate();
        assert!(!cache.can_deliver(&pending));
        cache.remember(
            pending,
            "Reply generated under the old access policy",
            vec![],
        );
        assert!(begin(&cache, 3).0.is_empty());
    }

    #[test]
    fn histories_expire_and_out_of_order_deliveries_do_not_restore_older_turns() {
        let cache = Conversations::default();
        let (_, older) = begin(&cache, 1);
        let (_, newer) = begin(&cache, 2);
        cache.remember(newer, "Newer reply", vec![]);
        cache.remember(older, "Slow older reply", vec![]);
        let (history, _) = begin(&cache, 3);
        assert_eq!(history.len(), 2);
        assert_eq!(history[1]["content"], "Newer reply");

        cache.0.lock().unwrap().prune(Instant::now() + LIFETIME);
        assert!(begin(&cache, 4).0.is_empty());
    }
}
