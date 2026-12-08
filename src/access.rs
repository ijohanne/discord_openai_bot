use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use sqlx::{Any, Transaction, query, query_as, query_scalar};

use crate::{
    channels::ChannelKey,
    config::{Config, Result, identifier},
    db::{Db, Selection, StorageResult},
};

#[derive(Clone, Copy, Default)]
pub enum Requester {
    #[default]
    Preview,
    ChannelPreview {
        channel: ChannelKey,
    },
    Scheduled {
        channel: ChannelKey,
        slot: DateTime<Utc>,
        started: DateTime<Utc>,
    },
    Discord {
        user_id: u64,
        channel: Option<ChannelKey>,
    },
    ServerDm {
        user_id: u64,
        guild: u64,
        report: bool,
    },
    Report {
        user_id: u64,
        channel: Option<ChannelKey>,
    },
}

impl Requester {
    pub fn user_id(self) -> Option<String> {
        match self {
            Self::Preview | Self::ChannelPreview { .. } | Self::Scheduled { .. } => None,
            Self::ServerDm { user_id, .. }
            | Self::Discord { user_id, .. }
            | Self::Report { user_id, .. } => Some(user_id.to_string()),
        }
    }

    pub fn direct(self) -> bool {
        matches!(
            self,
            Self::ServerDm { .. }
                | Self::Discord { channel: None, .. }
                | Self::Report { channel: None, .. }
        )
    }

    pub fn report(self) -> bool {
        matches!(
            self,
            Self::Report { .. } | Self::ServerDm { report: true, .. }
        )
    }

    pub fn guild(self) -> Option<u64> {
        match self {
            Self::ServerDm { guild, .. } => Some(guild),
            _ => self.channel().map(|key| key.guild),
        }
    }

    pub fn channel(self) -> Option<ChannelKey> {
        match self {
            Self::Scheduled { channel, .. } | Self::ChannelPreview { channel } => Some(channel),
            Self::Discord { channel, .. } | Self::Report { channel, .. } => channel,
            Self::Preview | Self::ServerDm { .. } => None,
        }
    }
}

pub struct Group {
    pub id: i64,
    pub name: String,
    pub allow_dm: bool,
    pub members: Vec<String>,
}

#[derive(Default)]
pub struct Membership {
    pub groups: Vec<String>,
    pub can_dm: bool,
}

pub struct ToolGrant {
    pub tool: String,
    pub scope: ToolScope,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ToolScope {
    Everyone,
    DirectMessages,
    Channel(ChannelKey),
    Group(i64),
    GroupDirectMessages(i64),
}

impl ToolScope {
    pub fn key(self) -> String {
        match self {
            Self::Everyone => "everyone".into(),
            Self::DirectMessages => "dm".into(),
            Self::Channel(channel) => format!("channel:{}:{}", channel.guild, channel.channel),
            Self::Group(group) => format!("group:{group}"),
            Self::GroupDirectMessages(group) => format!("group-dm:{group}"),
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "everyone" => Some(Self::Everyone),
            "dm" => Some(Self::DirectMessages),
            _ => match value.split_once(':')? {
                ("channel", ids) => {
                    let (guild, channel) = ids.split_once(':')?;
                    ChannelKey::from_ids(guild, channel).map(Self::Channel)
                }
                ("group", id) => id.parse().ok().filter(|id| *id > 0).map(Self::Group),
                ("group-dm", id) => id
                    .parse()
                    .ok()
                    .filter(|id| *id > 0)
                    .map(Self::GroupDirectMessages),
                _ => None,
            },
        }
    }

