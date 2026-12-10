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
    let mut intents = Intents::GUILD_MESSAGES | Intents::DIRECT_MESSAGES;
    if app.config.discord_message_content {
        intents |= Intents::MESSAGE_CONTENT;
    }
    let mut shard = Shard::new(
        ShardId::ONE,
        app.secrets.get("DISCORD_BOT_TOKEN").to_owned(),
        intents,
    );
    let mut bot_id = None;
    let flags = EventTypeFlags::READY | EventTypeFlags::RESUMED | EventTypeFlags::MESSAGE_CREATE;
    while let Some(event) = shard.next_event(flags).await {
        app.gateway.update(shard.state());
        match event {
            Ok(Event::Ready(ready)) => bot_id = Some(ready.user.id.get()),
            Ok(Event::MessageCreate(message)) => {
                let Some(bot_id) = bot_id else { continue };
                let parent = bot_reply_parent(&message, bot_id, &app.conversations);
                if let Some((requester, input)) =
                    permitted_input(&app.config, &app.db, &message, bot_id, parent.is_some()).await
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
                            process(
                                &app,
                                attempt,
                                guild,
                                DiscordTurn {
                                    channel,
                                    message: id,
                                    parent,
                                    quote: message
                                        .referenced_message
                                        .as_ref()
                                        .filter(|m| {
                                            parent == Some(m.id.get())
                                                && m.author.id.get() == bot_id
                                                && m.channel_id == message.channel_id
                                        })
                                        .map(|m| m.content.as_str()),
                                },
                                input,
                                requester,
                            )
                            .await;
                        });
                    } else {
                        if parent.is_none() {
                            capture_research_question(&app, attempt.id, requester, &input).await;
                        }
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

fn bot_reply_parent(
    message: &Message,
    bot_id: u64,
    conversations: &crate::conversation::Conversations,
) -> Option<u64> {
    message
        .reference
        .as_ref()
        .and_then(|r| r.message_id)
        .map(|id| id.get())
        .filter(|id| {
            message.kind == MessageType::Reply
                && (message.referenced_message.as_ref().is_some_and(|m| {
                    m.author.id.get() == bot_id
                        && m.channel_id == message.channel_id
                        && m.id.get() == *id
                }) || conversations
                    .referenced_scope(message.author.id.get(), message.channel_id.get(), *id)
                    .is_some())
        })
}

async fn permitted_input(
    config: &Config,
    db: &Db,
    message: &Message,
    bot_id: u64,
    replying_to_bot: bool,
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
            if (!replying_to_bot
                && !message
                    .mentions
                    .iter()
                    .any(|mention| mention.id.get() == bot_id))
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
            explicit_input(&message.content, bot_id).or_else(|| {
                let text = message.content.trim();
                (replying_to_bot && !text.is_empty()).then(|| text.to_owned())
            })?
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

fn dm_selector<'a>(config: &Config, input: &'a str) -> Result<Option<(u64, &'a str)>> {
    let (first, rest) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
    if first.eq_ignore_ascii_case("server") {
        let (name, question) = rest
            .trim()
            .split_once(char::is_whitespace)
            .unwrap_or((rest.trim(), ""));
        let guild = name
            .parse::<u64>()
            .ok()
            .or_else(|| {
                config
                    .dm_server_aliases
                    .get(&name.to_ascii_lowercase())
                    .copied()
            })
            .ok_or(
                "DM `servers` to see your shortcuts, or use `server SERVER_ID your question`.",
            )?;
        return Ok(Some((guild, question.trim())));
    }
    Ok(input.split_once(':').and_then(|(name, question)| {
        config
            .dm_server_aliases
            .get(&name.trim().to_ascii_lowercase())
            .map(|&guild| (guild, question.trim()))
    }))
}

async fn dm_server_list(app: &App, user: u64) -> Result<String> {
    let mut choices = Vec::new();
    for (alias, &guild) in &app.config.dm_server_aliases {
        if app.db.server_prompt(guild).await?.is_some()
            && verify_dm_server(app, guild, user).await.is_ok()
        {
            choices.push(format!("`{alias}: your question`"));
        }
    }
    if choices.is_empty() {
        return Ok("I couldn’t find a server shortcut for your membership. You can also use `server SERVER_ID your question`.".into());
    }
    Ok(format!(
        "Start your question with a server name:\n{}",
        choices.join("\n")
    ))
}

pub(crate) async fn process(
    app: &App,
    attempt: Attempt,
    guild: Option<u64>,
    turn: DiscordTurn<'_>,
    input: String,
    requester: Requester,
) {
    let DiscordTurn {
        channel,
        message,
        parent,
        ..
    } = turn;
    let captured =
        parent.is_none() && capture_research_question(app, attempt.id, requester, &input).await;
    let answer = async {
        let mut input = input.as_str();
        let mut requester = requester;
        let mut server_label = None;
        if let Requester::Discord {
            user_id,
            channel: None,
        } = requester
        {
            let mut selected = parent
                .and_then(|id| app.conversations.referenced_scope(user_id, channel, id))
                .flatten();
            if input.eq_ignore_ascii_case("servers") {
                return Ok(Answer::text(dm_server_list(app, user_id).await?));
            }
            match dm_selector(&app.config, input) {
                Ok(Some((guild, rest))) => {
                    if parent.is_some() && selected != Some(guild) {
                        return Ok(Answer::text(
                            "Start a new DM message to ask about a different server or an expired reply.",
                        ));
                    }
                    selected = Some(guild);
                    input = rest;
                }
                Ok(None) => {}
                Err(hint) => return Ok(Answer::text(hint)),
            }
            if let Some(guild) = selected {
                if app.db.server_prompt(guild).await?.is_none()
                    || verify_dm_server(app, guild, user_id).await.is_err()
                {
                    return Ok(Answer::text(
                        "I couldn’t verify access to that server. Check your membership and DM `servers` for available names.",
                    ));
                }
                server_label = app
                    .config
                    .dm_server_aliases
                    .iter()
                    .find_map(|(alias, &id)| (id == guild).then_some(alias));
                requester = Requester::ServerDm {
                    user_id,
                    guild,
                    report: false,
                };
            }
        }
        if input.is_empty() {
            if let Some(alias) = server_label {
                return Ok(Answer::text(format!(
                    "Send `{alias}: your question` to start."
                )));
            }
            return Ok(Answer {
                text: "What would you like to ask?".to_owned(),
                pending_turn: None,
            });
        }
        let mut answer = match if parent.is_some() {
            Ok(None)
        } else {
            report_reply(app, &attempt, input, requester).await
        } {
            Ok(Some(text)) => Ok(Answer {
                text,
                pending_turn: None,
            }),
            Ok(None) => app.answer_discord(&attempt, input, requester, turn).await,
            Err(reason) => Err(reason),
        }?;
        if let Some(alias) = server_label {
            answer.text = format!("**{alias}**\n{}", answer.text);
        }
        Ok(answer)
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
            let delivery = post(app, channel, &nonce, &answer.text, Some(message)).await;
            if captured && let Ok((rendered, _)) = &delivery {
                crate::telemetry::capture_reply(&app.db, &app.secrets, attempt.id, rendered).await;
            }
            if let Ok((ref rendered, ref ids)) = delivery
                && let Some(turn) = answer.pending_turn
            {
                app.conversations.remember(turn, rendered, ids.clone());
            }
            finish(app, attempt.id, delivery.err()).await;
        }
        Err(reason) => {
            finish(app, attempt.id, Some(reason)).await;
            let text = match reason {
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
            let delivery = post(app, channel, &nonce, text, Some(message)).await;
            if captured && let Ok((rendered, _)) = delivery {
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
    let requester = match requester {
        Requester::Discord { user_id, channel } => Requester::Report { user_id, channel },
        Requester::ServerDm { user_id, guild, .. } => Requester::ServerDm {
            user_id,
            guild,
            report: true,
        },
        _ => return Ok(None),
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

fn reply_body(nonce: &str, content: &str, reply_to: Option<u64>) -> Value {
    let mut body = json!({
        "content": content,
        "allowed_mentions": {"parse": [], "users": [], "roles": [], "replied_user": false},
        "flags": 4,
        "nonce": nonce,
        "enforce_nonce": true
    });
    if let Some(message) = reply_to {
        body["message_reference"] = json!({
            "type": 0,
            "message_id": message.to_string(),
            "fail_if_not_exists": false
        });
    }
    body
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

pub async fn verify_dm_server(app: &App, guild: u64, user: u64) -> Result<()> {
    let member: DiscordMember = directory_get(request(
        app,
        Method::GET,
        &format!("/guilds/{guild}/members/{user}"),
    ))
    .await?;
    if member.user.id != user.to_string() {
        return Err("Could not verify membership in that server");
    }
    Ok(())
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
    reply_to: Option<u64>,
) -> Result<(Cow<'a, str>, Vec<u64>)> {
    let path = format!("/channels/{channel}/messages");
    let rendered = render_markdown(content);
    let mut ids = Vec::new();
    for (index, part) in message_parts(&rendered, app.config.limits.max_reply_chars).enumerate() {
        let body = if index == 0 {
            reply_body(nonce, part, reply_to)
        } else {
            reply_body(&format!("{nonce}.{index:x}"), part, None)
        };
        ids.push(post_message(app, &path, body).await?);
    }
    Ok((rendered, ids))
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

async fn post_message(app: &App, path: &str, mut body: Value) -> Result<u64> {
    #[derive(Deserialize)]
    struct Posted {
        id: String,
    }
    #[derive(Deserialize)]
    struct DiscordError {
        code: u64,
    }
    let mut retried_rate_limit = false;
    loop {
        let response = request(app, Method::POST, path)
            .json(&body)
            .send()
            .await
            .map_err(|_| "Could not reach Discord for delivery")?;
        let status = response.status();
        if status.is_success() {
            return response
                .json::<Posted>()
                .await
                .ok()
                .and_then(|p| p.id.parse().ok())
                .ok_or("Discord omitted the delivered message ID");
        }
        if status == StatusCode::TOO_MANY_REQUESTS
            && !retried_rate_limit
            && let Some(seconds) = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<f64>().ok())
                .filter(|seconds| (0.0..=5.0).contains(seconds))
        {
            retried_rate_limit = true;
            tokio::time::sleep(Duration::from_secs_f64(seconds)).await;
            continue;
        }
        if matches!(status, StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN)
            && let Some(fields) = body.as_object_mut()
            && fields.contains_key("message_reference")
            && response
                .json::<DiscordError>()
                .await
                .is_ok_and(|error| matches!(error.code, 160002 | 160009))
        {
            fields.remove("message_reference");
            continue;
        }
        return Err("Discord rejected the message");
    }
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
                let parent = bot_reply_parent(&message, 42, &Default::default());
                permitted_input(config, db, &message, 42, parent.is_some())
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
        let mut reply = event.clone();
        let mut parent = event.clone();
        parent["id"] = "17".into();
        parent["author"]["id"] = "42".into();
        parent["author"]["bot"] = true.into();
        reply["referenced_message"] = parent;
        reply["message_reference"] = json!({"message_id":"17","channel_id":"2","guild_id":"1"});
        reply["mentions"] = json!([]);
        reply["content"] = "show me more".into();
        assert_eq!(result(&reply).await.as_deref(), Some("show me more"));
        reply["referenced_message"]["author"]["id"] = "55".into();
        assert_eq!(result(&reply).await, None);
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
        let body = reply_body("36", "@everyone <@42> <@&42>", None);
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
