use std::time::{Duration, Instant};

use chrono::Utc;
use serde_json::{Map, Value};
use sqlx::{query, query_scalar};

use crate::{
    access::Requester,
    config::{Result, Secrets, identifier},
    db::{Db, StorageResult},
    mcp::trim_bytes,
};

const RETENTION_SECONDS: i64 = 30 * 24 * 60 * 60;
const MAX_CASE_TEXT_BYTES: usize = 16 * 1024;

// Keep telemetry vocabulary independent of free-form model arguments and endpoint schemas.
const SELECTORS: &[(&str, &[&str])] = &[
    (
        "family",
        &[
            "ancients",
            "chests",
            "clan_metrics",
            "dragon_coins",
            "fines",
            "forest_essence",
            "gold_pass",
            "guardsmen",
            "journal",
            "requirements",
            "resources",
            "roster",
            "titles",
            "troop_levels",
            "vaults",
        ],
    ),
    ("range", &["24h", "7d", "30d", "90d"]),
    (
        "view",
        &[
            "activity_timeline",
            "events",
            "payouts",
            "periods",
            "score_change",
            "threshold_preview",
        ],
    ),
    ("detail", &["summary", "full"]),
    ("aggregate", &["player", "clan", "day"]),
    (
        "membership_scope",
        &["current_roster", "period_participants"],
    ),
    ("calendar_kind", &["seasonal", "regular"]),
    ("period_selector", &["last_completed", "current"]),
];

#[derive(Default)]
pub struct CallDetails {
    pub http_status: Option<i64>,
    pub rpc_error_code: Option<i64>,
    pub tool_error_code: Option<&'static str>,
    pub result_trimmed: bool,
}

impl CallDetails {
    pub fn record_tool_error(&mut self, code: Option<&str>) {
        const CODES: &[&str] = &[
            "access_denied",
            "forbidden",
            "internal_error",
            "invalid_arguments",
            "invalid_params",
            "invalid_request",
            "not_found",
            "rate_limit_exceeded",
            "rate_limited",
            "timeout",
            "unauthorized",
            "unavailable",
        ];
        self.tool_error_code = Some(match code {
            Some(code) => CODES
                .iter()
                .copied()
                .find(|value| *value == code)
                .unwrap_or("other"),
            None => "unspecified",
        });
    }
}

pub struct ToolLog<'a> {
    pub db: &'a Db,
    pub attempt: i64,
    pub requester: Requester,
    pub connection: &'a str,
}

impl<'a> ToolLog<'a> {
    pub async fn start(self, tool: &str, args: &Value, secrets: &Secrets) -> Option<Recording<'a>> {
        let source = match self.requester {
            Requester::ServerDm { report: true, .. } => "report_dm",
            Requester::ServerDm { .. } => "discord_dm",
            Requester::Preview | Requester::ChannelPreview { .. } => "preview",
            Requester::Scheduled { .. } => "scheduled",
            Requester::Discord {
                channel: Some(_), ..
            } => "discord_channel",
            Requester::Discord { channel: None, .. } => "discord_dm",
            Requester::Report {
                channel: Some(_), ..
            } => "report_channel",
            Requester::Report { channel: None, .. } => "report_dm",
        };
        let selectors: Map<String, Value> = SELECTORS
            .iter()
            .filter_map(|(key, values)| {
                let value = args[*key].as_str()?;
                let allowed = values.iter().copied().find(|allowed| *allowed == value)?;
                (secrets.redact(allowed) == allowed).then(|| (key.to_string(), allowed.into()))
            })
            .collect();
        let tool = if tool.split('.').all(|part| identifier(part, 128)) {
            secrets.redact(tool)
        } else {
            "[unrecognized tool name]".into()
        };
        let id = query_scalar(
            "INSERT INTO mcp_tool_calls (attempt, started_at, source, connection, tool, selectors)
             VALUES ($1,$2,$3,$4,$5,$6) RETURNING id",
        )
        .bind(self.attempt)
        .bind(Utc::now().timestamp())
        .bind(source)
        .bind(secrets.redact(self.connection))
        .bind(tool)
        .bind(Value::Object(selectors).to_string())
        .fetch_one(&self.db.pool)
        .await;
        match id {
            Ok(id) => Some(Recording {
                db: self.db,
                id,
                started: Instant::now(),
            }),
            Err(_) => {
                eprintln!("Could not start recording MCP tool diagnostics");
                None
            }
        }
    }
}

