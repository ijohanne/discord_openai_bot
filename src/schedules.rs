use std::{num::NonZeroU16, sync::Arc, time::Duration};

use chrono::{DateTime, Datelike, Days, NaiveTime, Timelike, Utc};
use sqlx::{Row, any::AnyRow, query, query_as, query_scalar};

use crate::{
    access::Requester,
    channels::ChannelKey,
    config::{Config, Result, identifier},
    db::{Attempt, Db, StorageResult, active_prompt},
    discord, reports,
    workflow::App,
};

pub const REPEATS: [(u8, &str); 9] = [
    (127, "Every day"),
    (31, "Weekdays"),
    (1, "Monday"),
    (2, "Tuesday"),
    (4, "Wednesday"),
    (8, "Thursday"),
    (16, "Friday"),
    (32, "Saturday"),
    (64, "Sunday"),
];
const GRACE_SECONDS: i64 = 10 * 60;

#[derive(Clone, Copy)]
pub enum Recurrence {
    Calendar {
        weekdays: u8,
        minute: u16,
    },
    Hourly {
        hours: NonZeroU16,
        start_minute: Option<u16>,
    },
}

impl Recurrence {
    pub fn calendar(weekdays: u8, time: &str) -> Option<Self> {
        if !REPEATS.iter().any(|(value, _)| *value == weekdays) {
            return None;
        }
        Some(Self::Calendar {
            weekdays,
            minute: parse_minute(time)?,
        })
    }

    pub fn next_after(self, time: DateTime<Utc>) -> i64 {
        let (weekdays, minute) = match self {
            Self::Calendar { weekdays, minute } => (weekdays, minute),
            Self::Hourly {
                start_minute: Some(minute),
                ..
            } => (127, minute),
            Self::Hourly {
                hours,
                start_minute: None,
            } => {
                return time.timestamp() + i64::from(hours.get()) * 3600;
            }
        };
        for offset in 0..=7 {
            let day = time.date_naive() + Days::new(offset);
            if weekdays & (1 << day.weekday().num_days_from_monday()) != 0 {
                let occurrence = day
                    .and_hms_opt((minute / 60).into(), (minute % 60).into(), 0)
                    .expect("minute is constrained to one day")
                    .and_utc();
                if occurrence > time {
                    return occurrence.timestamp();
                }
            }
        }
        unreachable!("weekday mask contains at least one day")
    }

    fn due_and_next(self, due: i64, now: DateTime<Utc>) -> (i64, i64) {
        match self {
            Self::Calendar { .. } => (due, self.next_after(now)),
            Self::Hourly { hours, .. } => {
                let period = i64::from(hours.get()) * 3600;
                let latest = now.timestamp() - (now.timestamp() - due).rem_euclid(period);
                (latest, latest + period)
            }
        }
    }
}

pub fn parse_minute(time: &str) -> Option<u16> {
    let time = NaiveTime::parse_from_str(time, "%H:%M").ok()?;
    Some((time.hour() * 60 + time.minute()) as u16)
}

pub fn normalize_report_alias(input: &str) -> Option<String> {
    let alias = input
        .split(|c: char| c == '-' || c == '_' || c.is_ascii_whitespace())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase();
    identifier(&alias, 32).then_some(alias)
}

pub struct Schedule {
    pub id: i64,
    pub name: String,
    pub target: ChannelKey,
    pub prompt: String,
    pub report_alias: Option<String>,
    pub recurrence: Recurrence,
    pub next_at: Option<i64>,
    pub revision: i64,
}

pub struct ScheduleRun {
    pub schedule: Schedule,
    pub attempt: Attempt,
    pub due_at: DateTime<Utc>,
    script: Option<String>,
}

pub struct LastRun {
    pub status: String,
    pub failure: Option<String>,
    pub skipped: bool,
}

