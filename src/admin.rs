use std::{collections::BTreeMap, sync::Arc};

use askama::Template;
use axum::{
    Form, Json, Router,
    extract::{DefaultBodyLimit, Query, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use url::Url;

use crate::{
    access::{Group, Requester, ToolScope, parse_group},
    config::{Result, endpoint_url_allowed, identifier, production},
    db::{DashboardConnection, Overview, Prompts},
    discord::{finish, render_markdown},
    mcp::Catalog,
    oauth::{Callback, client_metadata, random_id},
    workflow::App,
};

mod delivery;
mod directory;
mod mcp_policy;
mod scripts;
mod session;

const STYLESHEET: &str = include_str!("../templates/admin.css");

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/", get(usage))
        .route(
            "/login",
            get(session::page)
                .post(session::login)
                .layer(DefaultBodyLimit::max(8_192)),
        )
        .route("/logout", axum::routing::post(session::logout))
        .route("/mcp", get(mcp_page).post(mcp_action))
        .route("/mcp/policy.json", get(mcp_policy::export))
        .route(
            "/mcp/policy",
            axum::routing::post(mcp_policy::import)
                .layer(DefaultBodyLimit::max(mcp_policy::FORM_BYTES)),
        )
        .route("/mcp/oauth/callback", get(oauth_callback))
        .route("/groups", get(groups_page).post(group_action))
        .route("/discord/servers", get(directory::servers))
        .route(
            "/discord/servers/{guild}/channels",
            get(directory::channels),
        )
        .route("/discord/servers/{guild}/members", get(directory::members))
        .route("/discord/users/{id}", get(directory::member_name))
        .route(
            "/channels",
            get(delivery::page).post(delivery::channel_action),
        )
        .route("/servers", axum::routing::post(delivery::server_action))
        .route("/schedules", axum::routing::post(delivery::schedule_action))
        .route("/reports", axum::routing::post(delivery::report_action))
        .route(
            "/reports/script",
            get(scripts::page)
                .post(scripts::save)
                .layer(DefaultBodyLimit::max(108_000)),
        )
        .route(
            "/reports/script/preview",
            axum::routing::post(scripts::preview).layer(DefaultBodyLimit::max(108_000)),
        )
        .route(
            "/reports/script/generate",
            axum::routing::post(scripts::generate).layer(DefaultBodyLimit::max(120_000)),
        )
        .route(
            "/schedules/preview",
            axum::routing::post(delivery::schedule_preview),
        )
        .route("/prompts", get(prompts_page).post(prompt_action))
        .route(
            "/style.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    STYLESHEET,
                )
            }),
        )
        .route(
            "/admin.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../templates/admin.js"),
                )
            }),
        )
        .route(
            "/heading.woff2",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "font/woff2")],
                    include_bytes!("../templates/fonts/barlow-semi-condensed-600.woff2").as_slice(),
                )
            }),
        )
        .fallback(|| async { StatusCode::NOT_FOUND })
        .layer(DefaultBodyLimit::max(49_152))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&app),
            authenticate,
        ))
        .route("/mcp/oauth/client.json", get(oauth_client_metadata))
        .with_state(app)
}

async fn authenticate(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let path = request.uri().path();
    let public = matches!(path, "/login" | "/style.css" | "/heading.woff2");
    let basic = !session::is_browser(request.headers())
        && authorized(request.headers(), app.secrets.get("ADMIN_PASSWORD"));
    let mut response = if public || basic || session::authenticated(&app, request.headers()).await {
        let may_change_access = (request.method() == Method::POST
            && !public
            && !matches!(
                path,
                "/logout"
                    | "/schedules/preview"
                    | "/reports/script/preview"
                    | "/reports/script/generate"
            ))
            || path == "/mcp/oauth/callback";
        if may_change_access {
            app.conversations.invalidate();
        }
        let response = next.run(request).await;
        if may_change_access {
            app.conversations.invalidate();
        }
        response
    } else if request.method() == Method::GET
        && session::wants_html(request.headers())
        && path != "/mcp/oauth/callback"
    {
        session::redirect_to_login(request.uri())
    } else {
        (
            StatusCode::UNAUTHORIZED,
            "Administrator authentication required.",
        )
            .into_response()
    };
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; style-src 'self' 'unsafe-inline'; font-src 'self'; script-src 'self'; connect-src 'self'; frame-ancestors 'none'; form-action 'self'; base-uri 'none'"),
    );
    response
}