pub struct Recording<'a> {
    db: &'a Db,
    id: i64,
    started: Instant,
}

impl Recording<'_> {
    pub async fn finish(self, details: CallDetails, failure: Option<&'static str>) {
        let status = if details.tool_error_code.is_some() {
            "tool_error"
        } else if failure.is_some() {
            "failed"
        } else {
            "succeeded"
        };
        let duration = i64::try_from(self.started.elapsed().as_millis()).unwrap_or(i64::MAX);
        if query(
            "UPDATE mcp_tool_calls SET status=$2,duration_ms=$3,http_status=$4,rpc_error_code=$5,
             tool_error_code=$6,result_trimmed=$7,failure=$8 WHERE id=$1 AND status='running'",
        )
        .bind(self.id)
        .bind(status)
        .bind(duration)
        .bind(details.http_status)
        .bind(details.rpc_error_code)
        .bind(details.tool_error_code)
        .bind(i64::from(details.result_trimmed))
        .bind(failure)
        .execute(&self.db.pool)
        .await
        .is_err()
        {
            eprintln!("Could not finish recording MCP tool diagnostics");
        }
    }
}

pub async fn expire(db: Db) {
    let mut timer = tokio::time::interval(Duration::from_secs(60 * 60));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        if prune(&db, Utc::now().timestamp()).await.is_err() {
            eprintln!("Could not expire MCP tool diagnostics");
        }
    }
}

pub(crate) async fn prune(db: &Db, now: i64) -> Result<()> {
    let cutoff = now - RETENTION_SECONDS;
    let mut tx = db.transaction().await?;
    query("DELETE FROM mcp_tool_calls WHERE started_at <= $1")
        .bind(cutoff)
        .execute(&mut *tx)
        .await
        .db()?;
    query("DELETE FROM research_cases WHERE captured_at <= $1")
        .bind(cutoff)
        .execute(&mut *tx)
        .await
        .db()?;
    tx.commit().await.db()
}

pub async fn capture_question(db: &Db, secrets: &Secrets, attempt: i64, input: &str) -> bool {
    if query(
        "INSERT INTO research_cases (attempt,captured_at,question) VALUES ($1,$2,$3)
         ON CONFLICT(attempt) DO NOTHING",
    )
    .bind(attempt)
    .bind(Utc::now().timestamp())
    .bind(redacted_case_text(secrets, input))
    .execute(&db.pool)
    .await
    .is_err()
    {
        eprintln!("Could not capture question for assistant research");
        return false;
    }
    true
}

pub async fn capture_reply(db: &Db, secrets: &Secrets, attempt: i64, reply: &str) {
    if query("UPDATE research_cases SET reply=$2 WHERE attempt=$1 AND reply IS NULL")
        .bind(attempt)
        .bind(redacted_case_text(secrets, reply))
        .execute(&db.pool)
        .await
        .is_err()
    {
        eprintln!("Could not capture reply for assistant research");
    }
}

fn redacted_case_text(secrets: &Secrets, text: &str) -> String {
    let text = secrets.redact(text);
    let mut redacted = String::new();
    let mut after_credential_label = false;
    for chunk in text.split_inclusive(char::is_whitespace) {
        let token = chunk.trim_end_matches(char::is_whitespace);
        if !token.is_empty() {
            let token_value = token.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
            let lower = token_value.to_ascii_lowercase();
            let credential_label = matches!(
                lower.as_str(),
                "bearer" | "password" | "api_key" | "access_token" | "refresh_token"
            );
            let snowflake = (17..=20).contains(&token_value.len())
                && token_value.bytes().all(|byte| byte.is_ascii_digit());
            let sensitive = after_credential_label
                || snowflake
                || token.contains(['@', '＠'])
                || token.contains("://")
                || token.contains("<#")
                || lower.contains("www.")
                || ["sk-", "ghp_", "github_pat_", "xoxb-", "mfa."]
                    .iter()
                    .any(|prefix| lower.starts_with(prefix))
                || ["password=", "api_key=", "access_token=", "refresh_token="]
                    .iter()
                    .any(|prefix| lower.starts_with(prefix));
            redacted.push_str(if sensitive { "[redacted]" } else { token });
            after_credential_label =
                credential_label || (after_credential_label && matches!(token, "=" | ":"));
        }
        redacted.push_str(&chunk[token.len()..]);
    }
    trim_bytes(&redacted, MAX_CASE_TEXT_BYTES)
}
