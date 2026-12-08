use std::path::Path;

use sqlx::{
    Any, AnyConnection, AssertSqlSafe, Connection, Transaction, query, query_as, query_scalar,
};

use super::{Db, INITIAL_PROMPT, StorageResult, sqlite_url};
use crate::config::{DatabaseBackend, Result};

// Parents precede children so that constraints stay enabled throughout the import.
const TABLES: &[(&str, &str, bool)] = &[
    ("prompt_versions", "id,body,published_at", true),
    ("prompt_state", "id,active,draft", false),
    (
        "attempts",
        "id,message_id,kind,prompt_version,started_at,status,failure",
        true,
    ),
    (
        "model_calls",
        "id,attempt,model,input,cached,output,estimated_usd",
        true,
    ),
    (
        "mcp_tool_calls",
        "id,attempt,started_at,source,connection,tool,selectors,status,duration_ms,http_status,rpc_error_code,tool_error_code,result_trimmed,failure",
        true,
    ),
    (
        "research_cases",
        "attempt,captured_at,question,reply",
        false,
    ),
    ("connections", "name,endpoint", false),
    ("server_profiles", "guild_id,prompt", false),
    ("server_connections", "guild_id,connection", false),
    ("allowed_tools", "connection,tool", false),
    (
        "dashboard_connections",
        "connection,id,oauth,client_id,scopes",
        false,
    ),
    ("oauth_credentials", "connection_id,ciphertext", false),
    ("discord_groups", "id,name,allow_dm", true),
    ("discord_group_members", "group_id,user_id", false),
    ("group_tool_grants", "connection,tool,group_id", false),
    ("group_dm_tool_grants", "connection,tool,group_id", false),
    (
        "discord_channels",
        "guild_id,channel_id,label,replies,dashboard",
        false,
    ),
    (
        "channel_tool_grants",
        "connection,tool,guild_id,channel_id",
        false,
    ),
    ("dm_tool_grants", "connection,tool", false),
    ("report_prompts", "alias,prompt", false),
    (
        "report_scripts",
        "alias,version,source,released,published",
        false,
    ),
    (
        "schedules",
        "id,name,guild_id,channel_id,prompt,weekdays,minute,next_at,revision,interval_hours,interval_start_minute,report_alias",
        true,
    ),
    ("scheduled_runs", "attempt,schedule,due_at,skipped", false),
];

impl Db {
    pub async fn import_sqlite(&self, path: &Path) -> Result<()> {
        if self.backend != DatabaseBackend::Postgres {
            return Err("SQLite import requires a PostgreSQL destination");
        }
        let mut source = AnyConnection::connect(&sqlite_url(path, "ro")?)
            .await
            .map_err(|_| "Could not open the SQLite snapshot for reading")?;
        let mut snapshot = source.begin().await.db()?;
        let active: Option<i64> = query_scalar("SELECT active FROM prompt_state WHERE id=1")
            .fetch_optional(&mut *snapshot)
            .await
            .db()?;
        if active.is_none() {
            return Err("The SQLite snapshot is missing its active prompt");
        }

        let mut destination = self.transaction().await?;
        let tables = TABLES
            .iter()
            .map(|(table, _, _)| *table)
            .collect::<Vec<_>>()
            .join(", ");
        // Only identifiers from TABLES are interpolated. Snapshot columns and values stay in bind parameters.
        query(AssertSqlSafe(format!(
            "LOCK TABLE {tables} IN EXCLUSIVE MODE"
        )))
        .execute(&mut *destination)
        .await
        .db()?;
        let seeded: i64 = query_scalar(
            "SELECT count(*) FROM prompt_state p JOIN prompt_versions v ON p.active=v.id
             WHERE p.id=1 AND v.id=1 AND p.draft IS NULL AND v.body=$1",
        )
        .bind(INITIAL_PROMPT)
        .fetch_one(&mut *destination)
        .await
        .db()?;
        let count = TABLES
            .iter()
            .filter(|(table, _, _)| *table != "prompt_state")
            .map(|(table, _, _)| format!("(SELECT count(*) FROM {table})"))
            .collect::<Vec<_>>()
            .join(" + ");
        let records: i64 = query_scalar(AssertSqlSafe(format!("SELECT CAST({count} AS BIGINT)")))
            .fetch_one(&mut *destination)
            .await
            .db()?;
        if seeded != 1 || records != 1 {
            return Err("The PostgreSQL destination already contains bot data");
        }
        sqlx::raw_sql("DELETE FROM prompt_state; DELETE FROM prompt_versions;")
            .execute(&mut *destination)
            .await
            .db()?;
        for &(table, columns, identity) in TABLES {
            copy_table(&mut snapshot, &mut destination, table, columns).await?;
            if identity {
                let sql = format!(
                    "SELECT setval(pg_get_serial_sequence($1,'id'), coalesce(max(id),0)+1,false) FROM {table}"
                );
                query(AssertSqlSafe(sql))
                    .bind(table)
                    .execute(&mut *destination)
                    .await
                    .db()?;
            }
        }
        destination.commit().await.db()?;
        snapshot.commit().await.db()?;
        Ok(())
    }
}