fn authorized(headers: &HeaderMap, expected: &str) -> bool {
    let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Some((scheme, value)) = value.split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("Basic") {
        return false;
    }
    STANDARD.decode(value).ok().is_some_and(|decoded| {
        let expected = Sha256::digest(format!("admin:{expected}"));
        let provided = Sha256::digest(&decoded);
        bool::from(expected.ct_eq(&provided))
    })
}

fn csrf(app: &App, candidate: &str) -> bool {
    secret_eq(&app.csrf, candidate)
}

fn secret_eq(expected: &str, candidate: &str) -> bool {
    let expected = Sha256::digest(expected);
    let provided = Sha256::digest(candidate);
    bool::from(expected.ct_eq(&provided))
}

struct Chrome<'a> {
    page: &'static str,
    gateway: &'static str,
    gateway_class: &'static str,
    csrf: &'a str,
    notice: Option<&'a str>,
    problem: Option<&'a str>,
}

impl<'a> Chrome<'a> {
    fn new(app: &'a App, page: &'static str) -> Self {
        let (gateway, gateway_class) = app.gateway.status();
        Self {
            page,
            gateway,
            gateway_class,
            csrf: &app.csrf,
            notice: None,
            problem: None,
        }
    }
}

#[derive(Deserialize)]
struct Range {
    days: Option<u32>,
}

#[derive(Template)]
#[template(path = "usage.html")]
struct UsagePage<'a> {
    chrome: Chrome<'a>,
    days: u32,
    start: String,
    end: String,
    stats: Overview,
    channels: Vec<ChannelView>,
    bars: Vec<Bar>,
    axes: Vec<String>,
    total_input: String,
    total_output: String,
}

struct ChannelView {
    guild: String,
    channel: String,
    label: String,
}

struct Bar {
    day: String,
    label: String,
    show_label: bool,
    input: String,
    output: String,
    input_height: f64,
    output_height: f64,
}

async fn usage(State(app): State<Arc<App>>, Query(range): Query<Range>) -> Response {
    let days = if range.days == Some(30) { 30 } else { 7 };
    let stats = match app.db.overview(days).await {
        Ok(stats) => stats,
        Err(reason) => return error(StatusCode::INTERNAL_SERVER_ERROR, reason),
    };
    let peak = stats
        .daily
        .iter()
        .map(|day| day.input.max(day.output))
        .max()
        .unwrap_or(0);
    let quantum = ((peak / 4).max(1) as u64).ilog10();
    let unit = 10_i64.pow(quantum);
    let step = (peak.max(1) + 4 * unit - 1) / (4 * unit) * unit;
    let scale = 4 * step;
    let axes = (0..=4).rev().map(|tick| number(step * tick)).collect();
    let bars = stats
        .daily
        .iter()
        .enumerate()
        .map(|(index, day)| Bar {
            day: day.day.clone(),
            label: day.day[5..].replace('-', "/"),
            show_label: days == 7 || matches!(index, 0 | 7 | 14 | 21 | 29),
            input: number(day.input),
            output: number(day.output),
            input_height: 100.0 * day.input as f64 / scale as f64,
            output_height: 100.0 * day.output as f64 / scale as f64,
        })
        .collect();
    let start = stats
        .daily
        .first()
        .map_or_else(String::new, |day| day.day.clone());
    let end = stats
        .daily
        .last()
        .map_or_else(String::new, |day| day.day.clone());
    let total_input = number(stats.daily.iter().map(|day| day.input).sum());
    let total_output = number(stats.daily.iter().map(|day| day.output).sum());
    let channels = match app.db.managed_channels(&app.config).await {
        Ok(channels) => channels,
        Err(reason) => return error(StatusCode::INTERNAL_SERVER_ERROR, reason),
    };
    let channels = channels
        .into_iter()
        .filter(|channel| channel.replies)
        .map(|channel| ChannelView {
            guild: channel.key.guild.to_string(),
            channel: channel.key.channel.to_string(),
            label: app.secrets.redact(&channel.label),
        })
        .collect();
    render(UsagePage {
        chrome: Chrome::new(&app, "Usage"),
        days,
        stats,
        channels,
        bars,
        start,
        end,
        axes,
        total_input,
        total_output,
    })
}

