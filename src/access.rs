use std::collections::BTreeSet;

use sqlx::{query, query_as, query_scalar};

use crate::{
    config::{Result, identifier},
    db::{Db, Selection, StorageResult},
};

#[derive(Clone, Copy, Default)]
pub enum Requester {
    #[default]
    Preview,
    Scheduled,
    Discord {
        user_id: u64,
        direct: bool,
    },
}

impl Requester {
    pub fn user_id(self) -> Option<String> {
        match self {
            Self::Preview | Self::Scheduled => None,
            Self::Discord { user_id, .. } => Some(user_id.to_string()),
        }
    }

    pub fn direct(self) -> bool {
        matches!(self, Self::Discord { direct: true, .. })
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
    pub group_id: i64,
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

    pub async fn group_grants(&self, connection: &str) -> Result<Vec<ToolGrant>> {
        let rows: Vec<(String,i64)> = query_as(
            "SELECT tool, group_id FROM group_tool_grants WHERE connection=$1 ORDER BY tool, group_id",
        ).bind(connection).fetch_all(&self.pool).await.db()?;
        Ok(rows
            .into_iter()
            .map(|(tool, group_id)| ToolGrant { tool, group_id })
            .collect())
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
            "SELECT DISTINCT t.tool FROM group_tool_grants t JOIN discord_group_members m ON m.group_id=t.group_id
             WHERE t.connection=$1 AND m.user_id=$2",
        ).bind(connection).bind(id).fetch_all(&self.pool).await.db()?;
        Ok(rows.into_iter().collect())
    }

    pub async fn grant_tool(
        &self,
        name: &str,
        tool: &str,
        group: i64,
        selection: &Selection,
    ) -> Result<bool> {
        let mut tx = self.transaction().await?;
        if !Self::same_connection(&mut tx, name, selection).await? {
            return Ok(false);
        }
        query(
            "INSERT INTO group_tool_grants (connection, tool, group_id)
               SELECT $1,$2,id FROM discord_groups WHERE id=$3 ON CONFLICT DO NOTHING",
        )
        .bind(name)
        .bind(tool)
        .bind(group)
        .execute(&mut *tx)
        .await
        .db()?;
        let exists: i64 = query_scalar(
            "SELECT CASE WHEN EXISTS(SELECT 1 FROM group_tool_grants WHERE connection=$1 AND tool=$2 AND group_id=$3) THEN CAST(1 AS BIGINT) ELSE CAST(0 AS BIGINT) END",
        ).bind(name).bind(tool).bind(group).fetch_one(&mut *tx).await.db()?;
        tx.commit().await.db()?;
        Ok(exists != 0)
    }

    pub async fn revoke_tool(&self, name: &str, tool: &str, group: i64) -> Result<()> {
        query("DELETE FROM group_tool_grants WHERE connection=$1 AND tool=$2 AND group_id=$3")
            .bind(name)
            .bind(tool)
            .bind(group)
            .execute(&self.pool)
            .await
            .db()?;
        Ok(())
    }
}
