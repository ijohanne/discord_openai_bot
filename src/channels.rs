use std::collections::BTreeMap;

use sqlx::{query, query_as, query_scalar};

use crate::{
    config::{Config, Result},
    db::{Db, StorageResult},
};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ChannelKey {
    pub guild: u64,
    pub channel: u64,
}

impl ChannelKey {
    pub fn from_ids(guild: &str, channel: &str) -> Option<Self> {
        fn snowflake(value: &str) -> Option<u64> {
            let value = value.trim();
            if !value.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            value.parse().ok().filter(|id| *id != 0)
        }

        Some(Self {
            guild: snowflake(guild)?,
            channel: snowflake(channel)?,
        })
    }
}

pub struct ManagedChannel {
    pub key: ChannelKey,
    pub label: String,
    pub replies: bool,
    pub dashboard: bool,
}

impl Db {
    pub async fn managed_channels(&self, config: &Config) -> Result<Vec<ManagedChannel>> {
        let mut channels: BTreeMap<_, _> = config
            .channels
            .iter()
            .filter_map(|row| {
                let key = ChannelKey {
                    guild: row.guild_id.parse().ok()?,
                    channel: row.channel_id.parse().ok()?,
                };
                Some((
                    key,
                    ManagedChannel {
                        key,
                        label: row.label.clone(),
                        replies: true,
                        dashboard: false,
                    },
                ))
            })
            .collect();
        let rows: Vec<(String, String, String, i64, i64)> = query_as(
            "SELECT guild_id, channel_id, label, replies, dashboard FROM discord_channels",
        )
        .fetch_all(&self.pool)
        .await
        .db()?;
        for (guild, channel, label, replies, dashboard) in rows {
            let Some(key) = ChannelKey::from_ids(&guild, &channel) else {
                continue;
            };
            if dashboard != 0 {
                channels.insert(
                    key,
                    ManagedChannel {
                        key,
                        label,
                        replies: replies != 0,
                        dashboard: true,
                    },
                );
            } else if let Some(channel) = channels.get_mut(&key) {
                channel.replies = replies != 0;
            }
        }
        let mut rows: Vec<_> = channels.into_values().collect();
        rows.sort_by(|left, right| left.label.cmp(&right.label).then(left.key.cmp(&right.key)));
        Ok(rows)
    }

    pub async fn replies_enabled(&self, config: &Config, key: ChannelKey) -> Result<bool> {
        let configured = config.allows(key.guild, key.channel);
        let replies: Option<i64> = query_scalar(
            "SELECT replies FROM discord_channels
            WHERE guild_id=$1 AND channel_id=$2 AND (dashboard=1 OR $3=1)",
        )
        .bind(key.guild.to_string())
        .bind(key.channel.to_string())
        .bind(i64::from(configured))
        .fetch_optional(&self.pool)
        .await
        .db()?;
        Ok(replies.map_or(configured, |flag| flag != 0))
    }

    pub async fn channel_exists(&self, config: &Config, key: ChannelKey) -> Result<bool> {
        if config.allows(key.guild, key.channel) {
            return Ok(true);
        }
        let value: i64 = query_scalar(
            "SELECT CASE WHEN EXISTS(SELECT 1 FROM discord_channels WHERE guild_id=$1 AND channel_id=$2 AND dashboard=1) THEN CAST(1 AS BIGINT) ELSE CAST(0 AS BIGINT) END",
        ).bind(key.guild.to_string()).bind(key.channel.to_string()).fetch_one(&self.pool).await.db()?;
        Ok(value != 0)
    }

    pub async fn add_channel(
        &self,
        config: &Config,
        key: ChannelKey,
        label: &str,
        replies: bool,
    ) -> Result<bool> {
        if config.allows(key.guild, key.channel) {
            return Ok(false);
        }
        Ok(query("INSERT INTO discord_channels(guild_id, channel_id, label, replies, dashboard)
                VALUES ($1,$2,$3,$4,1) ON CONFLICT(guild_id, channel_id) DO UPDATE
                SET label=excluded.label, replies=excluded.replies, dashboard=1 WHERE discord_channels.dashboard=0")
            .bind(key.guild.to_string()).bind(key.channel.to_string()).bind(label).bind(i64::from(replies))
            .execute(&self.pool).await.db()?.rows_affected() == 1)
    }

    pub async fn set_channel_replies(
        &self,
        config: &Config,
        key: ChannelKey,
        replies: bool,
    ) -> Result<bool> {
        Ok(query("INSERT INTO discord_channels(guild_id,channel_id,label,replies,dashboard)
                SELECT $1,$2,'',$3,0 WHERE $4=1 OR EXISTS(
                    SELECT 1 FROM discord_channels WHERE guild_id=$1 AND channel_id=$2 AND dashboard=1
                ) ON CONFLICT(guild_id,channel_id) DO UPDATE SET replies=excluded.replies")
            .bind(key.guild.to_string()).bind(key.channel.to_string()).bind(i64::from(replies))
            .bind(i64::from(config.allows(key.guild,key.channel))).execute(&self.pool).await.db()?.rows_affected() == 1)
    }

    pub async fn remove_channel(&self, key: ChannelKey) -> Result<bool> {
        Ok(query(
            "DELETE FROM discord_channels WHERE guild_id=$1 AND channel_id=$2 AND dashboard=1
            AND NOT EXISTS(SELECT 1 FROM schedules WHERE guild_id=$1 AND channel_id=$2)",
        )
        .bind(key.guild.to_string())
        .bind(key.channel.to_string())
        .execute(&self.pool)
        .await
        .db()?
        .rows_affected()
            == 1)
    }
}