    pub fn permits_writes(self) -> bool {
        matches!(self, Self::Group(_) | Self::GroupDirectMessages(_))
    }
}

pub fn parse_group(name: &str, members: &str) -> Result<(String, Vec<String>)> {
    let name = name.trim();
    if !identifier(name, 32) {
        return Err("Use a group name of up to 32 letters, numbers, dashes, or underscores.");
    }
    let ids = members
        .split(|ch: char| ch == ',' || ch.is_whitespace())
        .filter(|value| !value.is_empty())
        .map(|value| {
            value
                .parse::<u64>()
                .ok()
                .filter(|id| *id != 0)
                .map(|id| id.to_string())
                .ok_or("Enter numeric Discord user IDs, separated by spaces or new lines.")
        })
        .collect::<Result<BTreeSet<_>>>()?;
    if ids.len() > 500 {
        return Err("A group can contain up to 500 Discord users.");
    }
    Ok((name.into(), ids.into_iter().collect()))
}

impl Db {
    pub async fn discord_groups(&self) -> Result<Vec<Group>> {
        let mut tx = self.transaction().await?;
        let rows: Vec<(i64, String, i64)> =
            query_as("SELECT id, name, allow_dm FROM discord_groups ORDER BY name")
                .fetch_all(&mut *tx)
                .await
                .db()?;
        let mut groups = Vec::new();
        for (id, name, direct) in rows {
            let members = query_scalar(
                "SELECT user_id FROM discord_group_members WHERE group_id=$1 ORDER BY user_id",
            )
            .bind(id)
            .fetch_all(&mut *tx)
            .await
            .db()?;
            groups.push(Group {
                id,
                name,
                allow_dm: direct != 0,
                members,
            });
        }
        tx.commit().await.db()?;
        Ok(groups)
    }

