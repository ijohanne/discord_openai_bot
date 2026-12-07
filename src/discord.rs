use std::{
    borrow::Cow,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};

mod format;
pub(crate) use format::render_markdown;

use reqwest::{Method, RequestBuilder, StatusCode};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use twilight_gateway::{Event, EventTypeFlags, Intents, Shard, ShardId, ShardState, StreamExt};
use twilight_model::channel::{Message, message::MessageType};

use crate::{
    access::Requester,
    channels::ChannelKey,
    config::{Config, Result},
    conversation::DiscordTurn,
    db::Attempt,
    db::Db,
    reports::Program,
    schedules::{no_post_reason, normalize_report_alias},
    workflow::{Answer, App, MODEL_OUTPUT_LIMIT, MODEL_TRANSPORT_LIMIT, REPLY_TIMED_OUT},
};

const CONTEXT_CHANGED: &str = "Conversation access changed while processing";
const TYPING_DELAY: Duration = Duration::from_secs(1);
const TYPING_REFRESH: Duration = Duration::from_secs(8);

#[derive(Default)]
pub struct Gateway(AtomicU8);

impl Gateway {
    fn update(&self, state: ShardState) {
        let value = match state {
            ShardState::Active => 1,
            ShardState::FatallyClosed => 2,
            ShardState::Disconnected { .. } | ShardState::Identifying | ShardState::Resuming => 0,
        };
        self.0.store(value, Ordering::Relaxed);
    }

    pub fn status(&self) -> (&'static str, &'static str) {
        match self.0.load(Ordering::Relaxed) {
            1 => ("Connected", "good"),
            2 => ("Gateway rejected the connection", "bad"),
            _ => ("Connecting", "pending"),
        }
    }
}

pub async fn listen(app: Arc<App>) {
    let mut shard = Shard::new(
        ShardId::ONE,
        app.secrets.get("DISCORD_BOT_TOKEN").to_owned(),
        Intents::GUILD_MESSAGES | Intents::DIRECT_MESSAGES,
    );
    let mut bot_id = None;
    let flags = EventTypeFlags::READY | EventTypeFlags::RESUMED | EventTypeFlags::MESSAGE_CREATE;
    while let Some(event) = shard.next_event(flags).await {
        app.gateway.update(shard.state());
        match event {
            Ok(Event::Ready(ready)) => bot_id = Some(ready.user.id.get()),
            Ok(Event::MessageCreate(message)) => {
                let Some(bot_id) = bot_id else { continue };
                if let Some((requester, input)) =
                    permitted_input(&app.config, &app.db, &message, bot_id).await
                {
                    let app = Arc::clone(&app);
                    let id = message.id.get();
                    let channel = message.channel_id.get();
                    let guild = message.guild_id.map(|id| id.get());
                    let attempt = match app.db.begin_reply(id).await {
                        Ok(Some(attempt)) => attempt,
                        Ok(None) => continue,
                        Err(_) => {
                            eprintln!("Could not claim a Discord mention in SQLite.");
                            continue;
                        }
                    };
                    if let Ok(permit) = Arc::clone(&app.slots).try_acquire_owned() {
                        tokio::spawn(async move {
                            let _permit = permit;
                            process(&app, attempt, (guild, channel), id, input, requester).await;
                        });
                    } else {
                        capture_research_question(&app, attempt.id, requester, &input).await;
                        finish(&app, attempt.id, Some("Reply concurrency limit reached")).await;
                    }
                }
            }
            _ => {}
        }
    }
    app.gateway.update(ShardState::FatallyClosed);
    eprintln!("Discord gateway stopped. Check the bot token and application settings.");
}