impl UsagePage<'_> {
    fn tokens(&self, count: &i64) -> String {
        number(*count)
    }

    fn cost(&self, cost: &f64) -> String {
        format!("${cost:.6}")
    }
}

fn number(count: i64) -> String {
    let digits = count.to_string();
    let mut result = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index != 0 && (digits.len() - index).is_multiple_of(3) {
            result.push(',');
        }
        result.push(digit);
    }
    result
}

#[derive(Template)]
#[template(path = "oauth_continue.html")]
struct OAuthContinue<'a> {
    chrome: Chrome<'a>,
    provider: &'a str,
    url: &'a str,
}

#[derive(Template)]
#[template(path = "mcp.html")]
struct McpPage<'a> {
    chrome: Chrome<'a>,
    available: Vec<EndpointView>,
    connections: Vec<ConnectionView>,
    draft: AddDraft,
    groups: Vec<ScopeView>,
    dm_groups: Vec<ScopeView>,
    channels: Vec<ScopeView>,
}

struct EndpointView {
    name: String,
    url: String,
    credential: Option<String>,
}

struct ConnectionView {
    id: String,
    name: String,
    url: String,
    access: String,
    oauth: bool,
    authorized: bool,
    checked: bool,
    check_error: Option<&'static str>,
    tools: Vec<ToolView>,
    enabled: usize,
    policy_draft: Option<String>,
}

struct ToolView {
    name: String,
    available: bool,
    read_only: bool,
    grants: Vec<ScopeView>,
}

#[derive(Clone)]
struct ScopeView {
    scope: ToolScope,
    value: String,
    label: String,
}

impl ScopeView {
    fn new(scope: ToolScope, label: impl Into<String>) -> Self {
        Self {
            scope,
            value: scope.key(),
            label: label.into(),
        }
    }
}