fn row_schedule(row: &AnyRow) -> Result<Schedule> {
    let target = ChannelKey::from_ids(row.try_get(2).db()?, row.try_get(3).db()?)
        .ok_or("Invalid channel in saved schedule")?;
    let recurrence = if let Some(hours) = row.try_get::<Option<i64>, _>(9).db()? {
        let hours = u16::try_from(hours)
            .ok()
            .and_then(NonZeroU16::new)
            .ok_or("Invalid stored schedule interval")?;
        let start_minute = row
            .try_get::<Option<i64>, _>(10)
            .db()?
            .map(u16::try_from)
            .transpose()
            .map_err(|_| "Invalid stored schedule start time")?;
        Recurrence::Hourly {
            hours,
            start_minute,
        }
    } else {
        Recurrence::Calendar {
            weekdays: row
                .try_get::<i64, _>(5)
                .db()?
                .try_into()
                .map_err(|_| "Invalid stored schedule weekdays")?,
            minute: row
                .try_get::<i64, _>(6)
                .db()?
                .try_into()
                .map_err(|_| "Invalid stored schedule time")?,
        }
    };
    Ok(Schedule {
        id: row.try_get(0).db()?,
        name: row.try_get(1).db()?,
        target,
        prompt: row.try_get(4).db()?,
        report_alias: row.try_get(11).db()?,
        recurrence,
        next_at: row.try_get(7).db()?,
        revision: row.try_get(8).db()?,
    })
}