async fn permitted_input(
    config: &Config,
    db: &Db,
    message: &Message,
    bot_id: u64,
) -> Option<(Requester, String)> {
    if message.author.bot
        || message.author.id.get() == bot_id
        || message.webhook_id.is_some()
        || !matches!(message.kind, MessageType::Regular | MessageType::Reply)
    {
        return None;
    }
    let requester = Requester::Discord {
        user_id: message.author.id.get(),
        channel: message.guild_id.map(|guild| ChannelKey {
            guild: guild.get(),
            channel: message.channel_id.get(),
        }),
    };
    let input = match message.guild_id {
        Some(guild) => {
            if !message
                .mentions
                .iter()
                .any(|mention| mention.id.get() == bot_id)
                || !db
                    .replies_enabled(
                        config,
                        ChannelKey {
                            guild: guild.get(),
                            channel: message.channel_id.get(),
                        },
                    )
                    .await
                    .ok()?
            {
                return None;
            }
            explicit_input(&message.content, bot_id)?
        }
        None if db.membership(requester).await.ok()?.can_dm => {
            explicit_input(&message.content, bot_id)
                .unwrap_or_else(|| message.content.trim().to_owned())
        }
        None => return None,
    };
    Some((requester, input))
}

fn explicit_input(content: &str, bot_id: u64) -> Option<String> {
    let regular = format!("<@{bot_id}>");
    let nickname = format!("<@!{bot_id}>");
    if !content.contains(&regular) && !content.contains(&nickname) {
        return None;
    }
    let input = content.replace(&regular, "").replace(&nickname, "");
    Some(input.trim().to_owned())
}

pub(crate) async fn process(
    app: &App,
    attempt: Attempt,
    (guild, channel): (Option<u64>, u64),
    message: u64,
    input: String,
    requester: Requester,
) {
    let captured = capture_research_question(app, attempt.id, requester, &input).await;
    let answer = async {
        if input.is_empty() {
            return Ok(Answer {
                text: "What would you like to ask?".to_owned(),
                pending_turn: None,
            });
        }
        match report_reply(app, &attempt, &input, requester).await {
            Ok(Some(text)) => Ok(Answer {
                text,
                pending_turn: None,
            }),
            Ok(None) => {
                app.answer_discord(
                    &attempt,
                    &input,
                    requester,
                    DiscordTurn { channel, message },
                )
                .await
            }
            Err(reason) => Err(reason),
        }
    };
    tokio::pin!(answer);
    let answer = tokio::select! {
        answer = &mut answer => answer,
        () = show_typing(app, guild, channel, requester) => answer.await,
    };
    if let Err(reason) = reply_access(app, guild, channel, requester).await {
        finish(app, attempt.id, Some(reason)).await;
        return;
    }
    let nonce = message.to_string();
    let answer = answer.and_then(|answer| {
        if let Some(turn) = &answer.pending_turn
            && !app.conversations.can_deliver(turn)
        {
            return Err(CONTEXT_CHANGED);
        }
        Ok(answer)
    });
    match answer {
        Ok(answer) => {
            let delivery = post(app, channel, &nonce, &answer.text).await;
            if captured && let Ok(rendered) = &delivery {
                crate::telemetry::capture_reply(&app.db, &app.secrets, attempt.id, rendered).await;
            }
            if let Ok(ref rendered) = delivery
                && let Some(turn) = answer.pending_turn
            {
                app.conversations.remember(turn, rendered);
            }
            finish(app, attempt.id, delivery.err()).await;
        }
        Err(reason) => {
            finish(app, attempt.id, Some(reason)).await;
            let message = match reason {
                MODEL_OUTPUT_LIMIT => {
                    "I ran out of room for that answer. Try asking for a shorter answer."
                }
                MODEL_TRANSPORT_LIMIT => {
                    "The AI returned more data than I could read. Try narrowing the report or question."
                }
                REPLY_TIMED_OUT => {
                    "I ran out of time while working on that. Try a smaller report or a narrower question."
                }
                CONTEXT_CHANGED => "My access changed while I was answering. Please ask again.",
                _ => "I couldn’t complete that request. Please try again.",
            };
            let delivery = post(app, channel, &nonce, message).await;
            if captured && let Ok(rendered) = delivery {
                crate::telemetry::capture_reply(&app.db, &app.secrets, attempt.id, &rendered).await;
            }
        }
    }
}

