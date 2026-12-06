use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use axum::{
    Form,
    extract::{Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};

use super::{AddDraft, csrf, error, show_mcp_with_policy};
use crate::{
    access::{ToolGrant, ToolScope},
    channels::ChannelKey,
    config::Result,
    db::Selection,
    mcp::Catalog,
    workflow::App,
};

const MAX_POLICY_BYTES: usize = 1024 * 1024;
pub(super) const FORM_BYTES: usize = MAX_POLICY_BYTES * 3 + 4096;
const VERSION: u8 = 1;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    version: u8,
    connection: String,
    grants: Vec<Grant>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    groups: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    channels: Vec<ChannelReference>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tools: Vec<ToolReference>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    tool: String,
    scope: Scope,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Scope {
    Everyone,
    DirectMessages,
    Channel {
        guild_id: String,
        channel_id: String,
    },
    Group {
        name: String,
    },
    GroupDirectMessages {
        name: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChannelReference {
    guild_id: String,
    channel_id: String,
    label: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolReference {
    name: String,
    read_only: bool,
}

#[derive(Deserialize)]
pub(super) struct ExportQuery {
    connection: String,
}

#[derive(Deserialize)]
pub(super) struct ImportForm {
    csrf: String,
    connection: String,
    policy: String,
}

async fn selection(app: &App, name: &str) -> std::result::Result<Selection, Response> {
    match app.db.selection(name).await {
        Ok(Some(selection)) => Ok(selection),
        Ok(None) => Err(error(StatusCode::NOT_FOUND, "Connection no longer exists.")),
        Err(reason) => Err(error(StatusCode::INTERNAL_SERVER_ERROR, reason)),
    }
}

pub(super) async fn export(
    State(app): State<Arc<App>>,
    Query(query): Query<ExportQuery>,
) -> Response {
    let selection = match selection(&app, &query.connection).await {
        Ok(selection) => selection,
        Err(response) => return response,
    };
    match export_policy(&app, &query.connection, &selection).await {
        Ok(body) => (
            [
                (header::CONTENT_TYPE, "application/json"),
                (
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=\"mcp-tool-access.json\"",
                ),
            ],
            body,
        )
            .into_response(),
        Err(reason) => error(StatusCode::INTERNAL_SERVER_ERROR, reason),
    }
}

async fn export_policy(app: &App, name: &str, selection: &Selection) -> Result<String> {
    let groups: BTreeMap<_, _> = app
        .db
        .discord_groups()
        .await?
        .into_iter()
        .map(|group| (group.id, app.secrets.redact(&group.name)))
        .collect();
    let channels = app
        .db
        .managed_channels(&app.config)
        .await?
        .into_iter()
        .map(|channel| ChannelReference {
            guild_id: channel.key.guild.to_string(),
            channel_id: channel.key.channel.to_string(),
            label: app.secrets.redact(&channel.label),
        })
        .collect();
    let mut grants: Vec<_> = selection
        .tools
        .iter()
        .map(|tool| Grant {
            tool: app.secrets.redact(tool),
            scope: Scope::Everyone,
        })
        .collect();
    for grant in app.db.scoped_grants(name).await? {
        let scope = match grant.scope {
            ToolScope::Everyone => Scope::Everyone,
            ToolScope::DirectMessages => Scope::DirectMessages,
            ToolScope::Channel(key) => Scope::Channel {
                guild_id: key.guild.to_string(),
                channel_id: key.channel.to_string(),
            },
            ToolScope::Group(id) => {
                let Some(name) = groups.get(&id) else {
                    continue;
                };
                Scope::Group { name: name.clone() }
            }
            ToolScope::GroupDirectMessages(id) => {
                let Some(name) = groups.get(&id) else {
                    continue;
                };
                Scope::GroupDirectMessages { name: name.clone() }
            }
        };
        grants.push(Grant {
            tool: app.secrets.redact(&grant.tool),
            scope,
        });
    }
    grants.sort_by(|left, right| left.tool.cmp(&right.tool));
    let tools = match app.test_catalog(selection).await {
        Ok(catalog) => catalog
            .tools
            .into_iter()
            .filter(|tool| app.secrets.redact(&tool.name) == tool.name)
            .map(|tool| ToolReference {
                name: tool.name,
                read_only: tool.read_only,
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    let policy = Policy {
        version: VERSION,
        connection: app.secrets.redact(name),
        grants,
        groups: groups.into_values().collect(),
        channels,
        tools,
    };
    serde_json::to_string_pretty(&policy).map_err(|_| "Could not export the tool access policy.")
}

pub(super) async fn import(State(app): State<Arc<App>>, Form(form): Form<ImportForm>) -> Response {
    if !csrf(&app, &form.csrf) {
        return error(
            StatusCode::FORBIDDEN,
            "The form expired. Reload the page and try again.",
        );
    }
    let selection = match selection(&app, &form.connection).await {
        Ok(selection) => selection,
        Err(response) => return response,
    };
    let (result, catalog) = import_policy(&app, &form, &selection).await;
    show_mcp_with_policy(
        &app,
        catalog.map(|catalog| (form.connection.as_str(), Ok(catalog))),
        result.is_ok().then_some("Tool access policy replaced."),
        result.err(),
        AddDraft::default(),
        result
            .is_err()
            .then_some((form.connection.as_str(), form.policy.as_str())),
    )
    .await
}

async fn import_policy(
    app: &App,
    form: &ImportForm,
    selection: &Selection,
) -> (Result<()>, Option<Catalog>) {
    if form.policy.len() > MAX_POLICY_BYTES {
        return (Err("The tool access policy exceeds 1 MiB."), None);
    }
    let Ok(policy) = serde_json::from_str::<Policy>(&form.policy) else {
        return (Err("Enter a valid tool access policy JSON document."), None);
    };
    if policy.version != VERSION || policy.connection != form.connection {
        return (
            Err("The policy must use version 1 and name this connection."),
            None,
        );
    }
    if policy.grants.is_empty() {
        let result = app
            .db
            .replace_tool_policy(&app.config, &form.connection, selection, &[])
            .await;
        return (result, None);
    }
    let catalog = match app.test_catalog(selection).await {
        Ok(catalog) => catalog,
        Err(reason) => return (Err(reason), None),
    };
    let result = match validate_grants(app, &catalog, policy.grants).await {
        Ok(grants) => {
            app.db
                .replace_tool_policy(&app.config, &form.connection, selection, &grants)
                .await
        }
        Err(reason) => Err(reason),
    };
    (result, Some(catalog))
}

async fn validate_grants(
    app: &App,
    catalog: &Catalog,
    entries: Vec<Grant>,
) -> Result<Vec<ToolGrant>> {
    let tools: BTreeMap<_, _> = catalog
        .tools
        .iter()
        .map(|tool| (tool.name.as_str(), tool.read_only))
        .collect();
    let groups: BTreeMap<_, _> = app
        .db
        .discord_groups()
        .await?
        .into_iter()
        .map(|group| (group.name, group.id))
        .collect();
    let mut unique = BTreeSet::new();
    for grant in entries {
        let read_only = tools
            .get(grant.tool.as_str())
            .ok_or("The policy names a tool unavailable in the current catalog.")?;
        if app.secrets.redact(&grant.tool) != grant.tool {
            return Err("The policy contains credential material.");
        }
        let scope = match grant.scope {
            Scope::Everyone => ToolScope::Everyone,
            Scope::DirectMessages => ToolScope::DirectMessages,
            Scope::Channel {
                guild_id,
                channel_id,
            } => ToolScope::Channel(
                ChannelKey::from_ids(&guild_id, &channel_id)
                    .ok_or("The policy contains invalid Discord channel IDs.")?,
            ),
            Scope::Group { name } => ToolScope::Group(
                *groups
                    .get(&name)
                    .ok_or("The policy names a Discord group that does not exist.")?,
            ),
            Scope::GroupDirectMessages { name } => ToolScope::GroupDirectMessages(
                *groups
                    .get(&name)
                    .ok_or("The policy names a Discord group that does not exist.")?,
            ),
        };
        if !read_only && !scope.permits_writes() {
            return Err("Tools that may change data require a Discord group grant.");
        }
        unique.insert((grant.tool, scope));
    }
    Ok(unique
        .into_iter()
        .map(|(tool, scope)| ToolGrant { tool, scope })
        .collect())
}