async fn copy_table(
    source: &mut Transaction<'_, Any>,
    destination: &mut Transaction<'_, Any>,
    table: &'static str,
    columns: &'static str,
) -> Result<()> {
    let source_columns: Vec<String> = query_scalar("SELECT name FROM pragma_table_info($1)")
        .bind(table)
        .fetch_all(&mut **source)
        .await
        .db()?;
    if source_columns.is_empty() {
        return Ok(());
    }
    let columns = columns
        .split(',')
        .map(|column| {
            if !source_columns.iter().any(|source| source == column) {
                if column == "skipped" {
                    return Ok("'skipped',0".into());
                }
                if matches!(
                    column,
                    "interval_hours" | "interval_start_minute" | "report_alias"
                ) {
                    return Ok(format!("'{column}',NULL"));
                }
                return Err("A table in the SQLite snapshot is missing required columns");
            }
            let value = if column == "ciphertext" {
                "hex(ciphertext)"
            } else {
                column
            };
            Ok(format!("'{column}',{value}"))
        })
        .collect::<Result<Vec<_>>>()?
        .join(",");
    let read = format!(
        "SELECT rowid, json_object({columns}) FROM {table} WHERE rowid>$1 ORDER BY rowid LIMIT 500"
    );
    let insert = if table == "oauth_credentials" {
        "INSERT INTO oauth_credentials (connection_id,ciphertext) SELECT item->>'connection_id', decode(item->>'ciphertext','hex')
         FROM (SELECT CAST($1 AS json) AS item) data".to_owned()
    } else {
        format!(
            "INSERT INTO {table} SELECT * FROM json_populate_record(NULL::{table}, CAST($1 AS json))"
        )
    };
    let mut cursor = i64::MIN;
    loop {
        let rows: Vec<(i64, String)> = query_as(AssertSqlSafe(read.as_str()))
            .bind(cursor)
            .fetch_all(&mut **source)
            .await
            .db()?;
        if rows.is_empty() {
            return Ok(());
        }
        for (rowid, payload) in rows {
            query(AssertSqlSafe(insert.as_str()))
                .bind(payload)
                .execute(&mut **destination)
                .await
                .db()?;
            cursor = rowid;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{channels::ChannelKey, config::Config, db::DashboardConnection};

    #[tokio::test]
    async fn transfers_snapshot_and_ciphertext_to_an_empty_postgres_database() {
        if std::env::var_os("DISCORD_AI_TEST_POSTGRES_URL").is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.sqlite");
        let source = Db::open(&path).await.unwrap();
        assert!(source.save_draft(1, "Imported prompt").await.unwrap());
        let published = source.prompts().await.unwrap().draft.unwrap().id;
        assert!(source.publish(published).await.unwrap());
        let target = ChannelKey {
            guild: 100,
            channel: 200,
        };
        assert!(
            source
                .add_channel(&Config::default(), target, "updates", true)
                .await
                .unwrap()
        );
        let connection = DashboardConnection {
            id: "encrypted-fixture".into(),
            oauth: true,
            client_id: None,
            scopes: String::new(),
        };
        assert!(
            source
                .add_connection(
                    "reporting",
                    "https://example.invalid/mcp",
                    Some(&connection)
                )
                .await
                .unwrap()
        );
        source
            .save_server_profile(100, "Local instructions", &["reporting".into()])
            .await
            .unwrap();
        let ciphertext = [1_u8, 205, 17, 0, 248];
        query("INSERT INTO oauth_credentials(connection_id,ciphertext) VALUES ($1,$2)")
            .bind(&connection.id)
            .bind(ciphertext.as_slice())
            .execute(&source.pool)
            .await
            .unwrap();
        let prior = source.begin_reply(555).await.unwrap().unwrap();
        source.finish(prior.id, None).await.unwrap();
        source.pool.close().await;

        let destination = Db::fixture().await;
        destination.import_sqlite(&path).await.unwrap();
        assert_eq!(
            destination.server_prompt(100).await.unwrap().as_deref(),
            Some("Local instructions")
        );
        assert!(
            destination
                .available_connections(&Config::default(), Some(100))
                .await
                .unwrap()
                .contains("reporting")
        );
        assert!(
            destination
                .available_connections(&Config::default(), Some(200))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            destination.prompts().await.unwrap().active.body,
            "Imported prompt"
        );
        assert!(
            destination
                .replies_enabled(&Config::default(), target)
                .await
                .unwrap()
        );
        assert_eq!(
            destination.oauth_payload(&connection.id).await.unwrap(),
            Some(ciphertext.to_vec())
        );
        assert!(destination.begin_reply(555).await.unwrap().is_none());
        assert!(destination.begin_reply(556).await.unwrap().unwrap().id > prior.id);
        assert!(
            destination
                .save_draft(published, "Next draft")
                .await
                .unwrap()
        );
        assert!(destination.prompts().await.unwrap().draft.unwrap().id > published);
        assert!(destination.import_sqlite(&path).await.is_err());
    }
}
