use chrono::{DateTime, Utc};
use sqlx::{query, query_as, query_scalar};

use crate::{
    access::Requester,
    config::Result,
    db::{Attempt, Db, StorageResult},
    workflow::App,
};

pub mod lua;

pub enum Program {
    Prompt(String),
    Lua(String),
}

#[derive(serde::Serialize)]
pub struct RunTime {
    pub slot: i64,
    pub run_at: i64,
}

impl RunTime {
    pub fn from_requester(requester: Requester) -> Self {
        match requester {
            Requester::Scheduled { slot, started, .. } => Self::new(slot, started),
            _ => {
                let now = Utc::now();
                Self::new(now, now)
            }
        }
    }

    pub fn new(slot: DateTime<Utc>, run_at: DateTime<Utc>) -> Self {
        Self {
            slot: slot.timestamp(),
            run_at: run_at.timestamp(),
        }
    }
}

impl Program {
    pub async fn run(&self, app: &App, attempt: &Attempt, requester: Requester) -> Result<String> {
        match self {
            Self::Prompt(prompt) => app.answer(attempt, prompt, requester).await,
            Self::Lua(source) => lua::run(app, attempt.id, source, requester).await,
        }
    }
}

pub struct Scripts {
    pub draft: i64,
    pub published: i64,
    pub source: String,
    pub history: Vec<i64>,
    pub has_prompt: bool,
}

impl Db {
    pub async fn report_program(&self, alias: &str) -> Result<Option<Program>> {
        let row: Option<(String, Option<String>)> = query_as(
            "SELECT r.prompt, s.source FROM report_prompts r
             LEFT JOIN report_scripts s ON r.alias=s.alias AND s.published=1 WHERE r.alias=$1",
        )
        .bind(alias)
        .fetch_optional(&self.pool)
        .await
        .db()?;
        Ok(row.and_then(|(prompt, source)| match source {
            Some(source) => Some(Program::Lua(source)),
            None if !prompt.is_empty() => Some(Program::Prompt(prompt)),
            None => None,
        }))
    }

    pub async fn report_scripts(&self, alias: &str) -> Result<Option<Scripts>> {
        let mut tx = self.transaction().await?;
        let prompt: Option<String> =
            query_scalar("SELECT prompt FROM report_prompts WHERE alias=$1")
                .bind(alias)
                .fetch_optional(&mut *tx)
                .await
                .db()?;
        let Some(prompt) = prompt else {
            return Ok(None);
        };
        let mut rows: Vec<(i64, i64, i64)> = query_as(
            "SELECT version, published, released FROM report_scripts WHERE alias=$1 ORDER BY version DESC",
        ).bind(alias).fetch_all(&mut *tx).await.db()?;
        let draft = rows.first().map_or(0, |row| row.0);
        let source = if draft == 0 {
            String::new()
        } else {
            query_scalar("SELECT source FROM report_scripts WHERE alias=$1 AND version=$2")
                .bind(alias)
                .bind(draft)
                .fetch_one(&mut *tx)
                .await
                .db()?
        };
        let published = rows.iter().find(|row| row.1 == 1).map_or(0, |row| row.0);
        let history = rows
            .drain(..)
            .filter(|row| row.2 == 1)
            .map(|row| row.0)
            .collect();
        tx.commit().await.db()?;
        Ok(Some(Scripts {
            draft,
            published,
            source,
            history,
            has_prompt: !prompt.is_empty(),
        }))
    }

    pub async fn save_script(
        &self,
        alias: &str,
        draft: i64,
        source: &str,
        create: bool,
    ) -> Result<()> {
        let mut tx = self.transaction().await?;
        let statement = if create {
            "INSERT INTO report_prompts(alias,prompt) VALUES ($1,'') ON CONFLICT(alias) DO NOTHING"
        } else {
            // Serialize revisions for this alias across database connections.
            "UPDATE report_prompts SET prompt=prompt WHERE alias=$1"
        };
        if query(statement)
            .bind(alias)
            .execute(&mut *tx)
            .await
            .db()?
            .rows_affected()
            != 1
        {
            return Err("The report alias already exists or was removed");
        }
        let latest: i64 =
            query_scalar("SELECT coalesce(max(version),0) FROM report_scripts WHERE alias=$1")
                .bind(alias)
                .fetch_one(&mut *tx)
                .await
                .db()?;
        if latest != draft {
            return Err("The draft changed. Reload the report and try again.");
        }
        query("INSERT INTO report_scripts(alias,version,source) VALUES($1,$2,$3)")
            .bind(alias)
            .bind(latest + 1)
            .bind(source)
            .execute(&mut *tx)
            .await
            .db()?;
        tx.commit().await.db()
    }

    pub async fn publish_script(
        &self,
        alias: &str,
        version: i64,
        published: i64,
        rollback: bool,
    ) -> Result<()> {
        let mut tx = self.transaction().await?;
        let prompt: Option<String> =
            query_scalar("UPDATE report_prompts SET prompt=prompt WHERE alias=$1 RETURNING prompt")
                .bind(alias)
                .fetch_optional(&mut *tx)
                .await
                .db()?;
        let Some(prompt) = prompt else {
            return Err("The report was removed");
        };
        let current: i64 = query_scalar(
            "SELECT coalesce(max(version),0) FROM report_scripts WHERE alias=$1 AND published=1",
        )
        .bind(alias)
        .fetch_one(&mut *tx)
        .await
        .db()?;
        if current != published {
            return Err("The published report changed. Reload the report and try again.");
        }
        let allowed = if rollback && version == 0 {
            !prompt.is_empty()
        } else if rollback {
            query_scalar::<_, i64>(
                "SELECT count(*) FROM report_scripts WHERE alias=$1 AND version=$2 AND released=1",
            )
            .bind(alias)
            .bind(version)
            .fetch_one(&mut *tx)
            .await
            .db()?
                == 1
        } else {
            let latest: i64 =
                query_scalar("SELECT coalesce(max(version),0) FROM report_scripts WHERE alias=$1")
                    .bind(alias)
                    .fetch_one(&mut *tx)
                    .await
                    .db()?;
            version > 0 && version == latest
        };
        if !allowed {
            return Err("Select a saved draft or a previously published version");
        }
        query("UPDATE report_scripts SET published=0 WHERE alias=$1 AND published=1")
            .bind(alias)
            .execute(&mut *tx)
            .await
            .db()?;
        if version != 0 {
            query("UPDATE report_scripts SET published=1,released=1 WHERE alias=$1 AND version=$2")
                .bind(alias)
                .bind(version)
                .execute(&mut *tx)
                .await
                .db()?;
        }
        query("UPDATE schedules SET revision=revision+1 WHERE report_alias=$1")
            .bind(alias)
            .execute(&mut *tx)
            .await
            .db()?;
        tx.commit().await.db()
    }
}