impl Db {
    pub async fn report_aliases(&self) -> Result<Vec<String>> {
        query_scalar("SELECT r.alias FROM report_prompts r WHERE r.prompt<>'' OR EXISTS
                      (SELECT 1 FROM report_scripts s WHERE s.alias=r.alias AND s.published=1) ORDER BY r.alias")
            .fetch_all(&self.pool)
            .await
            .db()
    }

    pub async fn report_prompts(&self) -> Result<Vec<(String, String, i64)>> {
        query_as(
            "SELECT r.alias, r.prompt, coalesce(s.version,0) FROM report_prompts r
                  LEFT JOIN report_scripts s ON r.alias=s.alias AND s.published=1 ORDER BY r.alias",
        )
        .fetch_all(&self.pool)
        .await
        .db()
    }

    pub async fn save_report_prompt(
        &self,
        alias: &str,
        prompt: &str,
        create: bool,
    ) -> Result<bool> {
        let mut tx = self.transaction().await?;
        let statement = if create {
            "INSERT INTO report_prompts(alias,prompt) VALUES ($1,$2) ON CONFLICT(alias) DO NOTHING"
        } else {
            "UPDATE report_prompts SET prompt=$2 WHERE alias=$1"
        };
        let changed = query(statement)
            .bind(alias)
            .bind(prompt)
            .execute(&mut *tx)
            .await
            .db()?
            .rows_affected()
            == 1;
        if changed && !create {
            query("UPDATE schedules SET revision=revision+1 WHERE report_alias=$1")
                .bind(alias)
                .execute(&mut *tx)
                .await
                .db()?;
        }
        tx.commit().await.db()?;
        Ok(changed)
    }

    pub async fn remove_report_prompt(&self, alias: &str) -> Result<bool> {
        Ok(query(
            "DELETE FROM report_prompts WHERE alias=$1
                  AND NOT EXISTS (SELECT 1 FROM schedules WHERE report_alias=$1)",
        )
        .bind(alias)
        .execute(&self.pool)
        .await
        .db()?
        .rows_affected()
            == 1)
    }

    pub async fn schedules(&self) -> Result<Vec<(Schedule, Option<LastRun>)>> {
        query(
            "SELECT s.id, s.name, s.guild_id, s.channel_id, s.prompt, s.weekdays, s.minute, s.next_at, s.revision,
                    s.interval_hours, s.interval_start_minute, s.report_alias, a.status, a.failure, coalesce(r.skipped,0)
             FROM schedules s LEFT JOIN scheduled_runs r ON r.attempt=(
                SELECT attempt FROM scheduled_runs WHERE schedule=s.id ORDER BY due_at DESC LIMIT 1
             ) LEFT JOIN attempts a ON a.id=r.attempt ORDER BY s.name, s.id",
        ).fetch_all(&self.pool).await.db()?.iter().map(|row| {
            let status = row.try_get::<Option<String>,_>(12).db()?;
            let failure = row.try_get(13).db()?;
            let skipped = row.try_get::<i64, _>(14).db()? != 0;
            Ok((row_schedule(row)?, status.map(|status| LastRun { status, failure, skipped })))
        }).collect()
    }

    pub async fn save_schedule(&self, config: &Config, schedule: &Schedule) -> Result<bool> {
        let target = schedule.target;
        let guild = target.guild.to_string();
        let channel = target.channel.to_string();
        let (weekdays, minute, interval_hours, interval_start_minute) = match schedule.recurrence {
            Recurrence::Calendar { weekdays, minute } => {
                (i64::from(weekdays), i64::from(minute), None, None)
            }
            // Calendar columns are required by the schema and unused for hourly schedules.
            Recurrence::Hourly {
                hours,
                start_minute,
            } => (
                127,
                0,
                Some(i64::from(hours.get())),
                start_minute.map(i64::from),
            ),
        };
        let mut tx = self.transaction().await?;
        if !config.allows(target.guild, target.channel) {
            let exists: i64 = query_scalar(
                "SELECT CASE WHEN EXISTS(SELECT 1 FROM discord_channels WHERE guild_id=$1 AND channel_id=$2 AND dashboard=1) THEN CAST(1 AS BIGINT) ELSE CAST(0 AS BIGINT) END",
            ).bind(&guild).bind(&channel).fetch_one(&mut *tx).await.db()?;
            if exists == 0 {
                return Ok(false);
            }
        }
        let sql = if schedule.id == 0 {
            "INSERT INTO schedules(name, guild_id, channel_id, prompt, weekdays, minute, interval_hours, interval_start_minute, next_at, report_alias)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)"
        } else {
            "UPDATE schedules SET name=$1, guild_id=$2, channel_id=$3, prompt=$4, weekdays=$5, minute=$6,
                interval_hours=$7, interval_start_minute=$8, report_alias=$10,
                next_at=CASE WHEN interval_hours=$7 AND coalesce(interval_start_minute,-1)=coalesce($8,-1)
                         AND $9 IS NOT NULL THEN coalesce(next_at,$9) ELSE $9 END,
                revision=revision+1 WHERE id=$11 AND revision=$12"
        };
        let mut statement = query(sql)
            .bind(&schedule.name)
            .bind(guild)
            .bind(channel)
            .bind(&schedule.prompt)
            .bind(weekdays)
            .bind(minute)
            .bind(interval_hours)
            .bind(interval_start_minute)
            .bind(schedule.next_at)
            .bind(schedule.report_alias.as_deref());
        if schedule.id != 0 {
            statement = statement.bind(schedule.id).bind(schedule.revision);
        }
        let changed = statement.execute(&mut *tx).await.db()?.rows_affected() == 1;
        tx.commit().await.db()?;
        Ok(changed)
    }

    pub async fn remove_schedule(&self, id: i64, revision: i64) -> Result<bool> {
        Ok(query("DELETE FROM schedules WHERE id=$1 AND revision=$2")
            .bind(id)
            .bind(revision)
            .execute(&self.pool)
            .await
            .db()?
            .rows_affected()
            == 1)
    }

    pub async fn claim_schedule(&self, now: DateTime<Utc>) -> Result<Option<ScheduleRun>> {
        let mut tx = self.transaction().await?;
        let result = loop {
            let Some(row) = query(
                "SELECT s.id, s.name, s.guild_id, s.channel_id, coalesce(p.prompt,s.prompt), s.weekdays,
                        s.minute, s.next_at, s.revision, s.interval_hours, s.interval_start_minute, s.report_alias, script.source
                 FROM schedules s LEFT JOIN report_prompts p ON p.alias=s.report_alias
                 LEFT JOIN report_scripts script ON script.alias=s.report_alias AND script.published=1
                 WHERE s.next_at<=$1 ORDER BY s.next_at, s.id LIMIT 1",
            ).bind(now.timestamp()).fetch_optional(&mut *tx).await.db()?
            else { break None; };
            let schedule = row_schedule(&row)?;
            let previous = schedule.next_at.expect("query only returns scheduled rows");
            let (due, next) = schedule.recurrence.due_and_next(previous, now);
            let changed =
                query("UPDATE schedules SET next_at=$1 WHERE id=$2 AND next_at=$3 AND revision=$4")
                    .bind(next)
                    .bind(schedule.id)
                    .bind(previous)
                    .bind(schedule.revision)
                    .execute(&mut *tx)
                    .await
                    .db()?
                    .rows_affected()
                    == 1;
            if !changed || now.timestamp() - due > GRACE_SECONDS {
                continue;
            }
            let claimed: i64 = query_scalar("SELECT CASE WHEN EXISTS(SELECT 1 FROM scheduled_runs WHERE schedule=$1 AND due_at=$2) THEN CAST(1 AS BIGINT) ELSE CAST(0 AS BIGINT) END")
                .bind(schedule.id).bind(due).fetch_one(&mut *tx).await.db()?;
            if claimed != 0 {
                continue;
            }
            let prompt = active_prompt(&mut tx).await?;
            let id: i64 = query_scalar(
                "INSERT INTO attempts(kind,prompt_version) VALUES ('Discord',$1) RETURNING id",
            )
            .bind(prompt.id)
            .fetch_one(&mut *tx)
            .await
            .db()?;
            query("INSERT INTO scheduled_runs(attempt,schedule,due_at) VALUES ($1,$2,$3)")
                .bind(id)
                .bind(schedule.id)
                .bind(due)
                .execute(&mut *tx)
                .await
                .db()?;
            break Some(ScheduleRun {
                schedule,
                attempt: Attempt { id, prompt },
                due_at: DateTime::from_timestamp(due, 0).ok_or("Invalid scheduled slot time")?,
                script: row.try_get(12).db()?,
            });
        };
        tx.commit().await.db()?;
        Ok(result)
    }

    async fn schedule_is_current(&self, schedule: &Schedule) -> Result<bool> {
        let exists: i64 = query_scalar(
            "SELECT CASE WHEN EXISTS(SELECT 1 FROM schedules WHERE id=$1 AND revision=$2 AND next_at IS NOT NULL) THEN CAST(1 AS BIGINT) ELSE CAST(0 AS BIGINT) END",
        ).bind(schedule.id).bind(schedule.revision).fetch_one(&self.pool).await.db()?;
        Ok(exists != 0)
    }

    async fn mark_schedule_skipped(&self, attempt: i64) -> Result<()> {
        query("UPDATE scheduled_runs SET skipped=1 WHERE attempt=$1")
            .bind(attempt)
            .execute(&self.pool)
            .await
            .db()?;
        Ok(())
    }
}

pub fn no_post_reason(text: &str) -> Option<&str> {
    let tail = text.trim().strip_prefix("NO_POST")?;
    (tail.is_empty() || tail.starts_with([' ', '\n', '\r', '\t', ':'])).then(|| {
        tail.trim_start_matches(|c: char| c.is_whitespace() || c == ':' || c == '-' || c == '—')
    })
}
pub async fn run(app: Arc<App>) {
    let mut timer = tokio::time::interval(Duration::from_secs(5));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        timer.tick().await;
        let Ok(_slot) = app.slots.try_acquire() else {
            continue;
        };
        if let Err(reason) = execute_next(&app, Utc::now()).await {
            eprintln!("{reason}");
        }
    }
}