async fn capture_research_question(
    app: &App,
    attempt: i64,
    requester: Requester,
    input: &str,
) -> bool {
    let Requester::Discord {
        channel: Some(key), ..
    } = requester
    else {
        return false;
    };
    if input.trim().is_empty() || !app.config.captures_research(key) {
        return false;
    }
    crate::telemetry::capture_question(&app.db, &app.secrets, attempt, input).await
}

async fn reply_access(
    app: &App,
    guild: Option<u64>,
    channel: u64,
    requester: Requester,
) -> Result<()> {
    if requester.direct() && !app.db.membership(requester).await?.can_dm {
        return Err("Direct message access was revoked");
    }
    if let Some(guild) = guild
        && !app
            .db
            .replies_enabled(&app.config, ChannelKey { guild, channel })
            .await?
    {
        return Err("Replies were disabled for this channel");
    }
    Ok(())
}

async fn show_typing(app: &App, guild: Option<u64>, channel: u64, requester: Requester) {
    let path = format!("/channels/{channel}/typing");
    let mut timer =
        tokio::time::interval_at(tokio::time::Instant::now() + TYPING_DELAY, TYPING_REFRESH);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        timer.tick().await;
        if reply_access(app, guild, channel, requester).await.is_err() {
            return;
        }
        let response = request(app, Method::POST, &path)
            .timeout(Duration::from_secs(3))
            .send()
            .await;
        // Typing is best effort. A rejected request should not keep hitting Discord.
        if !response.is_ok_and(|response| response.status().is_success()) {
            return;
        }
    }
}

async fn report_reply(
    app: &App,
    attempt: &Attempt,
    input: &str,
    requester: Requester,
) -> Result<Option<String>> {
    let Requester::Discord { user_id, channel } = requester else {
        return Ok(None);
    };
    let input = input.trim_end_matches(['?', '!', '.']).to_ascii_lowercase();
    let explicit = input.strip_prefix("report ");
    let list = matches!(input.as_str(), "report" | "reports" | "list reports");
    let alias = if let Some(name) = explicit {
        normalize_report_alias(name)
    } else if list {
        None
    } else {
        let name = [
            "can you show me ",
            "can you show ",
            "show me ",
            "show ",
            "run ",
        ]
        .iter()
        .find_map(|prefix| input.strip_prefix(prefix))
        .unwrap_or(&input);
        let name = name.strip_prefix("the ").unwrap_or(name);
        normalize_report_alias(name.strip_suffix(" report").unwrap_or(name))
    };
    let requester = Requester::Report { user_id, channel };
    if let Some(alias) = &alias
        && let Some(program) = app.db.report_program(alias).await?
    {
        return answer_report(app, attempt, program, requester)
            .await
            .map(Some);
    }
    if !list && explicit.is_none() {
        return Ok(None);
    }
    let all = app.db.report_aliases().await?;
    if all.is_empty() {
        return Ok(Some("There are no saved report prompts yet.".into()));
    }
    let matches: Vec<_> = alias
        .iter()
        .flat_map(|alias| all.iter().filter(move |name| name.starts_with(alias)))
        .collect();
    if let [matched] = matches.as_slice()
        && let Some(program) = app.db.report_program(matched).await?
    {
        return answer_report(app, attempt, program, requester)
            .await
            .map(Some);
    }
    let heading = if list {
        "Saved reports"
    } else if matches.is_empty() {
        "No match. Saved reports"
    } else {
        "Which report did you mean?"
    };
    let aliases = if matches.is_empty() {
        all.iter().collect()
    } else {
        matches
    };
    let choices = aliases
        .iter()
        .map(|name| format!("- `report {name}`"))
        .collect::<Vec<_>>()
        .join("\n");
    Ok(Some(format!("**{heading}**\n{choices}")))
}

async fn answer_report(
    app: &App,
    attempt: &Attempt,
    program: Program,
    requester: Requester,
) -> Result<String> {
    let text = program.run(app, attempt, requester).await?;
    if let Some(reason) = no_post_reason(&text) {
        return Ok(if reason.is_empty() {
            "Report skipped.".into()
        } else {
            format!("Report skipped. {reason}")
        });
    }
    Ok(text)
}

