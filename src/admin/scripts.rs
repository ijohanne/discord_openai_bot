use std::sync::Arc;

use askama::Template;
use axum::{
    Form,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use chrono::{NaiveDateTime, Utc};
use serde::Deserialize;

use crate::{
    access::Requester,
    channels::ChannelKey,
    config::Result,
    discord,
    reports::{Scripts, lua},
    schedules::{normalize_report_alias, verify_target},
    workflow::App,
};

use super::{
    Chrome, csrf,
    delivery::{PreviewOutput, format_preview},
    error, render,
};

#[derive(Template)]
#[template(path = "script.html")]
struct ScriptPage<'a> {
    chrome: Chrome<'a>,
    alias: String,
    creating: bool,
    state: Scripts,
    source: String,
    description: String,
    channels: Vec<(String, String)>,
    target: String,
    slot: String,
    result: Option<Result<PreviewOutput>>,
    max_source: usize,
}

#[derive(Deserialize)]
pub(super) struct ScriptQuery {
    alias: Option<String>,
    saved: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct ScriptForm {
    csrf: String,
    alias: String,
    action: String,
    draft: i64,
    published: i64,
    #[serde(default)]
    creating: bool,
    #[serde(default)]
    version: i64,
    #[serde(default)]
    source: String,
    #[serde(default)]
    target: String,
    #[serde(default)]
    slot: String,
    #[serde(default)]
    description: String,
}

pub(super) async fn page(
    State(app): State<Arc<App>>,
    Query(query): Query<ScriptQuery>,
) -> Response {
    let alias = query.alias.unwrap_or_default();
    if !alias.is_empty() && normalize_report_alias(&alias).as_deref() != Some(&alias) {
        return error(StatusCode::BAD_REQUEST, "Invalid report alias");
    }
    let notice = match query.saved.as_deref() {
        Some("draft") => Some("Lua draft saved."),
        Some("published") => Some("Lua report published."),
        Some("restored") => Some("Report version restored."),
        _ => None,
    };
    show(&app, &alias, None, None, Ok(notice)).await
}

pub(super) async fn save(State(app): State<Arc<App>>, Form(form): Form<ScriptForm>) -> Response {
    if !csrf(&app, &form.csrf) {
        return error(
            StatusCode::FORBIDDEN,
            "The form expired. Reload the page and try again.",
        );
    }
    let result = save_change(&app, &form).await;
    match result {
        Ok((alias, status)) => {
            Redirect::to(&format!("/reports/script?alias={alias}&saved={status}")).into_response()
        }
        Err(reason) => {
            let alias = normalize_report_alias(&form.alias).unwrap_or_default();
            show(&app, &alias, Some(&form), None, Err(reason)).await
        }
    }
}

async fn save_change(app: &App, form: &ScriptForm) -> Result<(String, &'static str)> {
    let alias =
        normalize_report_alias(&form.alias).ok_or("Enter a report alias of up to 32 characters")?;
    if app.secrets.redact(&alias) != alias || app.secrets.redact(&form.alias) != form.alias {
        return Err("Remove credential values from the report alias");
    }
    let status = match form.action.as_str() {
        "save" => {
            check_source(app, &form.source)?;
            app.db
                .save_script(&alias, form.draft, &form.source, form.creating)
                .await?;
            "draft"
        }
        "publish" | "rollback" => {
            let rollback = form.action == "rollback";
            let version = if rollback { form.version } else { form.draft };
            app.db
                .publish_script(&alias, version, form.published, rollback)
                .await?;
            if rollback { "restored" } else { "published" }
        }
        _ => return Err("Unknown report script action"),
    };
    Ok((alias, status))
}

pub(super) async fn preview(State(app): State<Arc<App>>, Form(form): Form<ScriptForm>) -> Response {
    if !csrf(&app, &form.csrf) {
        return error(
            StatusCode::FORBIDDEN,
            "The form expired. Reload the page and try again.",
        );
    }
    let result = run_preview(&app, &form).await;
    let alias = normalize_report_alias(&form.alias).unwrap_or_default();
    show(&app, &alias, Some(&form), Some(result), Ok(None)).await
}

fn check_source(app: &App, source: &str) -> Result<()> {
    if app.secrets.redact(source) != source {
        return Err("Remove credential values from the script");
    }
    lua::validate(source)
}

pub(super) async fn generate(
    State(app): State<Arc<App>>,
    Form(mut form): Form<ScriptForm>,
) -> Response {
    if !csrf(&app, &form.csrf) {
        return error(
            StatusCode::FORBIDDEN,
            "The form expired. Reload the page and try again.",
        );
    }
    let alias = normalize_report_alias(&form.alias).unwrap_or_default();
    if !form.creating && alias.is_empty() {
        return error(StatusCode::BAD_REQUEST, "Invalid report alias");
    }
    let result = generate_source(&app, &form).await;
    let feedback = match result {
        Ok(source) => {
            form.source = source;
            Ok(Some(
                "Draft generated. Review and preview it before saving.",
            ))
        }
        Err(reason) => Err(reason),
    };
    show(&app, &alias, Some(&form), None, feedback).await
}

async fn generate_source(app: &App, form: &ScriptForm) -> Result<String> {
    let description = form.description.trim();
    if description.is_empty() || description.len() > 4000 {
        return Err("Enter a report description of up to 4 KB");
    }
    if app.secrets.redact(description) != description {
        return Err("Remove credential values from the report description");
    }
    let requester = preview_context(app, form).await?;
    let _slot = app
        .slots
        .try_acquire()
        .map_err(|_| "The bot is busy. Try again shortly.")?;
    let attempt = app.db.begin_schedule_preview().await?;
    let result = app
        .draft_report(&attempt, requester, description)
        .await
        .and_then(|source| {
            if source.len() <= lua::MAX_SOURCE_BYTES {
                Ok(source)
            } else {
                Err("The generated draft exceeds 32 KB")
            }
        });
    discord::finish(app, attempt.id, result.as_ref().err().copied()).await;
    result
}

async fn run_preview(app: &App, form: &ScriptForm) -> Result<PreviewOutput> {
    check_source(app, &form.source)?;
    let requester = preview_context(app, form).await?;
    let _slot = app
        .slots
        .try_acquire()
        .map_err(|_| "The bot is busy. Try again shortly.")?;
    let attempt = app.db.begin_schedule_preview().await?;
    let result = lua::run(app, attempt.id, &form.source, requester).await;
    discord::finish(app, attempt.id, result.as_ref().err().copied()).await;
    Ok(format_preview(app, &result?))
}

async fn preview_context(app: &App, form: &ScriptForm) -> Result<Requester> {
    let (guild, channel) = form
        .target
        .split_once(':')
        .ok_or("Select a saved target channel")?;
    let target = ChannelKey::from_ids(guild, channel).ok_or("Select a saved target channel")?;
    let slot = if form.slot.is_empty() {
        Utc::now()
    } else {
        NaiveDateTime::parse_from_str(&form.slot, "%Y-%m-%dT%H:%M")
            .map_err(|_| "Enter a test time in UTC")?
            .and_utc()
    };
    verify_target(app, target).await?;
    Ok(Requester::Scheduled {
        channel: target,
        slot,
        started: slot,
    })
}

async fn show(
    app: &App,
    alias: &str,
    form: Option<&ScriptForm>,
    result: Option<Result<PreviewOutput>>,
    feedback: Result<Option<&'static str>>,
) -> Response {
    let creating = form.map_or(alias.is_empty(), |form| form.creating);
    let state = if creating {
        Scripts {
            draft: 0,
            published: 0,
            source: String::new(),
            history: vec![],
            has_prompt: false,
        }
    } else {
        match app.db.report_scripts(alias).await {
            Ok(Some(state)) => state,
            Ok(None) => return error(StatusCode::NOT_FOUND, "The report alias was not found"),
            Err(reason) => return error(StatusCode::INTERNAL_SERVER_ERROR, reason),
        }
    };
    let channels = match app.db.managed_channels(&app.config).await {
        Ok(channels) => channels
            .into_iter()
            .map(|channel| {
                let id = format!("{}:{}", channel.key.guild, channel.key.channel);
                let label = if channel.label.is_empty() {
                    channel.key.channel.to_string()
                } else {
                    channel.label
                };
                (id, label)
            })
            .collect(),
        Err(reason) => return error(StatusCode::INTERNAL_SERVER_ERROR, reason),
    };
    let mut chrome = Chrome::new(app, "Channels & updates");
    match feedback {
        Ok(notice) => chrome.notice = notice,
        Err(reason) => chrome.problem = Some(reason),
    }
    let input = form.filter(|form| matches!(form.action.as_str(), "save" | "preview" | "generate"));
    let source = app
        .secrets
        .redact(input.map_or(state.source.as_str(), |form| &form.source));
    let alias = app.secrets.redact(if creating {
        form.map_or(alias, |form| &form.alias)
    } else {
        alias
    });
    // Keep the submitted revision when retaining a draft after a failed save or preview.
    let state = if let Some(form) = input {
        Scripts {
            draft: form.draft,
            ..state
        }
    } else {
        state
    };
    render(ScriptPage {
        chrome,
        alias,
        creating,
        state,
        source,
        description: form.map_or_else(String::new, |form| app.secrets.redact(&form.description)),
        channels,
        target: form.map_or_else(String::new, |form| app.secrets.redact(&form.target)),
        slot: form.map_or_else(String::new, |form| app.secrets.redact(&form.slot)),
        result,
        max_source: lua::MAX_SOURCE_BYTES,
    })
}
