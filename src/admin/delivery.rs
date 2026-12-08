use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use askama::Template;
use axum::{Form, extract::State, http::StatusCode, response::Response};
use chrono::{DateTime, Utc};
use serde::Deserialize;

use super::{Chrome, csrf, error, render};
use crate::{
    access::Requester,
    channels::{ChannelKey, ManagedChannel},
    config::Result,
    discord,
    reports::Program,
    schedules::{
        REPEATS, Recurrence, Schedule, no_post_reason, normalize_report_alias, parse_minute,
        verify_target,
    },
    workflow::App,
};

const MAX_SCHEDULE_PROMPT_BYTES: usize = 12_000;

#[derive(Template)]
#[template(path = "delivery.html")]
struct DeliveryPage<'a> {
    chrome: Chrome<'a>,
    channels: Vec<ChannelView>,
    servers: Vec<ServerView>,
    schedules: Vec<ScheduleView>,
    reports: Vec<ReportEditor>,
    new_report: ReportEditor,
    repeats: &'static [(u8, &'static str)],
    max_schedule_prompt: usize,
    new_schedule: ScheduleEditor,
}

struct ServerView {
    guild: u64,
    channels: String,
    prompt: String,
    connections: Vec<(String, bool)>,
}
#[derive(Deserialize)]
pub(super) struct ServerForm {
    csrf: String,
    guild: u64,
    prompt: String,
    #[serde(flatten)]
    selections: BTreeMap<String, String>,
}

pub(super) async fn server_action(
    State(app): State<Arc<App>>,
    Form(form): Form<ServerForm>,
) -> Response {
    if !csrf(&app, &form.csrf) {
        return error(
            StatusCode::FORBIDDEN,
            "The form expired. Reload the page and try again.",
        );
    }
    let result = async {
        if form.prompt.len() > MAX_SCHEDULE_PROMPT_BYTES
            || app.secrets.redact(&form.prompt) != form.prompt
        {
            return Err("Use server instructions of up to 12,000 bytes without credentials.");
        }
        if !app
            .db
            .managed_channels(&app.config)
            .await?
            .iter()
            .any(|c| c.key.guild == form.guild)
        {
            return Err("Add a channel for this server first.");
        }
        let connections = form
            .selections
            .iter()
            .map(|(key, value)| {
                key.strip_prefix("connection.")
                    .filter(|_| value.as_str() == "1")
                    .map(str::to_owned)
                    .ok_or("Invalid connection selection.")
            })
            .collect::<Result<Vec<_>>>()?;
        app.db
            .save_server_profile(form.guild, form.prompt.trim(), &connections)
            .await?;
        Ok(Some("Server settings saved."))
    }
    .await;
    show(&app, result, None, None).await
}

struct ChannelView {
    id: String,
    guild: u64,
    channel: u64,
    name: String,
    replies: bool,
    dashboard: bool,
}

impl From<ManagedChannel> for ChannelView {
    fn from(entry: ManagedChannel) -> Self {
        Self {
            id: format!("{}:{}", entry.key.guild, entry.key.channel),
            guild: entry.key.guild,
            channel: entry.key.channel,
            name: if entry.label.is_empty() {
                format!("Channel {}", entry.key.channel)
            } else {
                entry.label
            },
            replies: entry.replies,
            dashboard: entry.dashboard,
        }
    }
}

struct ScheduleEditor {
    id: i64,
    revision: i64,
    name: String,
    target: String,
    weekdays: u8,
    time: String,
    hours: String,
    start_time: String,
    report_alias: String,
    prompt: String,
    enabled: bool,
    open: bool,
    preview: Option<Result<PreviewOutput>>,
}

#[derive(Clone)]
pub(super) enum PreviewOutput {
    Messages(Vec<String>),
    Skip(String),
}

struct ReportEditor {
    alias: String,
    prompt: String,
    open: bool,
    published: i64,
}