pub async fn finish(app: &App, id: i64, failure: Option<&'static str>) {
    if app.db.finish(id, failure).await.is_err() {
        eprintln!("Could not finalize an attempt in SQLite.");
    }
}

fn reply_body(nonce: &str, content: &str) -> Value {
    // A native Discord reply requires Read Message History. Send an in-channel answer.
    json!({
        "content": content,
        "allowed_mentions": {"parse": [], "users": [], "roles": [], "replied_user": false},
        "flags": 4,
        "nonce": nonce,
        "enforce_nonce": true
    })
}

fn request(app: &App, method: Method, path: &str) -> RequestBuilder {
    app.http
        .request(method, format!("{}{path}", app.discord_url))
        .header(
            "Authorization",
            format!("Bot {}", app.secrets.get("DISCORD_BOT_TOKEN")),
        )
        .header(
            "User-Agent",
            concat!(
                "DiscordBot (discord-ai-bot, ",
                env!("CARGO_PKG_VERSION"),
                ")"
            ),
        )
        .timeout(Duration::from_secs(8))
}

#[derive(Deserialize, Serialize)]
pub struct DirectoryEntry {
    id: String,
    name: String,
}

#[derive(Deserialize)]
struct DiscordChannel {
    id: String,
    guild_id: Option<String>,
    name: Option<String>,
    #[serde(rename = "type")]
    kind: Option<u8>,
}

#[derive(Deserialize)]
struct DiscordMember {
    nick: Option<String>,
    user: DiscordUser,
}

#[derive(Deserialize)]
struct DiscordUser {
    id: String,
    username: String,
    global_name: Option<String>,
    #[serde(default)]
    bot: bool,
}

impl DiscordUser {
    fn directory_entry(self, nickname: Option<String>) -> DirectoryEntry {
        let display = nickname
            .or(self.global_name)
            .filter(|name| name != &self.username);
        DirectoryEntry {
            id: self.id,
            name: match display {
                Some(display) => format!("{display} (@{})", self.username),
                None => format!("@{}", self.username),
            },
        }
    }
}

async fn directory_get<T: DeserializeOwned>(request: RequestBuilder) -> Result<T> {
    let response = request
        .send()
        .await
        .map_err(|_| "Could not reach Discord. Try again.")?;
    match response.status() {
        status if status.is_success() => {}
        StatusCode::TOO_MANY_REQUESTS => {
            return Err("Discord is rate limiting requests. Try again shortly.");
        }
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND => {
            return Err("The bot does not have access to this Discord resource.");
        }
        _ => return Err("Discord could not complete the request. Try again."),
    }
    response
        .json()
        .await
        .map_err(|_| "Discord returned an invalid response.")
}

fn named_entries(app: &App, mut entries: Vec<DirectoryEntry>) -> Vec<DirectoryEntry> {
    for entry in &mut entries {
        entry.name = app.secrets.redact(&entry.name);
    }
    entries.sort_by_cached_key(|entry| entry.name.to_lowercase());
    entries
}

pub async fn servers(app: &App) -> Result<Vec<DirectoryEntry>> {
    let mut entries = Vec::new();
    let mut after = None;
    loop {
        let path = match after {
            Some(id) => format!("/users/@me/guilds?limit=200&after={id}"),
            None => "/users/@me/guilds?limit=200".to_owned(),
        };
        let page: Vec<DirectoryEntry> = directory_get(request(app, Method::GET, &path)).await?;
        let next = page
            .iter()
            .filter_map(|entry| entry.id.parse::<u64>().ok())
            .max();
        let complete = page.len() < 200;
        entries.extend(page);
        if complete {
            return Ok(named_entries(app, entries));
        }
        after = Some(
            next.filter(|id| *id > after.unwrap_or(0))
                .ok_or("Discord returned an invalid server list.")?,
        );
    }
}

pub async fn channels(app: &App, guild: u64) -> Result<Vec<DirectoryEntry>> {
    let channels: Vec<DiscordChannel> = directory_get(request(
        app,
        Method::GET,
        &format!("/guilds/{guild}/channels"),
    ))
    .await?;
    let entries = channels
        .into_iter()
        .filter_map(|channel| {
            if !matches!(channel.kind, Some(0 | 5)) {
                return None;
            }
            Some(DirectoryEntry {
                id: channel.id,
                name: format!("#{}", channel.name?),
            })
        })
        .collect();
    Ok(named_entries(app, entries))
}