pub async fn execute_next(app: &App, now: DateTime<Utc>) -> Result<()> {
    if let Some(run) = app.db.claim_schedule(now).await? {
        let failure = deliver(app, &run, now).await.err();
        discord::finish(app, run.attempt.id, failure).await;
    }
    Ok(())
}

pub async fn verify_target(app: &App, target: ChannelKey) -> Result<()> {
    if !app.db.channel_exists(&app.config, target).await? {
        return Err("The scheduled target channel was removed");
    }
    discord::verify_channel(app, target).await
}

async fn deliver(app: &App, run: &ScheduleRun, started: DateTime<Utc>) -> Result<()> {
    let schedule = &run.schedule;
    verify_target(app, schedule.target).await?;
    if !app.db.schedule_is_current(schedule).await? {
        return Err("The schedule was paused or changed");
    }
    let requester = Requester::Scheduled {
        channel: schedule.target,
        slot: run.due_at,
        started,
    };
    let text = match &run.script {
        Some(source) => reports::lua::run(app, run.attempt.id, source, requester).await?,
        None => {
            app.answer(&run.attempt, &schedule.prompt, requester)
                .await?
        }
    };
    if no_post_reason(&text).is_some() {
        return app.db.mark_schedule_skipped(run.attempt.id).await;
    }
    if !app.db.schedule_is_current(schedule).await?
        || !app.db.channel_exists(&app.config, schedule.target).await?
    {
        return Err("The schedule or channel changed before delivery");
    }
    discord::post(
        app,
        schedule.target.channel,
        &format!("s{}", run.attempt.id),
        &text,
        None,
    )
    .await
    .map(|_| ())
}