#[derive(Default, Deserialize)]
struct AddDraft {
    #[serde(default)]
    url: String,
    #[serde(default)]
    auth: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    scopes: String,
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct McpForm {
    csrf: String,
    action: String,
    #[serde(default)]
    connection: String,
    endpoint: Option<String>,
    tool: Option<String>,
    group: Option<i64>,
    scope: Option<String>,
    #[serde(flatten)]
    draft: AddDraft,
}

#[derive(Deserialize)]
struct McpFeedback {
    oauth: Option<String>,
}

async fn mcp_page(State(app): State<Arc<App>>, Query(feedback): Query<McpFeedback>) -> Response {
    let (notice, problem) = match feedback.oauth.as_deref() {
        Some("authorized") => (
            Some("Authorization complete. Test the connection to discover tools."),
            None,
        ),
        Some("declined") => (
            None,
            Some("Authorization was declined or interrupted. Try again when ready."),
        ),
        Some("failed") => (
            None,
            Some("Could not complete authorization. Start a new sign-in from the connection."),
        ),
        _ => (None, None),
    };
    show_mcp(&app, None, notice, problem, AddDraft::default()).await
}

async fn oauth_callback(State(app): State<Arc<App>>, Query(callback): Query<Callback>) -> Response {
    let declined = callback.error.is_some();
    let location = match app.oauth.complete(callback).await {
        Ok(()) => "/mcp?oauth=authorized",
        Err(_) if declined => "/mcp?oauth=declined",
        Err(_) => "/mcp?oauth=failed",
    };
    Redirect::to(location).into_response()
}

async fn oauth_client_metadata(State(app): State<Arc<App>>) -> Response {
    match client_metadata(&app.config) {
        Some(metadata) => Json(metadata).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn mcp_action(State(app): State<Arc<App>>, Form(form): Form<McpForm>) -> Response {
    if !csrf(&app, &form.csrf) {
        return error(
            StatusCode::FORBIDDEN,
            "The form expired. Reload the page and try again.",
        );
    }
    let empty = AddDraft::default();
    match form.action.as_str() {
        "test" | "enable" | "disable" | "grant" | "revoke" | "authorize" => {
            let selection = match app.db.selection(&form.connection).await {
                Ok(Some(selection)) => selection,
                Ok(None) => return error(StatusCode::NOT_FOUND, "Connection no longer exists."),
                Err(reason) => return error(StatusCode::INTERNAL_SERVER_ERROR, reason),
            };
            if form.action == "authorize" {
                let Some(connection) = selection.dashboard.as_ref().filter(|entry| entry.oauth)
                else {
                    return error(
                        StatusCode::BAD_REQUEST,
                        "This connection does not use browser OAuth.",
                    );
                };
                let result = match app.resolve_connection(&selection) {
                    Ok((url, _)) => {
                        app.oauth
                            .start(&app.http, &app.config, &form.connection, connection, &url)
                            .await
                    }
                    Err(reason) => Err(reason),
                };
                return match result {
                    Ok(url) => render(OAuthContinue {
                        chrome: Chrome::new(&app, "MCP connections"),
                        provider: url.host_str().unwrap_or_default(),
                        url: url.as_str(),
                    }),
                    Err(reason) => show_mcp(&app, None, None, Some(reason), empty).await,
                };
            }
            let scope = match form.action.as_str() {
                "enable" | "disable" => Some(ToolScope::Everyone),
                _ => match form.scope.as_deref() {
                    Some(scope) => ToolScope::parse(scope),
                    None => form.group.filter(|id| *id > 0).map(ToolScope::Group),
                },
            };
            if matches!(form.action.as_str(), "disable" | "revoke") {
                let (Some(tool), Some(scope)) = (form.tool.as_deref(), scope) else {
                    return error(
                        StatusCode::BAD_REQUEST,
                        "Select a tool and an access target.",
                    );
                };
                let result = app
                    .db
                    .revoke_tool_scope(&form.connection, tool, scope, &selection)
                    .await;
                let catalog = app.test_catalog(&selection).await;
                return show_mcp(
                    &app,
                    Some((&form.connection, catalog)),
                    result.is_ok().then_some("Tool access removed."),
                    result.err(),
                    empty,
                )
                .await;
            }
            let catalog = app.test_catalog(&selection).await;
            let mut notice = None;
            let mut problem = None;
            if matches!(form.action.as_str(), "enable" | "grant")
                && let Ok(catalog) = &catalog
            {
                let tool = catalog.tools.iter().find(|entry| {
                    Some(entry.name.as_str()) == form.tool.as_deref()
                        && app.secrets.redact(&entry.name) == entry.name
                });
                let result = match (tool, scope) {
                    (Some(tool), Some(scope)) if tool.read_only || scope.permits_writes() => {
                        app.db
                            .grant_tool_scope(
                                &app.config,
                                &form.connection,
                                &tool.name,
                                scope,
                                &selection,
                            )
                            .await
                    }
                    (Some(_), Some(_)) => {
                        Err("Tools that may change data require a Discord group grant.")
                    }
                    _ => Err("Select an available tool and an access target."),
                };
                notice = result.is_ok().then_some("Tool access granted.");
                problem = result.err();
            }
            show_mcp(
                &app,
                Some((&form.connection, catalog)),
                notice,
                problem,
                empty,
            )
            .await
        }
        "add" => {
            let result = add_mcp(&app, &form).await;
            let draft = if result.is_err() { form.draft } else { empty };
            let draft = AddDraft {
                name: app.secrets.redact(&draft.name),
                url: if Url::parse(&draft.url)
                    .ok()
                    .is_some_and(|url| endpoint_url_allowed(&url, production()))
                {
                    app.secrets.redact(&draft.url)
                } else {
                    String::new()
                },
                auth: draft.auth,
                client_id: app.secrets.redact(&draft.client_id),
                scopes: app.secrets.redact(&draft.scopes),
            };
            show_mcp(
                &app,
                None,
                result.is_ok().then_some("Connection added."),
                result.err(),
                draft,
            )
            .await
        }
        "remove" => match app.oauth.remove_connection(&form.connection).await {
            Ok(()) => Redirect::to("/mcp").into_response(),
            Err(reason) => error(StatusCode::INTERNAL_SERVER_ERROR, reason),
        },
        _ => error(StatusCode::BAD_REQUEST, "Unknown MCP action."),
    }
}

async fn add_mcp(app: &App, form: &McpForm) -> Result<()> {
    let (name, endpoint, dashboard) = if let Some(endpoint) = &form.endpoint {
        if !app.config.mcp.contains_key(endpoint) {
            return Err("Select an endpoint from the deployment configuration.");
        }
        // Previous dashboard submissions used connection as the name.
        let name = if form.connection.is_empty() {
            endpoint
        } else {
            &form.connection
        };
        (name.as_str(), endpoint.clone(), None)
    } else {
        let endpoint = Url::parse(form.draft.url.trim()).map_err(|_| "Enter a valid MCP URL.")?;
        if !endpoint_url_allowed(&endpoint, production())
            || app.secrets.redact(endpoint.as_str()) != endpoint.as_str()
        {
            return Err(
                "Use an HTTPS MCP URL without credentials, query parameters, or a fragment.",
            );
        }
        let oauth = match form.draft.auth.as_str() {
            "oauth" => true,
            "none" => false,
            _ => return Err("Select an authentication method."),
        };
        let client_id = form.draft.client_id.trim();
        let scopes = form.draft.scopes.trim();
        if oauth
            && (client_id.len() > 512
                || scopes.len() > 512
                || [client_id, scopes].iter().any(|field| {
                    field.chars().any(char::is_control) || app.secrets.redact(field) != *field
                }))
        {
            return Err("Enter a public OAuth client ID and scopes without credential values.");
        }
        let dashboard = DashboardConnection {
            id: random_id()?,
            oauth,
            client_id: (oauth && !client_id.is_empty()).then(|| client_id.to_owned()),
            scopes: if oauth {
                scopes.to_owned()
            } else {
                String::new()
            },
        };
        (
            form.draft.name.trim(),
            endpoint.to_string(),
            Some(dashboard),
        )
    };
    if !identifier(name, 32) || app.secrets.redact(name) != name {
        return Err("Use a connection name of up to 32 letters, numbers, dashes, or underscores.");
    }
    if !app
        .db
        .add_connection(name, &endpoint, dashboard.as_ref())
        .await?
    {
        return Err("That name or endpoint is in use, or all eight connection slots are full.");
    }
    Ok(())
}

async fn show_mcp(
    app: &App,
    checked: Option<(&str, Result<Catalog>)>,
    notice: Option<&'static str>,
    problem: Option<&'static str>,
    draft: AddDraft,
) -> Response {
    show_mcp_with_policy(app, checked, notice, problem, draft, None).await
}

async fn show_mcp_with_policy(
    app: &App,
    checked: Option<(&str, Result<Catalog>)>,
    notice: Option<&'static str>,
    problem: Option<&'static str>,
    draft: AddDraft,
    policy_draft: Option<(&str, &str)>,
) -> Response {
    let groups = match app.db.discord_groups().await {
        Ok(groups) => groups
            .into_iter()
            .map(|group| {
                ScopeView::new(ToolScope::Group(group.id), app.secrets.redact(&group.name))
            })
            .collect::<Vec<_>>(),
        Err(reason) => return error(StatusCode::INTERNAL_SERVER_ERROR, reason),
    };
    let dm_groups: Vec<_> = groups
        .iter()
        .filter_map(|group| match group.scope {
            ToolScope::Group(id) => Some(ScopeView::new(
                ToolScope::GroupDirectMessages(id),
                format!("{} in DMs", group.label),
            )),
            _ => None,
        })
        .collect();
    let channels = match app.db.managed_channels(&app.config).await {
        Ok(channels) => channels
            .into_iter()
            .map(|channel| {
                let label = if channel.label.is_empty() {
                    format!("Channel {}", channel.key.channel)
                } else {
                    app.secrets.redact(&channel.label)
                };
                ScopeView::new(ToolScope::Channel(channel.key), label)
            })
            .collect::<Vec<_>>(),
        Err(reason) => return error(StatusCode::INTERNAL_SERVER_ERROR, reason),
    };
    let rows = match app.db.connections().await {
        Ok(rows) => rows,
        Err(reason) => return error(StatusCode::INTERNAL_SERVER_ERROR, reason),
    };
    let available = app
        .config
        .mcp
        .iter()
        .filter(|(name, endpoint)| {
            !rows
                .iter()
                .any(|(_, saved)| saved == *name || saved == endpoint.url.as_str())
        })
        .map(|(name, endpoint)| EndpointView {
            name: app.secrets.redact(name),
            url: app.secrets.redact(endpoint.url.as_str()),
            credential: endpoint
                .credential
                .as_deref()
                .map(|name| app.secrets.redact(name)),
        })
        .collect();
    let mut connections = Vec::new();
    for (name, _) in rows {
        let selection = match app.db.selection(&name).await {
            Ok(Some(selection)) => selection,
            Ok(None) => continue,
            Err(reason) => return error(StatusCode::INTERNAL_SERVER_ERROR, reason),
        };
        let remote = app.resolve_connection(&selection);
        let url = remote.as_ref().map_or_else(
            |_| String::new(),
            |(url, _)| app.secrets.redact(url.as_str()),
        );
        let oauth_connection = selection.dashboard.as_ref().filter(|entry| entry.oauth);
        let authorized = match oauth_connection {
            Some(entry) => app.oauth.authorized(&entry.id).await,
            None => true,
        };
        let access = match &selection.dashboard {
            Some(entry) if entry.oauth && authorized => "OAuth authorized".to_owned(),
            Some(entry) if entry.oauth => "Authorization required".to_owned(),
            Some(_) => "Public endpoint".to_owned(),
            None => remote
                .ok()
                .and_then(|(_, policy)| policy)
                .and_then(|policy| policy.credential.as_deref())
                .map_or_else(
                    || "No runtime credential".to_owned(),
                    |credential| app.secrets.redact(credential),
                ),
        };
        let mut tools = BTreeMap::<String, ToolView>::new();
        for tool in &selection.tools {
            let name = app.secrets.redact(tool);
            tools
                .entry(name.clone())
                .or_insert_with(|| ToolView::new(name))
                .grants
                .push(ScopeView::new(ToolScope::Everyone, "Everyone"));
        }
        let grants = match app.db.scoped_grants(&name).await {
            Ok(grants) => grants,
            Err(reason) => return error(StatusCode::INTERNAL_SERVER_ERROR, reason),
        };
        for grant in grants {
            let name = app.secrets.redact(&grant.tool);
            let scope = grant.scope;
            let view = groups
                .iter()
                .chain(&dm_groups)
                .chain(&channels)
                .find(|option| option.scope == scope)
                .cloned()
                .unwrap_or_else(|| {
                    let label = match scope {
                        ToolScope::DirectMessages => "Direct messages".into(),
                        ToolScope::Channel(key) => format!("Channel {}", key.channel),
                        ToolScope::Group(id) => format!("Group {id}"),
                        ToolScope::GroupDirectMessages(id) => format!("Group {id} in DMs"),
                        ToolScope::Everyone => "Everyone".into(),
                    };
                    ScopeView::new(scope, label)
                });
            tools
                .entry(name.clone())
                .or_insert_with(|| ToolView::new(name))
                .grants
                .push(view);
        }
        let enabled = tools.len();
        let mut check_error = None;
        let mut tested = false;
        if let Some((_, catalog)) = checked.as_ref().filter(|(checked, _)| *checked == name) {
            tested = true;
            match catalog {
                Ok(catalog) => {
                    for tool in &catalog.tools {
                        if app.secrets.redact(&tool.name) != tool.name {
                            continue;
                        }
                        let view = tools
                            .entry(tool.name.clone())
                            .or_insert_with(|| ToolView::new(tool.name.clone()));
                        view.available = true;
                        view.read_only = tool.read_only;
                    }
                }
                Err(reason) => check_error = Some(*reason),
            }
        }
        connections.push(ConnectionView {
            name: app.secrets.redact(&name),
            id: app.secrets.redact(&name),
            url,
            access,
            oauth: oauth_connection.is_some(),
            authorized,
            checked: tested,
            check_error,
            tools: tools.into_values().collect(),
            enabled,
            policy_draft: policy_draft
                .filter(|(connection, _)| *connection == name)
                .map(|(_, text)| app.secrets.redact(text)),
        });
    }
    let mut chrome = Chrome::new(app, "MCP connections");
    chrome.notice = notice;
    chrome.problem = problem;
    render(McpPage {
        chrome,
        available,
        connections,
        draft,
        groups,
        dm_groups,
        channels,
    })
}

impl ToolView {
    fn new(name: String) -> Self {
        Self {
            name,
            available: false,
            read_only: false,
            grants: Vec::new(),
        }
    }

    fn granted(&self, scope: &ToolScope) -> bool {
        self.grants.iter().any(|grant| grant.scope == *scope)
    }

    fn can_grant(
        &self,
        groups: &[ScopeView],
        dm_groups: &[ScopeView],
        channels: &[ScopeView],
    ) -> bool {
        self.available
            && (groups
                .iter()
                .chain(dm_groups)
                .any(|group| !self.granted(&group.scope))
                || self.read_only
                    && (!self.granted(&ToolScope::Everyone)
                        || !self.granted(&ToolScope::DirectMessages)
                        || channels.iter().any(|channel| !self.granted(&channel.scope))))
    }

    fn everyone(&self) -> bool {
        self.granted(&ToolScope::Everyone)
    }

    fn direct(&self) -> bool {
        self.granted(&ToolScope::DirectMessages)
    }

    fn blocked(&self, scope: &ToolScope) -> bool {
        self.available && !self.read_only && !scope.permits_writes()
    }
}

#[derive(Template)]
#[template(path = "groups.html")]
struct GroupsPage<'a> {
    chrome: Chrome<'a>,
    groups: Vec<Group>,
}

#[derive(Deserialize)]
struct GroupForm {
    csrf: String,
    action: String,
    id: Option<i64>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    members: String,
    allow_dm: Option<String>,
}

async fn groups_page(State(app): State<Arc<App>>) -> Response {
    show_groups(&app, None, None).await
}

async fn group_action(State(app): State<Arc<App>>, Form(form): Form<GroupForm>) -> Response {
    if !csrf(&app, &form.csrf) {
        return error(
            StatusCode::FORBIDDEN,
            "The form expired. Reload the page and try again.",
        );
    }
    let (result, notice) = match form.action.as_str() {
        "save" => {
            let result = async {
                let (name, members) = parse_group(&form.name, &form.members)?;
                if app.secrets.redact(&name) != name {
                    return Err("Choose a group name without credential values.");
                }
                app.db
                    .save_group(form.id, &name, form.allow_dm.is_some(), &members)
                    .await
                    .and_then(|saved| {
                        saved
                            .then_some(())
                            .ok_or("That name is in use, or the group was removed.")
                    })
            }
            .await;
            (
                result,
                if form.id.is_some() {
                    "Group saved."
                } else {
                    "Group created."
                },
            )
        }
        "remove" => {
            let Some(id) = form.id else {
                return error(StatusCode::BAD_REQUEST, "Select a Discord group.");
            };
            (app.db.remove_group(id).await.map(|_| ()), "Group removed.")
        }
        _ => return error(StatusCode::BAD_REQUEST, "Unknown group action."),
    };
    show_groups(&app, result.is_ok().then_some(notice), result.err()).await
}

async fn show_groups(app: &App, notice: Option<&str>, problem: Option<&str>) -> Response {
    let mut groups = match app.db.discord_groups().await {
        Ok(groups) => groups,
        Err(reason) => return error(StatusCode::INTERNAL_SERVER_ERROR, reason),
    };
    for group in &mut groups {
        group.name = app.secrets.redact(&group.name);
    }
    let mut chrome = Chrome::new(app, "Discord groups");
    chrome.notice = notice;
    chrome.problem = problem;
    render(GroupsPage { chrome, groups })
}

#[derive(Template)]
#[template(path = "prompts.html")]
struct PromptPage<'a> {
    chrome: Chrome<'a>,
    prompts: Prompts,
    channels: Vec<crate::channels::ManagedChannel>,
    editor: String,
    editor_version: i64,
    preview: Option<String>,
}

#[derive(Deserialize)]
struct PromptForm {
    csrf: String,
    action: String,
    version: i64,
    active: Option<i64>,
    target: Option<String>,
    body: Option<String>,
    input: Option<String>,
}

async fn prompts_page(State(app): State<Arc<App>>) -> Response {
    show_prompts(&app, None, None, None).await
}

async fn prompt_action(State(app): State<Arc<App>>, Form(form): Form<PromptForm>) -> Response {
    if !csrf(&app, &form.csrf) {
        return error(
            StatusCode::FORBIDDEN,
            "The form expired. Reload the page and try again.",
        );
    }
    let changed = match form.action.as_str() {
        "save" => {
            let body = form.body.as_deref().unwrap_or_default().trim();
            if body.is_empty() || body.len() > 12_000 {
                return show_prompts(
                    &app,
                    None,
                    Some("Use a nonempty prompt of at most 12,000 bytes."),
                    None,
                )
                .await;
            }
            if app.secrets.redact(body) != body {
                return show_prompts(
                    &app,
                    None,
                    Some("Remove the credential from the prompt before saving."),
                    None,
                )
                .await;
            }
            app.db
                .save_draft(form.version, body)
                .await
                .map(|changed| (changed, "Draft saved."))
        }
        "publish" => app
            .db
            .publish(form.version)
            .await
            .map(|changed| (changed, "Draft published.")),
        "rollback" => app
            .db
            .rollback(form.version, form.active.unwrap_or_default())
            .await
            .map(|changed| (changed, "Prompt restored.")),
        "test" => return test_prompt(&app, form).await,
        _ => return error(StatusCode::BAD_REQUEST, "Unknown prompt action."),
    };
    match changed {
        Ok((true, message)) => show_prompts(&app, Some(message), None, None).await,
        Ok((false, _)) => {
            show_prompts(
                &app,
                None,
                Some("The prompt version changed. Review the current version and try again."),
                None,
            )
            .await
        }
        Err(reason) => error(StatusCode::INTERNAL_SERVER_ERROR, reason),
    }
}

async fn test_prompt(app: &App, form: PromptForm) -> Response {
    let input = form.input.as_deref().unwrap_or_default().trim();
    if input.is_empty() || input.encode_utf16().count() > 2000 {
        return show_prompts(
            app,
            None,
            Some("Enter a test mention of up to 2,000 characters."),
            None,
        )
        .await;
    }
    let Ok(_permit) = app.slots.try_acquire() else {
        return show_prompts(app, None, Some("The bot is busy. Try again shortly."), None).await;
    };
    let requester = if let Some(target) = form.target.as_deref().filter(|s| !s.is_empty()) {
        let key = target
            .split_once(':')
            .and_then(|(g, c)| crate::channels::ChannelKey::from_ids(g, c));
        match key {
            Some(channel) if app.db.channel_exists(&app.config, channel).await == Ok(true) => {
                Requester::ChannelPreview { channel }
            }
            _ => {
                return show_prompts(
                    app,
                    None,
                    Some("Select a saved channel to test its server settings."),
                    None,
                )
                .await;
            }
        }
    } else {
        Requester::Preview
    };
    let attempt = match app.db.begin_preview(form.version).await {
        Ok(Some(attempt)) => attempt,
        Ok(None) => {
            return show_prompts(
                app,
                None,
                Some("The draft changed. Save it before testing."),
                None,
            )
            .await;
        }
        Err(reason) => return error(StatusCode::INTERNAL_SERVER_ERROR, reason),
    };
    let answer = app.answer(&attempt, input, requester).await;
    finish(app, attempt.id, answer.as_ref().err().copied()).await;
    match answer {
        Ok(text) => {
            show_prompts(
                app,
                Some("Prompt test completed."),
                None,
                Some(render_markdown(&text).into_owned()),
            )
            .await
        }
        Err(reason) => show_prompts(app, None, Some(reason), None).await,
    }
}

async fn show_prompts(
    app: &App,
    notice: Option<&'static str>,
    problem: Option<&'static str>,
    preview: Option<String>,
) -> Response {
    let mut prompts = match app.db.prompts().await {
        Ok(prompts) => prompts,
        Err(reason) => return error(StatusCode::INTERNAL_SERVER_ERROR, reason),
    };
    prompts.active.body = app.secrets.redact(&prompts.active.body);
    for version in &mut prompts.history {
        version.body = app.secrets.redact(&version.body);
    }
    let editing = prompts.draft.as_ref().unwrap_or(&prompts.active);
    let editor = app.secrets.redact(&editing.body);
    let editor_version = editing.id;
    let mut chrome = Chrome::new(app, "System prompt");
    chrome.notice = notice;
    chrome.problem = problem;
    let channels = match app.db.managed_channels(&app.config).await {
        Ok(rows) => rows,
        Err(reason) => return error(StatusCode::INTERNAL_SERVER_ERROR, reason),
    };
    render(PromptPage {
        channels,
        chrome,
        prompts,
        editor,
        editor_version,
        preview,
    })
}

fn render(template: impl Template) -> Response {
    match template.render() {
        Ok(html) => Html(html).into_response(),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not render the admin page.",
        ),
    }
}

fn error(status: StatusCode, message: &'static str) -> Response {
    (status, message).into_response()
}