pub async fn members(app: &App, guild: u64, query: &str) -> Result<Vec<DirectoryEntry>> {
    let params = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("query", query)
        .append_pair("limit", "25")
        .finish();
    let path = format!("/guilds/{guild}/members/search?{params}");
    let members: Vec<DiscordMember> = directory_get(request(app, Method::GET, &path)).await?;
    let entries = members
        .into_iter()
        .filter(|member| !member.user.bot)
        .map(|member| member.user.directory_entry(member.nick))
        .collect();
    Ok(named_entries(app, entries))
}

pub async fn member_name(app: &App, id: u64) -> Result<DirectoryEntry> {
    let user: DiscordUser =
        directory_get(request(app, Method::GET, &format!("/users/{id}"))).await?;
    let mut entry = user.directory_entry(None);
    entry.name = app.secrets.redact(&entry.name);
    Ok(entry)
}

async fn get_channel(app: &App, key: ChannelKey) -> Result<DiscordChannel> {
    let reply: DiscordChannel = directory_get(request(
        app,
        Method::GET,
        &format!("/channels/{}", key.channel),
    ))
    .await?;
    if reply.guild_id.as_deref().and_then(|id| id.parse().ok()) != Some(key.guild)
        || reply.id.parse().ok() != Some(key.channel)
    {
        return Err("The target channel is not in the saved Discord server");
    }
    Ok(reply)
}

pub async fn verify_channel(app: &App, key: ChannelKey) -> Result<()> {
    get_channel(app, key).await.map(|_| ())
}

pub async fn channel_label(app: &App, key: ChannelKey) -> Result<String> {
    let channel = get_channel(app, key).await?;
    if !matches!(channel.kind, Some(0 | 5)) {
        return Err("Choose a Discord text or announcement channel.");
    }
    let name = channel
        .name
        .ok_or("Discord returned a channel without a name.")?;
    Ok(format!("#{}", app.secrets.redact(&name)))
}

pub async fn post<'a>(
    app: &App,
    channel: u64,
    nonce: &str,
    content: &'a str,
) -> Result<Cow<'a, str>> {
    let path = format!("/channels/{channel}/messages");
    let rendered = render_markdown(content);
    for (index, part) in message_parts(&rendered, app.config.limits.max_reply_chars).enumerate() {
        let body = if index == 0 {
            reply_body(nonce, part)
        } else {
            reply_body(&format!("{nonce}.{index:x}"), part)
        };
        post_message(app, &path, &body).await?;
    }
    Ok(rendered)
}

pub(crate) fn message_parts(mut text: &str, max: usize) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        text = text.trim_start();
        if text.is_empty() {
            return None;
        }
        let mut units = 0;
        let overflow = text.char_indices().find_map(|(index, ch)| {
            units += ch.len_utf16();
            (units > max).then_some(index)
        });
        let end = if let Some(end) = overflow {
            let prefix = &text[..end];
            prefix
                .rfind("\n\n")
                .filter(|&paragraph_break| paragraph_break >= end / 2)
                .or_else(|| {
                    prefix
                        .rfind('\n')
                        .filter(|&line_break| line_break >= end / 2)
                })
                .or_else(|| {
                    prefix
                        .rfind(char::is_whitespace)
                        .filter(|&space| space >= end / 2)
                })
                .unwrap_or(end)
        } else {
            text.len()
        };
        let (part, rest) = text.split_at(end);
        text = rest;
        Some(part.trim_end())
    })
}