struct ScheduleView {
    editor: ScheduleEditor,
    name: String,
    timing: String,
    target_name: String,
    next: Option<String>,
    last: Option<&'static str>,
    failure: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct ChannelForm {
    csrf: String,
    action: String,
    guild: String,
    channel: String,
    #[serde(default)]
    label: String,
    replies: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct ScheduleForm {
    csrf: String,
    action: String,
    id: i64,
    revision: i64,
    name: Option<String>,
    target: Option<String>,
    weekdays: Option<u8>,
    time: Option<String>,
    hours: Option<String>,
    start_time: Option<String>,
    report_alias: Option<String>,
    prompt: Option<String>,
    enabled: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct ReportForm {
    csrf: String,
    action: String,
    alias: String,
    #[serde(default)]
    prompt: String,
}

struct ScheduleSubmission<'a> {
    form: &'a ScheduleForm,
    preview: Option<Result<PreviewOutput>>,
}

pub(super) async fn page(State(app): State<Arc<App>>) -> Response {
    show(&app, Ok(None), None, None).await
}

pub(super) async fn channel_action(
    State(app): State<Arc<App>>,
    Form(form): Form<ChannelForm>,
) -> Response {
    if !csrf(&app, &form.csrf) {
        return error(
            StatusCode::FORBIDDEN,
            "The form expired. Reload the page and try again.",
        );
    }
    let Some(key) = ChannelKey::from_ids(&form.guild, &form.channel) else {
        return show(
            &app,
            Err("Enter numeric Discord server and channel IDs."),
            None,
            None,
        )
        .await;
    };
    let label = if form.action == "add_from_discord" {
        match discord::channel_label(&app, key).await {
            Ok(label) => label,
            Err(reason) => return show(&app, Err(reason), None, None).await,
        }
    } else {
        form.label.trim().to_owned()
    };
    let replies = form.replies.as_deref() == Some("1");
    let result = match form.action.as_str() {
        "add" | "add_from_discord"
            if label.chars().count() > 80
                || label.chars().any(char::is_control)
                || app.secrets.redact(&label) != label =>
        {
            Err("Enter a channel label of up to 80 characters without credentials.")
        }
        "add" | "add_from_discord" => app
            .db
            .add_channel(&app.config, key, &label, replies)
            .await
            .and_then(|saved| {
                saved
                    .then_some("Channel added.")
                    .ok_or("That channel is already listed.")
            }),
        "toggle" => app
            .db
            .set_channel_replies(&app.config, key, replies)
            .await
            .and_then(|saved| {
                saved
                    .then_some(if replies {
                        "Mention replies enabled."
                    } else {
                        "Mention replies disabled."
                    })
                    .ok_or("That channel is no longer listed.")
            }),
        "remove" => app.db.remove_channel(key).await.and_then(|removed| {
            removed
                .then_some("Channel removed.")
                .ok_or("Move or delete its schedules before removing the channel.")
        }),
        _ => return error(StatusCode::BAD_REQUEST, "Unknown channel action."),
    };
    show(&app, result.map(Some), None, None).await
}

pub(super) async fn schedule_action(
    State(app): State<Arc<App>>,
    Form(form): Form<ScheduleForm>,
) -> Response {
    if !csrf(&app, &form.csrf) {
        return error(
            StatusCode::FORBIDDEN,
            "The form expired. Reload the page and try again.",
        );
    }
    let result = match form.action.as_str() {
        "save" => save(&app, &form).await,
        "remove" => app
            .db
            .remove_schedule(form.id, form.revision)
            .await
            .and_then(|removed| {
                removed
                    .then_some("Schedule removed.")
                    .ok_or("That schedule has changed. Reload the page and try again.")
            }),
        _ => return error(StatusCode::BAD_REQUEST, "Unknown schedule action."),
    };
    let draft = (result.is_err() && form.action == "save").then_some(ScheduleSubmission {
        form: &form,
        preview: None,
    });
    show(&app, result.map(Some), draft, None).await
}

pub(super) async fn schedule_preview(
    State(app): State<Arc<App>>,
    Form(form): Form<ScheduleForm>,
) -> Response {
    if !csrf(&app, &form.csrf) {
        return error(
            StatusCode::FORBIDDEN,
            "The form expired. Reload the page and try again.",
        );
    }
    let preview = preview_schedule(&app, &form).await;
    show(
        &app,
        Ok(None),
        Some(ScheduleSubmission {
            form: &form,
            preview: Some(preview),
        }),
        None,
    )
    .await
}

pub(super) async fn report_action(
    State(app): State<Arc<App>>,
    Form(form): Form<ReportForm>,
) -> Response {
    if !csrf(&app, &form.csrf) {
        return error(
            StatusCode::FORBIDDEN,
            "The form expired. Reload the page and try again.",
        );
    }
    let result = save_report(&app, &form).await;
    let draft = result.is_err().then_some(&form);
    show(&app, result.map(Some), None, draft).await
}

async fn save_report(app: &App, form: &ReportForm) -> Result<&'static str> {
    let alias = normalize_report_alias(&form.alias)
        .ok_or("Use a report alias of up to 32 letters, numbers, spaces, or dashes.")?;
    if app.secrets.redact(form.alias.trim()) != form.alias.trim()
        || app.secrets.redact(&alias) != alias
    {
        return Err("Remove credential values from the report alias.");
    }
    match form.action.as_str() {
        "create" | "save" => {
            let prompt = checked_prompt(app, &form.prompt)?;
            let create = form.action == "create";
            if app.db.save_report_prompt(&alias, prompt, create).await? {
                Ok(if create {
                    "Report prompt created."
                } else {
                    "Report prompt saved."
                })
            } else if create {
                Err("That report alias already exists.")
            } else {
                Err("That report prompt was removed. Reload the page.")
            }
        }
        "remove" => app
            .db
            .remove_report_prompt(&alias)
            .await?
            .then_some("Report prompt removed.")
            .ok_or("Remove the report from its schedules before deleting it."),
        _ => Err("Unknown report prompt action."),
    }
}

async fn preview_schedule(app: &App, form: &ScheduleForm) -> Result<PreviewOutput> {
    let program = if let Some(alias) = form.alias() {
        app.db
            .report_program(alias)
            .await?
            .ok_or("Select a saved report prompt.")?
    } else {
        Program::Prompt(checked_prompt(app, form.prompt.as_deref().unwrap_or(""))?.to_owned())
    };
    let target = form.target()?;
    verify_target(app, target).await?;
    let _permit = app
        .slots
        .try_acquire()
        .map_err(|_| "The bot is busy. Try again shortly.")?;
    let attempt = app.db.begin_schedule_preview().await?;
    let now = Utc::now();
    let answer = program
        .run(
            app,
            &attempt,
            Requester::Scheduled {
                channel: target,
                slot: now,
                started: now,
            },
        )
        .await;
    discord::finish(app, attempt.id, answer.as_ref().err().copied()).await;
    Ok(format_preview(app, &answer?))
}

pub(super) fn format_preview(app: &App, answer: &str) -> PreviewOutput {
    if let Some(reason) = no_post_reason(answer) {
        return PreviewOutput::Skip(reason.to_owned());
    }
    let rendered = discord::render_markdown(answer);
    PreviewOutput::Messages(
        discord::message_parts(&rendered, app.config.limits.max_reply_chars)
            .map(str::to_owned)
            .collect(),
    )
}

fn checked_prompt<'a>(app: &App, prompt: &'a str) -> Result<&'a str> {
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return Err("Enter a prompt.");
    }
    if prompt.len() > MAX_SCHEDULE_PROMPT_BYTES {
        return Err("Shorten the prompt to 12 KB or less.");
    }
    if app.secrets.redact(prompt) != prompt {
        return Err("Remove credential values from the prompt.");
    }
    Ok(prompt)
}