    pub async fn save_group(
        &self,
        id: Option<i64>,
        name: &str,
        direct: bool,
        members: &[String],
    ) -> Result<bool> {
        let mut tx = self.transaction().await?;
        let id: Option<i64> = if let Some(id) = id {
            query_scalar("UPDATE discord_groups SET name=$1, allow_dm=$2 WHERE id=$3
                          AND NOT EXISTS (SELECT 1 FROM discord_groups WHERE name=$1 AND id!=$3) RETURNING id")
                .bind(name).bind(i64::from(direct)).bind(id).fetch_optional(&mut *tx).await.db()?
        } else {
            query_scalar("INSERT INTO discord_groups(name, allow_dm) VALUES($1,$2) ON CONFLICT(name) DO NOTHING RETURNING id")
                .bind(name).bind(i64::from(direct)).fetch_optional(&mut *tx).await.db()?
        };
        let Some(id) = id else {
            return Ok(false);
        };
        query("DELETE FROM discord_group_members WHERE group_id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .db()?;
        for member in members {
            query("INSERT INTO discord_group_members(group_id,user_id) VALUES($1,$2)")
                .bind(id)
                .bind(member)
                .execute(&mut *tx)
                .await
                .db()?;
        }
        tx.commit().await.db()?;
        Ok(true)
    }

    pub async fn remove_group(&self, id: i64) -> Result<bool> {
        Ok(query("DELETE FROM discord_groups WHERE id=$1")
            .bind(id)
            .execute(&self.pool)
            .await
            .db()?
            .rows_affected()
            == 1)
    }

    pub async fn membership(&self, requester: Requester) -> Result<Membership> {
        let Some(id) = requester.user_id() else {
            return Ok(Membership::default());
        };
        let rows: Vec<(String, i64)> = query_as(
            "SELECT g.name, g.allow_dm FROM discord_groups g
             JOIN discord_group_members m ON m.group_id=g.id WHERE m.user_id=$1 ORDER BY g.name",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await
        .db()?;
        let mut membership = Membership::default();
        for (name, direct) in rows {
            membership.groups.push(name);
            membership.can_dm |= direct != 0;
        }
        Ok(membership)
    }

    pub async fn scoped_grants(&self, connection: &str) -> Result<Vec<ToolGrant>> {
        let groups: Vec<(String, i64, i64)> = query_as(
            "SELECT tool, group_id, CAST(0 AS BIGINT) AS direct FROM group_tool_grants WHERE connection=$1
             UNION ALL
             SELECT tool, group_id, CAST(1 AS BIGINT) AS direct FROM group_dm_tool_grants WHERE connection=$1
             ORDER BY tool, group_id, direct",
        ).bind(connection).fetch_all(&self.pool).await.db()?;
        let channels: Vec<(String, String, String)> = query_as(
            "SELECT tool, guild_id, channel_id FROM channel_tool_grants WHERE connection=$1 ORDER BY tool, guild_id, channel_id",
        ).bind(connection).fetch_all(&self.pool).await.db()?;
        let direct: Vec<String> =
            query_scalar("SELECT tool FROM dm_tool_grants WHERE connection=$1 ORDER BY tool")
                .bind(connection)
                .fetch_all(&self.pool)
                .await
                .db()?;
        Ok(groups
            .into_iter()
            .map(|(tool, group_id, direct)| ToolGrant {
                tool,
                scope: if direct == 0 {
                    ToolScope::Group(group_id)
                } else {
                    ToolScope::GroupDirectMessages(group_id)
                },
            })
            .chain(channels.into_iter().filter_map(|(tool, guild, channel)| {
                ChannelKey::from_ids(&guild, &channel).map(|key| ToolGrant {
                    tool,
                    scope: ToolScope::Channel(key),
                })
            }))
            .chain(direct.into_iter().map(|tool| ToolGrant {
                tool,
                scope: ToolScope::DirectMessages,
            }))
            .collect())
    }

    pub async fn context_tools(
        &self,
        connection: &str,
        requester: Requester,
    ) -> Result<Vec<String>> {
        if let Some(key) = requester.channel() {
            return query_scalar("SELECT tool FROM channel_tool_grants WHERE connection=$1 AND guild_id=$2 AND channel_id=$3")
                .bind(connection).bind(key.guild.to_string()).bind(key.channel.to_string()).fetch_all(&self.pool).await.db();
        }
        if requester.direct() {
            return query_scalar("SELECT tool FROM dm_tool_grants WHERE connection=$1")
                .bind(connection)
                .fetch_all(&self.pool)
                .await
                .db();
        }
        Ok(Vec::new())
    }

    pub async fn granted_tools(
        &self,
        connection: &str,
        requester: Requester,
    ) -> Result<BTreeSet<String>> {
        let Some(id) = requester.user_id() else {
            return Ok(BTreeSet::new());
        };
        let rows = query_scalar(
            "SELECT t.tool FROM group_tool_grants t JOIN discord_group_members m ON m.group_id=t.group_id
             WHERE t.connection=$1 AND m.user_id=$2
             UNION
             SELECT t.tool FROM group_dm_tool_grants t JOIN discord_group_members m ON m.group_id=t.group_id
             WHERE t.connection=$1 AND m.user_id=$2 AND $3=1",
        ).bind(connection).bind(id).bind(i64::from(requester.direct())).fetch_all(&self.pool).await.db()?;
        Ok(rows.into_iter().collect())
    }

    pub async fn grant_tool_scope(
        &self,
        config: &Config,
        name: &str,
        tool: &str,
        scope: ToolScope,
        selection: &Selection,
    ) -> Result<()> {
        let mut tx = self.transaction().await?;
        lock_tool_policy(&mut tx, name, selection).await?;
        insert_scope(&mut tx, config, name, tool, scope).await?;
        tx.commit().await.db()
    }

    pub async fn revoke_tool_scope(
        &self,
        name: &str,
        tool: &str,
        scope: ToolScope,
        selection: &Selection,
    ) -> Result<()> {
        let mut tx = self.transaction().await?;
        lock_tool_policy(&mut tx, name, selection).await?;
        match scope {
            ToolScope::Everyone => query("DELETE FROM allowed_tools WHERE connection=$1 AND tool=$2").bind(name).bind(tool),
            ToolScope::DirectMessages => query("DELETE FROM dm_tool_grants WHERE connection=$1 AND tool=$2").bind(name).bind(tool),
            ToolScope::Group(id) => query("DELETE FROM group_tool_grants WHERE connection=$1 AND tool=$2 AND group_id=$3").bind(name).bind(tool).bind(id),
            ToolScope::GroupDirectMessages(id) => query("DELETE FROM group_dm_tool_grants WHERE connection=$1 AND tool=$2 AND group_id=$3").bind(name).bind(tool).bind(id),
            ToolScope::Channel(key) => query("DELETE FROM channel_tool_grants WHERE connection=$1 AND tool=$2 AND guild_id=$3 AND channel_id=$4").bind(name).bind(tool).bind(key.guild.to_string()).bind(key.channel.to_string()),
        }.execute(&mut *tx).await.db()?;
        tx.commit().await.db()
    }

    pub async fn replace_tool_policy(
        &self,
        config: &Config,
        name: &str,
        selection: &Selection,
        grants: &[ToolGrant],
    ) -> Result<()> {
        let mut tx = self.transaction().await?;
        lock_tool_policy(&mut tx, name, selection).await?;
        for statement in [
            "DELETE FROM allowed_tools WHERE connection=$1",
            "DELETE FROM group_tool_grants WHERE connection=$1",
            "DELETE FROM group_dm_tool_grants WHERE connection=$1",
            "DELETE FROM channel_tool_grants WHERE connection=$1",
            "DELETE FROM dm_tool_grants WHERE connection=$1",
        ] {
            query(statement).bind(name).execute(&mut *tx).await.db()?;
        }
        for grant in grants {
            insert_scope(&mut tx, config, name, &grant.tool, grant.scope).await?;
        }
        tx.commit().await.db()
    }
}

async fn lock_tool_policy(
    tx: &mut Transaction<'_, Any>,
    name: &str,
    selection: &Selection,
) -> Result<()> {
    // Take the connection row lock on both backends before checking its identity.
    let updated = query("UPDATE connections SET endpoint=endpoint WHERE name=$1")
        .bind(name)
        .execute(&mut **tx)
        .await
        .db()?;
    if updated.rows_affected() != 1 || !Db::same_connection(tx, name, selection).await? {
        return Err("The connection changed. Test it again before editing tool access.");
    }
    Ok(())
}

async fn insert_scope(
    tx: &mut Transaction<'_, Any>,
    config: &Config,
    name: &str,
    tool: &str,
    scope: ToolScope,
) -> Result<()> {
    let rows = match scope {
        ToolScope::Everyone => {
            query("INSERT INTO allowed_tools(connection,tool) VALUES($1,$2) ON CONFLICT DO NOTHING")
                .bind(name)
                .bind(tool)
                .execute(&mut **tx)
                .await
                .db()?
        }
        ToolScope::DirectMessages => query(
            "INSERT INTO dm_tool_grants(connection,tool) VALUES($1,$2) ON CONFLICT DO NOTHING",
        )
        .bind(name)
        .bind(tool)
        .execute(&mut **tx)
        .await
        .db()?,
        ToolScope::Group(id) => {
            query("INSERT INTO group_tool_grants(connection,tool,group_id)
                SELECT $1,$2,id FROM discord_groups WHERE id=$3 ON CONFLICT(connection,tool,group_id) DO UPDATE SET tool=excluded.tool")
                .bind(name).bind(tool).bind(id).execute(&mut **tx).await.db()?
        }
        ToolScope::GroupDirectMessages(id) => {
            query("INSERT INTO group_dm_tool_grants(connection,tool,group_id)
                SELECT $1,$2,id FROM discord_groups WHERE id=$3 ON CONFLICT(connection,tool,group_id) DO UPDATE SET tool=excluded.tool")
                .bind(name).bind(tool).bind(id).execute(&mut **tx).await.db()?
        }
        ToolScope::Channel(key) => {
            let guild = key.guild.to_string();
            let channel = key.channel.to_string();
            let configured = config.allows(key.guild, key.channel);
            if configured {
                query("INSERT INTO discord_channels(guild_id,channel_id,label,replies,dashboard) VALUES($1,$2,'',1,0) ON CONFLICT DO NOTHING")
                    .bind(&guild).bind(&channel).execute(&mut **tx).await.db()?;
            }
            query("INSERT INTO channel_tool_grants(connection,tool,guild_id,channel_id)
                SELECT $1,$2,guild_id,channel_id FROM discord_channels WHERE guild_id=$3 AND channel_id=$4 AND (dashboard=1 OR $5=1)
                ON CONFLICT(connection,tool,guild_id,channel_id) DO UPDATE SET tool=excluded.tool")
                .bind(name).bind(tool).bind(&guild).bind(&channel).bind(i64::from(configured)).execute(&mut **tx).await.db()?
        }
    }.rows_affected();
    match (rows, scope) {
        (0, ToolScope::Group(_) | ToolScope::GroupDirectMessages(_)) => {
            Err("That Discord group no longer exists.")
        }
        (0, ToolScope::Channel(_)) => Err("That Discord channel is no longer saved."),
        _ => Ok(()),
    }
}