async fn post_message(app: &App, path: &str, body: &Value) -> Result<()> {
    for retry in 0..2 {
        let response = request(app, Method::POST, path)
            .json(body)
            .send()
            .await
            .map_err(|_| "Could not reach Discord for delivery")?;
        if response.status().is_success() {
            return Ok(());
        }
        if response.status() == StatusCode::TOO_MANY_REQUESTS
            && retry == 0
            && let Some(seconds) = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<f64>().ok())
                .filter(|seconds| (0.0..=5.0).contains(seconds))
        {
            tokio::time::sleep(Duration::from_secs_f64(seconds)).await;
            continue;
        }
        return Err("Discord rejected the message");
    }
    Err("Discord delivery retry limit reached")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn message_events_must_match_the_channel_pair_and_a_direct_mention() {
        let config: Config = toml::from_str(
            r#"
            [[channels]]
            guild_id = "1"
            channel_id = "2"
        "#,
        )
        .unwrap();
        let mut event = json!({
            "id": "30", "guild_id": "1", "channel_id": "2", "type": 0,
            "author": {"id": "31", "username": "member", "discriminator": "0", "bot": false},
            "mentions": [{"id": "42", "username": "bot", "discriminator": "0", "bot": true, "public_flags": 0}],
            "attachments": [], "embeds": [], "content": "<@42> look up Ada",
            "mention_everyone": false, "mention_roles": [], "pinned": false,
            "timestamp": "2026-01-01T00:00:00.000000+00:00", "tts": false
        });
        let db = Db::fixture().await;
        let result = |event: &Value| {
            let message: Message = serde_json::from_value(event.clone()).unwrap();
            let (config, db) = (&config, &db);
            async move {
                permitted_input(config, db, &message, 42)
                    .await
                    .map(|(_, input)| input)
            }
        };
        assert_eq!(result(&event).await.as_deref(), Some("look up Ada"));
        let configured = ChannelKey {
            guild: 1,
            channel: 2,
        };
        assert!(
            db.set_channel_replies(&config, configured, false)
                .await
                .unwrap()
        );
        assert_eq!(result(&event).await, None);
        assert!(
            db.set_channel_replies(&config, configured, true)
                .await
                .unwrap()
        );
        assert_eq!(result(&event).await.as_deref(), Some("look up Ada"));
        event["channel_id"] = "3".into();
        assert_eq!(result(&event).await, None);
        let dashboard = ChannelKey {
            guild: 1,
            channel: 3,
        };
        assert!(
            db.add_channel(&config, dashboard, "updates", false)
                .await
                .unwrap()
        );
        assert_eq!(result(&event).await, None);
        assert!(
            db.set_channel_replies(&config, dashboard, true)
                .await
                .unwrap()
        );
        assert_eq!(result(&event).await.as_deref(), Some("look up Ada"));
        event["channel_id"] = "2".into();
        event["author"]["bot"] = true.into();
        assert_eq!(result(&event).await, None);
        event["author"]["bot"] = false.into();
        event["type"] = 19.into();
        event["content"] = "reply with an automatic ping only".into();
        assert_eq!(result(&event).await, None);
        event["guild_id"] = Value::Null;
        assert_eq!(result(&event).await, None);
        assert!(
            db.save_group(None, "helpers", true, &["31".into()])
                .await
                .unwrap()
        );
        assert_eq!(
            result(&event).await.as_deref(),
            Some("reply with an automatic ping only")
        );
        event["author"]["id"] = "33".into();
        assert_eq!(result(&event).await, None);
    }

    #[test]
    fn only_explicit_user_mentions_are_stripped() {
        assert_eq!(
            explicit_input("hello <@!42> <@42> there", 42).as_deref(),
            Some("hello   there")
        );
        assert_eq!(explicit_input("hello <@&42> <@420> @everyone", 42), None);
        let body = reply_body("36", "@everyone <@42> <@&42>");
        assert_eq!(body["allowed_mentions"]["parse"], json!([]));
        assert_eq!(body["allowed_mentions"]["replied_user"], false);
        assert!(body.get("message_reference").is_none());
        assert_eq!(body["nonce"], "36");
        assert_eq!(body["enforce_nonce"], true);
    }

    #[test]
    fn long_tokens_split_at_unicode_character_boundaries() {
        let text = "😀".repeat(34);
        let parts = message_parts(&text, 65).collect::<Vec<_>>();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].encode_utf16().count(), 64);
        assert_eq!(parts.concat(), text);
    }
}