impl ScheduleForm {
    fn alias(&self) -> Option<&str> {
        self.report_alias
            .as_deref()
            .filter(|alias| !alias.is_empty())
    }

    fn target(&self) -> Result<ChannelKey> {
        self.target
            .as_deref()
            .and_then(|value| value.split_once(':'))
            .and_then(|(guild, channel)| ChannelKey::from_ids(guild, channel))
            .ok_or("Select a saved target channel.")
    }
}

async fn save(app: &App, form: &ScheduleForm) -> Result<&'static str> {
    let name = form.name.as_deref().unwrap_or("").trim();
    if name.is_empty() || name.chars().count() > 80 || name.chars().any(char::is_control) {
        return Err("Enter a schedule name of up to 80 characters.");
    }
    let alias = form.alias();
    let prompt = if let Some(alias) = alias {
        app.db
            .report_program(alias)
            .await?
            .ok_or("Select a saved report prompt.")?;
        ""
    } else {
        checked_prompt(app, form.prompt.as_deref().unwrap_or(""))?
    };
    if app.secrets.redact(name) != name {
        return Err("Remove credential values from the schedule.");
    }
    let target = form.target()?;
    let recurrence = match form.weekdays {
        Some(0) => {
            let hours = form
                .hours
                .as_deref()
                .unwrap_or("")
                .trim()
                .parse()
                .map_err(|_| "Enter a whole number of hours between 1 and 65535.")?;
            let start_minute = match form.start_time.as_deref().unwrap_or("").trim() {
                "" => None,
                time => Some(parse_minute(time).ok_or("Enter a valid start time in UTC.")?),
            };
            Recurrence::Hourly {
                hours,
                start_minute,
            }
        }
        weekdays => Recurrence::calendar(weekdays.unwrap_or(0), form.time.as_deref().unwrap_or(""))
            .ok_or("Choose a repeat interval and a time in UTC.")?,
    };
    let next_at = (form.enabled.as_deref() == Some("1")).then(|| recurrence.next_after(Utc::now()));
    let schedule = Schedule {
        id: form.id,
        revision: form.revision,
        name: name.into(),
        target,
        prompt: prompt.into(),
        report_alias: alias.map(str::to_owned),
        recurrence,
        next_at,
    };
    if !app.db.save_schedule(&app.config, &schedule).await? {
        return Err("The channel or schedule changed. Reload the page and try again.");
    }
    Ok(if form.id == 0 {
        "Schedule created."
    } else {
        "Schedule saved."
    })
}

