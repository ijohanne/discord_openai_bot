use std::sync::Arc;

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
    schedules::{REPEATS, Recurrence, Schedule, verify_target},
    workflow::App,
};

#[derive(Template)]
#[template(path = "delivery.html")]
struct DeliveryPage<'a> {
    chrome: Chrome<'a>,
    channels: Vec<ChannelView>,
    schedules: Vec<ScheduleView>,
    repeats: &'static [(u8, &'static str)],
    new_schedule: ScheduleEditor,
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
    prompt: String,
    enabled: bool,
    open: bool,
    preview: Option<Result<Vec<String>>>,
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
    prompt: Option<String>,
    enabled: Option<String>,
}

struct ScheduleSubmission<'a> {
    form: &'a ScheduleForm,
    preview: Option<Result<Vec<String>>>,
}

pub(super) async fn page(State(app): State<Arc<App>>) -> Response {
    show(&app, Ok(None), None).await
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
        )
        .await;
    };
    let label = if form.action == "add_from_discord" {
        match discord::channel_label(&app, key).await {
            Ok(label) => label,
            Err(reason) => return show(&app, Err(reason), None).await,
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
    show(&app, result.map(Some), None).await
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
    show(&app, result.map(Some), draft).await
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
    )
    .await
}

async fn preview_schedule(app: &App, form: &ScheduleForm) -> Result<Vec<String>> {
    let prompt = form.prompt(app)?;
    let target = form.target()?;
    verify_target(app, target).await?;
    let _permit = app
        .slots
        .try_acquire()
        .map_err(|_| "The bot is busy. Try again shortly.")?;
    let attempt = app.db.begin_schedule_preview().await?;
    let answer = app
        .answer(&attempt, prompt, Requester::Scheduled(target))
        .await;
    discord::finish(app, attempt.id, answer.as_ref().err().copied()).await;
    let answer = answer?;
    let rendered = discord::render_markdown(&answer);
    Ok(
        discord::message_parts(&rendered, app.config.limits.max_reply_chars)
            .map(str::to_owned)
            .collect(),
    )
}

impl ScheduleForm {
    fn prompt(&self, app: &App) -> Result<&str> {
        let prompt = self.prompt.as_deref().unwrap_or("").trim();
        if prompt.is_empty() || prompt.chars().count() > 3_000 {
            return Err("Enter a prompt of up to 3,000 characters.");
        }
        if app.secrets.redact(prompt) != prompt {
            return Err("Remove credential values from the schedule.");
        }
        Ok(prompt)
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
    let prompt = form.prompt(app)?;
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
            Recurrence::Hourly(hours)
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

async fn show(
    app: &App,
    feedback: Result<Option<&'static str>>,
    draft: Option<ScheduleSubmission<'_>>,
) -> Response {
    let channels: Vec<ChannelView> = match app.db.managed_channels(&app.config).await {
        Ok(rows) => rows.into_iter().map(ChannelView::from).collect(),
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
                            "completed" => "Last run posted",
                            "failed" => "Last run failed",
                            _ => "Run in progress",
                        }),
                        run.failure,
                    ),
                    None => (None, None),
                };
                let name = app.secrets.redact(&schedule.name);
                let (weekdays, time, hours, timing) = match schedule.recurrence {
                    Recurrence::Calendar { weekdays, minute } => {
                        let time = format!("{:02}:{:02}", minute / 60, minute % 60);
                        let label = REPEATS
                            .iter()
                            .find(|entry| entry.0 == weekdays)
                            .map_or("Custom days", |entry| entry.1);
                        let timing = format!("{label} at {time} UTC");
                        (weekdays, time, String::new(), timing)
                    }
                    Recurrence::Hourly(hours) => {
                        let unit = if hours.get() == 1 { "hour" } else { "hours" };
                        (
                            0,
                            "09:00".into(),
                            hours.to_string(),
                            format!("Every {hours} {unit}"),
                        )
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
    let mut chrome = Chrome::new(app, "Channels & updates");
    match feedback {
        Ok(notice) => chrome.notice = notice,
        Err(problem) => chrome.problem = Some(problem),
    }
    render(DeliveryPage {
        chrome,
        channels,
        schedules,
        repeats: &REPEATS,
        new_schedule: ScheduleEditor {
            id: 0,
            revision: 0,
            name: String::new(),
            target: String::new(),
            weekdays: 127,
            time: "09:00".into(),
            hours: String::new(),
            prompt: String::new(),
            enabled: true,
            open: false,
            preview: None,
        }
        .with_draft(app, draft.as_ref()),
    })
}
