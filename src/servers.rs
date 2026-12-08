use std::collections::BTreeSet;

use sqlx::{query, query_as, query_scalar};

use crate::{
    config::{Config, Result},
    db::{Db, StorageResult},
};

impl Db {
    pub async fn server_prompt(&self, guild: u64) -> Result<Option<String>> {
        query_scalar("SELECT prompt FROM server_profiles WHERE guild_id=$1")
            .bind(guild.to_string())
            .fetch_optional(&self.pool)
            .await
            .db()
    }

    pub async fn save_server_profile(
        &self,
        guild: u64,
        prompt: &str,
        connections: &[String],
    ) -> Result<()> {
        let guild = guild.to_string();
        let mut tx = self.transaction().await?;
        query("INSERT INTO server_profiles(guild_id,prompt) VALUES($1,$2) ON CONFLICT(guild_id) DO UPDATE SET prompt=excluded.prompt")
            .bind(&guild).bind(prompt).execute(&mut *tx).await.db()?;
        query("DELETE FROM server_connections WHERE guild_id=$1")
            .bind(&guild)
            .execute(&mut *tx)
            .await
            .db()?;
        for connection in connections {
            query("INSERT INTO server_connections(guild_id,connection) VALUES($1,$2)")
                .bind(&guild)
                .bind(connection)
                .execute(&mut *tx)
                .await
                .map_err(|_| "The connection list changed. Reload the page and try again.")?;
        }
        tx.commit().await.db()
    }

    /// The original single-server installation keeps its grants until profiles are configured.
    /// Two saved guilds always require explicit assignments, even during initial setup.
    pub async fn available_connections(
        &self,
        config: &Config,
        guild: Option<u64>,
    ) -> Result<BTreeSet<String>> {
        let rows: Vec<(String, Option<String>)> = query_as(
            "SELECT p.guild_id,c.connection FROM server_profiles p LEFT JOIN server_connections c ON c.guild_id=p.guild_id"
        ).fetch_all(&self.pool).await.db()?;
        let guild = guild.map(|id| id.to_string());
        if !rows.is_empty() {
            return Ok(rows
                .into_iter()
                .filter(|(id, _)| Some(id) == guild.as_ref())
                .filter_map(|(_, name)| name)
                .collect());
        }
        let guilds: BTreeSet<_> = self
            .managed_channels(config)
            .await?
            .into_iter()
            .map(|c| c.key.guild.to_string())
            .collect();
        if guilds.len() > 1 || guild.as_ref().is_some_and(|id| !guilds.contains(id)) {
            return Ok(BTreeSet::new());
        }
        Ok(self
            .connections()
            .await?
            .into_iter()
            .map(|(name, _)| name)
            .collect())
    }
}