impl ScheduleEditor {
    fn with_draft(mut self, app: &App, submission: Option<&ScheduleSubmission<'_>>) -> Self {
        if let Some(submission) = submission.filter(|draft| draft.form.id == self.id) {
            let draft = submission.form;
            self.name = app.secrets.redact(draft.name.as_deref().unwrap_or(""));
            self.prompt = app.secrets.redact(draft.prompt.as_deref().unwrap_or(""));
            self.target = app.secrets.redact(draft.target.as_deref().unwrap_or(""));
            self.time = app.secrets.redact(draft.time.as_deref().unwrap_or(""));
            self.hours = app.secrets.redact(draft.hours.as_deref().unwrap_or(""));
            self.start_time = app
                .secrets
                .redact(draft.start_time.as_deref().unwrap_or(""));
            self.report_alias = app.secrets.redact(draft.alias().unwrap_or(""));
            self.weekdays = draft.weekdays.unwrap_or(127);
            self.enabled = draft.enabled.as_deref() == Some("1");
            self.open = true;
            if let Some(preview) = &submission.preview {
                self.preview = Some(preview.clone());
                self.revision = draft.revision;
            }
        }
        self
    }
}

fn format_minute(minute: u16) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

async fn show(
    app: &App,
    feedback: Result<Option<&'static str>>,
    draft: Option<ScheduleSubmission<'_>>,
    report_draft: Option<&ReportForm>,
) -> Response {
    let channels: Vec<ChannelView> = match app.db.managed_channels(&app.config).await {
        Ok(rows) => rows.into_iter().map(ChannelView::from).collect(),
        Err(reason) => return error(StatusCode::INTERNAL_SERVER_ERROR, reason),
    };
    let server_views = async {
        let names = app.db.connections().await?;
        let mut views = Vec::new();
        for guild in channels.iter().map(|c| c.guild).collect::<BTreeSet<_>>() {
            let profile = app.db.server_prompt(guild).await?;
            let enabled = app
                .db
                .available_connections(&app.config, Some(guild))
                .await?;
            views.push(ServerView {
                guild,
                channels: channels
                    .iter()
                    .filter(|c| c.guild == guild)
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                prompt: profile.map(|p| app.secrets.redact(&p)).unwrap_or_default(),
                connections: names
                    .iter()
                    .map(|(name, _)| (name.clone(), enabled.contains(name)))
                    .collect(),
            });
        }
        Ok(views)
    }
    .await;
    let servers = match server_views {
        Ok(views) => views,
        Err(reason) => return error(StatusCode::INTERNAL_SERVER_ERROR, reason),
    };
    let schedules = match app.db.schedules().await {
        Ok(rows) => rows
            .into_iter()
            .map(|(schedule, outcome)| {
                let target = format!("{}:{}", schedule.target.guild, schedule.target.channel);
                let target_name = channels
                    .iter()
                    .find(|channel| channel.id == target)
                    .map_or_else(
                        || format!("Channel {} unavailable", schedule.target.channel),
                        |channel| channel.name.clone(),
                    );
                let (last, failure) = match outcome {
                    Some(run) => (
                        Some(match run.status.as_str() {
                            "completed" if run.skipped => "Last run skipped",
                            "completed" => "Last run posted",
                            "failed" => "Last run failed",
                            _ => "Run in progress",
                        }),
                        run.failure,
                    ),
                    None => (None, None),
                };
                let name = app.secrets.redact(&schedule.name);
                let (weekdays, time, hours, start_time, timing) = match schedule.recurrence {
                    Recurrence::Calendar { weekdays, minute } => {
                        let time = format_minute(minute);
                        let label = REPEATS
                            .iter()
                            .find(|entry| entry.0 == weekdays)
                            .map_or("Custom days", |entry| entry.1);
                        let timing = format!("{label} at {time} UTC");
                        (weekdays, time, String::new(), String::new(), timing)
                    }
                    Recurrence::Hourly {
                        hours,
                        start_minute,
                    } => {
                        let unit = if hours.get() == 1 { "hour" } else { "hours" };
                        let start_time = start_minute.map(format_minute).unwrap_or_default();
                        let timing = if start_minute.is_some() {
                            format!("Every {hours} {unit} · Start {start_time} UTC")
                        } else {
                            format!("Every {hours} {unit}")
                        };
                        (0, "09:00".into(), hours.to_string(), start_time, timing)
                    }
                };
                ScheduleView {
                    timing,
                    next: schedule
                        .next_at
                        .and_then(|ts| DateTime::<Utc>::from_timestamp(ts, 0))
                        .map(|date| date.format("%d %b %Y at %H:%M UTC").to_string()),
                    editor: ScheduleEditor {
                        id: schedule.id,
                        revision: schedule.revision,
                        name: name.clone(),
                        target,
                        weekdays,
                        time,
                        hours,
                        start_time,
                        report_alias: schedule.report_alias.unwrap_or_default(),
                        prompt: app.secrets.redact(&schedule.prompt),
                        enabled: schedule.next_at.is_some(),
                        open: false,
                        preview: None,
                    }
                    .with_draft(app, draft.as_ref()),
                    name,
                    target_name,
                    last,
                    failure,
                }
            })
            .collect(),
        Err(reason) => return error(StatusCode::INTERNAL_SERVER_ERROR, reason),
    };
    let reports = match app.db.report_prompts().await {
        Ok(rows) => rows
            .into_iter()
            .map(|(alias, prompt, published)| {
                let edit =
                    report_draft.filter(|draft| draft.action != "create" && draft.alias == alias);
                let prompt = edit
                    .filter(|draft| draft.action == "save")
                    .map_or(prompt.as_str(), |draft| draft.prompt.as_str());
                ReportEditor {
                    alias,
                    prompt: app.secrets.redact(prompt),
                    open: edit.is_some(),
                    published,
                }
            })
            .collect(),
        Err(reason) => return error(StatusCode::INTERNAL_SERVER_ERROR, reason),
    };
    let new_report = report_draft.filter(|draft| draft.action == "create");
    let mut chrome = Chrome::new(app, "Channels & updates");
    match feedback {
        Ok(notice) => chrome.notice = notice,
        Err(problem) => chrome.problem = Some(problem),
    }
    render(DeliveryPage {
        chrome,
        channels,
        servers,
        schedules,
        reports,
        new_report: ReportEditor {
            alias: new_report.map_or_else(String::new, |draft| app.secrets.redact(&draft.alias)),
            prompt: new_report.map_or_else(String::new, |draft| app.secrets.redact(&draft.prompt)),
            open: new_report.is_some(),
            published: 0,
        },
        repeats: &REPEATS,
        max_schedule_prompt: MAX_SCHEDULE_PROMPT_BYTES,
        new_schedule: ScheduleEditor {
            id: 0,
            revision: 0,
            name: String::new(),
            target: String::new(),
            weekdays: 127,
            time: "09:00".into(),
            hours: String::new(),
            start_time: String::new(),
            report_alias: String::new(),
            prompt: String::new(),
            enabled: true,
            open: false,
            preview: None,
        }
        .with_draft(app, draft.as_ref()),
    })
}
