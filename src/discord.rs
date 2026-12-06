use std::{
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};

use reqwest::{Method, RequestBuilder, StatusCode};
use serde_json::{Value, json};
use twilight_gateway::{Event, EventTypeFlags, Intents, Shard, ShardId, ShardState, StreamExt};
use twilight_model::channel::{Message, message::MessageType};

use crate::{
    access::Requester,
    channels::ChannelKey,
    config::{Config, Result},
    db::Attempt,
    db::Db,
    workflow::App,
};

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
        direct: message.guild_id.is_none(),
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

async fn process(
    app: &App,
    attempt: Attempt,
    (guild, channel): (Option<u64>, u64),
    message: u64,
    input: String,
    requester: Requester,
) {
    let answer = if input.is_empty() {
        Ok("What would you like to ask?".to_owned())
    } else {
        app.answer(&attempt, &input, requester).await
    };
    if requester.direct()
        && !app
            .db
            .membership(requester)
            .await
            .is_ok_and(|membership| membership.can_dm)
    {
        finish(app, attempt.id, Some("Direct message access was revoked")).await;
        return;
    }
    if let Some(guild) = guild
        && !app
            .db
            .replies_enabled(&app.config, ChannelKey { guild, channel })
            .await
            .unwrap_or(false)
    {
        finish(
            app,
            attempt.id,
            Some("Replies were disabled for this channel"),
        )
        .await;
        return;
    }
    let nonce = message.to_string();
    match answer {
        Ok(answer) => {
            finish(
                app,
                attempt.id,
                post(app, channel, &nonce, &answer).await.err(),
            )
            .await
        }
        Err(reason) => {
            finish(app, attempt.id, Some(reason)).await;
            let _ = post(
                app,
                channel,
                &nonce,
                "I couldn’t complete that request. Please try again.",
            )
            .await;
        }
    }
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

pub async fn verify_channel(app: &App, key: ChannelKey) -> Result<()> {
    let reply: Value = request(app, Method::GET, &format!("/channels/{}", key.channel))
        .send()
        .await
        .map_err(|_| "Could not reach Discord to verify the target channel")?
        .error_for_status()
        .map_err(|_| "Discord denied access to the target channel")?
        .json()
        .await
        .map_err(|_| "Discord returned an invalid target channel")?;
    if reply["guild_id"].as_str().and_then(|id| id.parse().ok()) != Some(key.guild)
        || reply["id"].as_str().and_then(|id| id.parse().ok()) != Some(key.channel)
    {
        return Err("The target channel is not in the saved Discord server");
    }
    Ok(())
}

pub async fn post(app: &App, channel: u64, nonce: &str, content: &str) -> Result<()> {
    let path = format!("/channels/{channel}/messages");
    let body = reply_body(nonce, content);
    for retry in 0..2 {
        let response = request(app, Method::POST, &path)
            .json(&body)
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
}
