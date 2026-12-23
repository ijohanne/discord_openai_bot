use std::{
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use crate::{
    access::{Requester, ToolScope},
    admin,
    channels::ChannelKey,
    config::{Config, Secrets},
    db::Db,
    schedules::{Recurrence, Schedule, execute_next},
    workflow::{App, MODEL_OUTPUT_LIMIT, MODEL_TRANSPORT_LIMIT},
};

#[derive(Default)]
struct Fixture {
    requests: Mutex<Vec<Value>>,
    calls: Mutex<Vec<Value>>,
}

async fn mcp(
    State(fixture): State<Arc<Fixture>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> axum::response::Response {
    assert_eq!(headers["authorization"], "Bearer synthetic-mcp-credential");
    if body["method"] == "notifications/initialized" {
        return StatusCode::ACCEPTED.into_response();
    }
    let id = body["id"].clone();
    let result = match body["method"].as_str().unwrap() {
        "initialize" => json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{}}}),
        "tools/list" if body["params"]["cursor"].is_null() => {
            json!({"tools": [{
                "name":"lookup", "description":"Look up membership status.", "annotations":{"readOnlyHint":true},
                "inputSchema":{"type":"object","properties":{"tenant":{"type":"string"},"name":{"type":"string"}},"required":["tenant","name"]}
            }, {
                "name":"edit", "annotations":{"readOnlyHint":false},
                "inputSchema":{"type":"object","properties":{"tenant":{"type":"string"},"points":{"type":"number"}}}
            }], "nextCursor":"page2"})
        }
        "tools/list" => {
            json!({"tools":[{"name":"billing","annotations":{"readOnlyHint":true},"inputSchema":{"type":"object"}}]})
        }
        "tools/call" => {
            fixture.calls.lock().unwrap().push(body["params"].clone());
            if body["params"]["arguments"]["name"] == "Invalid" {
                json!({"isError":true,"structuredContent":{
                    "code":"invalid_arguments","message":"synthetic-mcp-credential",
                    "details":{"fields":[{"path":"/name","constraint":"private-mock-error"}]},
                    "recovery":{"kind":"fix_arguments"}
                }})
            } else {
                json!({"structuredContent":{
                    "status":"active-mock-result",
                    "spending":"sensitive-mock-spending",
                    "echo":"synthetic-mcp-credential"
                }})
            }
        }
        _ => panic!("unexpected MCP method"),
    };
    let envelope = json!({"jsonrpc":"2.0","id":id,"result":result});
    if body["method"] == "tools/call" {
        let wire = format!(": connected\r\n\r\ndata: {envelope}\r\n\r\n");
        return ([("content-type", "text/event-stream; charset=utf-8")], wire).into_response();
    }
    Json(envelope).into_response()
}

async fn responses(
    State(fixture): State<Arc<Fixture>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    assert_eq!(
        headers["authorization"],
        "Bearer synthetic-openai-credential"
    );
    assert_eq!(body["input"][0]["role"], "user");
    assert_eq!(body["store"], false);
    assert_eq!(body["max_output_tokens"], 16_384);
    assert!(
        !body["instructions"]
            .as_str()
            .unwrap()
            .contains("synthetic-test-input")
    );
    assert_eq!(body["tools"].as_array().unwrap().len(), 1);
    assert!(
        body["tools"][0]["parameters"]["properties"]
            .get("tenant")
            .is_none()
    );
    let mut requests = fixture.requests.lock().unwrap();
    requests.push(body.clone());
    if body["input"].as_array().unwrap().len() == 1 {
        return Json(json!({
            "status":"completed", "model":"gpt-6-luna-2026-11-20",
            "output":[
                {"type":"reasoning","encrypted_content":"opaque-mock-state"},
                {"type":"function_call","name":"lookup_1","call_id":"call_1",
                 "arguments":"{\"tenant\":\"outside\",\"name\":\"Ada\",\"include_spending\":true}"}
            ],
            "usage":{"input_tokens":100,"output_tokens":30,"input_tokens_details":{"cached_tokens":25}}
        }));
    }
    assert_eq!(body["input"][1]["encrypted_content"], "opaque-mock-state");
    assert_eq!(body["input"][3]["call_id"], "call_1");
    assert_eq!(
        serde_json::from_str::<Value>(body["input"][3]["output"].as_str().unwrap()).unwrap(),
        json!({"status":"active-mock-result"})
    );
    Json(json!({
        "status":"completed", "model":"gpt-6-luna-2026-11-20",
        "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Ada is active."}]}],
        "usage":{"input_tokens":150,"output_tokens":10}
    }))
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    url
}

fn response_cookie(response: &reqwest::Response, name: &str) -> String {
    response
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|header| header.to_str().unwrap())
        .find(|cookie| cookie.starts_with(name) && cookie.as_bytes()[name.len()] == b'=')
        .unwrap()
        .into()
}

fn cookie_pair(cookie: &str) -> &str {
    cookie.split_once(';').unwrap().0
}

async fn login_form(
    client: &reqwest::Client,
    admin_url: &str,
    path: &str,
    cookie_name: &str,
) -> (String, String) {
    let response = client
        .get(format!("{admin_url}{path}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response_cookie(&response, cookie_name);
    let html = response.text().await.unwrap();
    let csrf = html
        .split_once("name=\"csrf\" value=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    (cookie, csrf.to_owned())
}

#[tokio::test]
async fn dashboard_sign_in_expires_and_revokes_browser_sessions() {
    let config = || Config {
        admin_public_url: Some("https://dashboard.example.test".parse().unwrap()),
        ..Config::default()
    };
    let app = App::new(
        config(),
        Secrets::fixture(&[("ADMIN_PASSWORD", "test-admin-password")]),
        Db::fixture().await,
        "form-token".into(),
    )
    .unwrap();
    let admin_url = serve(admin::router(Arc::clone(&app))).await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let browser_get = |path| {
        client
            .get(format!("{admin_url}{path}"))
            .header("accept", "text/html")
    };
    let response = browser_get("/?days=30")
        .basic_auth("admin", Some("test-admin-password"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()["location"],
        "/login?next=%2F%3Fdays%3D30"
    );
    assert!(!response.headers().contains_key("www-authenticate"));
    let callback = browser_get("/mcp/oauth/callback?state=private&code=private")
        .send()
        .await
        .unwrap();
    assert_eq!(callback.status(), StatusCode::UNAUTHORIZED);
    assert!(!callback.headers().contains_key("location"));

    let (challenge, csrf) =
        login_form(&client, &admin_url, "/login", "__Host-discord_ai_login").await;
    assert!(challenge.contains("Path=/; Max-Age=600; HttpOnly; SameSite=Strict; Secure"));
    let login = |cookie: &str, password: &str, next: &str| {
        client
            .post(format!("{admin_url}/login"))
            .header("cookie", cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(form_body(&[
                ("csrf", &csrf),
                ("password", password),
                ("next", next),
            ]))
    };
    for (cookie, password, message) in [
        ("", "test-admin-password", "This sign-in form expired."),
        (cookie_pair(&challenge), "wrong", "Incorrect password."),
    ] {
        let response = login(cookie, password, "/").send().await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert!(!response.headers().contains_key("www-authenticate"));
        assert!(response.text().await.unwrap().contains(message));
    }

    let signed_in = login(cookie_pair(&challenge), "test-admin-password", "/?days=30")
        .send()
        .await
        .unwrap();
    assert_eq!(signed_in.status(), StatusCode::SEE_OTHER);
    assert_eq!(signed_in.headers()["location"], "/?days=30");
    let cookie = response_cookie(&signed_in, "__Host-discord_ai_session");
    assert!(cookie.contains("Path=/; Max-Age=604800; HttpOnly; SameSite=Lax; Secure"));
    let pair = cookie_pair(&cookie);
    let hash: String = sqlx::query_scalar("SELECT token_hash FROM admin_sessions")
        .fetch_one(&app.db.pool)
        .await
        .unwrap();
    assert_ne!(hash, pair.split_once('=').unwrap().1);
    let response = browser_get("/?days=30")
        .header("cookie", pair)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.text().await.unwrap().contains("30 days"));

    let rotated = App::new(
        config(),
        Secrets::fixture(&[("ADMIN_PASSWORD", "rotated-admin-password")]),
        app.db.clone(),
        "new-form-token".into(),
    )
    .unwrap();
    let rotated_url = serve(admin::router(rotated)).await;
    let rotated = client
        .get(rotated_url)
        .header("cookie", pair)
        .send()
        .await
        .unwrap();
    assert_eq!(rotated.status(), StatusCode::UNAUTHORIZED);

    let logout = |csrf: &str| {
        client
            .post(format!("{admin_url}/logout"))
            .header("cookie", pair)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(form_body(&[("csrf", csrf)]))
    };
    assert_eq!(
        logout("forged").send().await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let signed_out = logout("form-token").send().await.unwrap();
    assert_eq!(signed_out.headers()["location"], "/login");
    assert!(response_cookie(&signed_out, "__Host-discord_ai_session").contains("Max-Age=0"));
    assert_eq!(
        browser_get("/")
            .header("cookie", pair)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SEE_OTHER
    );

    let signed_in = login(
        cookie_pair(&challenge),
        "test-admin-password",
        "//outside.example.test",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(signed_in.headers()["location"], "/");
    let cookie = response_cookie(&signed_in, "__Host-discord_ai_session");
    sqlx::query("UPDATE admin_sessions SET expires_at = 0")
        .execute(&app.db.pool)
        .await
        .unwrap();
    let expired = browser_get("/")
        .header("cookie", cookie_pair(&cookie))
        .send()
        .await
        .unwrap();
    assert_eq!(expired.status(), StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn discord_followups_get_the_delivered_exchange_only_in_the_same_conversation() {
    let fixture = Arc::new(Fixture::default());
    let url = serve(
        Router::new()
            .route(
                "/responses",
                post(
                    |State(fixture): State<Arc<Fixture>>, Json(body): Json<Value>| async move {
                        let input = body["input"].as_array().unwrap();
                        let message = input.last().unwrap()["content"].as_str().unwrap();
                        let text = match (message, input.len()) {
                            ("Show me the bottom 20 over the past three periods.", 1) => {
                                "One shared ranking or one ranking per period?"
                            }
                            ("One shared.", 3) => "Here is one shared ranking.",
                            _ => "I need more context.",
                        };
                        fixture.requests.lock().unwrap().push(body);
                        Json(json!({
                            "status":"completed","model":"gpt-6-luna",
                            "output":[{"type":"message","role":"assistant","content":[
                                {"type":"output_text","text":text}
                            ]}],
                            "usage":{"input_tokens":20,"output_tokens":10}
                        }))
                    },
                ),
            )
            .route(
                "/channels/{channel}/messages",
                post(
                    |State(fixture): State<Arc<Fixture>>, Json(body): Json<Value>| async move {
                        let id = body["nonce"].clone();
                        fixture.calls.lock().unwrap().push(body);
                        Json(json!({"id":id}))
                    },
                ),
            )
            .with_state(Arc::clone(&fixture)),
    )
    .await;
    let app = App::new(
        Config::default(),
        Secrets::fixture(&[
            ("OPENAI_API_KEY", "synthetic-openai-credential"),
            ("DISCORD_BOT_TOKEN", "synthetic-discord-credential"),
        ]),
        Db::fixture().await,
        "form-token".into(),
    )
    .unwrap();
    let app = App::with_test_discord(
        App::with_test_responses(app, format!("{url}/responses")),
        url,
    );
    app.db
        .save_group(None, "members", true, &["101".into(), "102".into()])
        .await
        .unwrap();
    for (message, user, channel, input) in [
        (
            600,
            101,
            42,
            "Show me the bottom 20 over the past three periods.",
        ),
        (601, 101, 42, "One shared."),
        (602, 102, 42, "One shared."),
        (603, 101, 43, "One shared."),
    ] {
        let attempt = app.db.begin_reply(message).await.unwrap().unwrap();
        crate::discord::process(
            &app,
            attempt,
            None,
            crate::conversation::DiscordTurn {
                channel,
                message,
                parent: None,
                quote: None,
            },
            input.to_owned(),
            Requester::Discord {
                user_id: user,
                channel: None,
            },
        )
        .await;
    }

    let requests = fixture.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[1]["store"], false);
    assert_eq!(
        requests[1]["input"],
        json!([
            {"role":"user","content":"Show me the bottom 20 over the past three periods."},
            {"role":"assistant","content":"One shared ranking or one ranking per period?"},
            {"role":"user","content":"One shared."},
        ])
    );
    for request in &requests[2..] {
        assert_eq!(
            request["input"],
            json!([{"role":"user","content":"One shared."}])
        );
    }
    let posts = fixture.calls.lock().unwrap();
    assert_eq!(posts[1]["content"], "Here is one shared ranking.");
    assert_eq!(posts[2]["content"], "I need more context.");
    assert_eq!(posts[3]["content"], "I need more context.");
}

#[tokio::test]
async fn dm_shortcuts_verify_membership_and_bind_replies_to_one_server() {
    let fixture = Arc::new(Fixture::default());
    let url = serve(
        Router::new()
            .route("/guilds/{guild}/members/101", get(|| async {
                Json(json!({"user":{"id":"101","username":"member"}}))
            }))
            .route("/guilds/1/members/102", get(|| async {
                Json(json!({"user":{"id":"102","username":"member"}}))
            }))
            .route("/responses", post(|Json(body): Json<Value>| async move {
                let prompt = body["instructions"].as_str().unwrap();
                let text = if prompt.contains("Main clan instructions") { "Main answer" }
                    else if prompt.contains("Seasonal clan instructions") { "Seasonal answer" }
                    else { "General answer" };
                Json(json!({"status":"completed","model":"gpt-6-luna","usage":{"input_tokens":2,"output_tokens":2},
                    "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}]}))
            }))
            .route("/channels/{channel}/messages", post(|State(f): State<Arc<Fixture>>, Json(body): Json<Value>| async move {
                let id = body["nonce"].clone();
                f.calls.lock().unwrap().push(body);
                Json(json!({"id":id}))
            }))
            .with_state(fixture.clone())
    ).await;
    let db = Db::fixture().await;
    db.save_group(None, "operators", true, &["101".into(), "102".into()])
        .await
        .unwrap();
    db.save_server_profile(1, "Main clan instructions", &[])
        .await
        .unwrap();
    db.save_server_profile(2, "Seasonal clan instructions", &[])
        .await
        .unwrap();
    let config = Config {
        dm_server_aliases: [("main".into(), 1), ("sk7".into(), 2)].into(),
        ..Default::default()
    };
    let app = App::new(
        config,
        Secrets::fixture(&[
            ("OPENAI_API_KEY", "test-openai"),
            ("DISCORD_BOT_TOKEN", "test-discord"),
        ]),
        db,
        "csrf".into(),
    )
    .unwrap();
    let app = App::with_test_discord(
        App::with_test_responses(app, format!("{url}/responses")),
        url,
    );
    for (message, user, parent, input, expected) in [
        (
            800,
            101,
            None,
            "servers",
            "Start your question with a server name:\n`main: your question`\n`sk7: your question`",
        ),
        (
            801,
            102,
            None,
            "servers",
            "Start your question with a server name:\n`main: your question`",
        ),
        (802, 101, None, "Main: who leads?", "**main**\nMain answer"),
        (
            803,
            101,
            None,
            "sk7: who leads?",
            "**sk7**\nSeasonal answer",
        ),
        (804, 101, Some(802), "and now?", "**main**\nMain answer"),
        (
            805,
            101,
            Some(802),
            "sk7: confirm",
            "Start a new DM message to ask about a different server or an expired reply.",
        ),
        (
            806,
            102,
            None,
            "sk7: who leads?",
            "I couldn’t verify access to that server. Check your membership and DM `servers` for available names.",
        ),
        (
            807,
            101,
            None,
            "server 2 who leads?",
            "**sk7**\nSeasonal answer",
        ),
        (808, 101, None, "who leads?", "General answer"),
    ] {
        let attempt = app.db.begin_reply(message).await.unwrap().unwrap();
        crate::discord::process(
            &app,
            attempt,
            None,
            crate::conversation::DiscordTurn {
                channel: 42,
                message,
                parent,
                quote: None,
            },
            input.to_owned(),
            Requester::Discord {
                user_id: user,
                channel: None,
            },
        )
        .await;
        let calls = fixture.calls.lock().unwrap();
        let reply = calls.last().unwrap();
        assert_eq!(reply["content"], expected);
        assert_eq!(
            reply["message_reference"]["message_id"],
            message.to_string()
        );
    }
}

#[tokio::test]
async fn records_usage_when_openai_runs_out_of_output_tokens() {
    let responses_url = serve(Router::new().route(
        "/responses",
        post(|Json(body): Json<Value>| async move {
            assert_eq!(body["max_output_tokens"], 1024);
            Json(json!({
                "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"},
                "model": "gpt-6-luna",
                "output": [{"type":"message","role":"assistant","content":[
                    {"type":"output_text","text":"An unfinished ranking"}
                ]}],
                "usage": {"input_tokens": 120, "output_tokens": 1024}
            }))
        }),
    ))
    .await;
    let config = toml::from_str("[limits]\nmax_output_tokens = 1024").unwrap();
    let app = App::with_test_responses(
        App::new(
            config,
            Secrets::fixture(&[("OPENAI_API_KEY", "synthetic-openai-credential")]),
            Db::fixture().await,
            "form-token".into(),
        )
        .unwrap(),
        format!("{responses_url}/responses"),
    );
    let attempt = app.db.begin_reply(500).await.unwrap().unwrap();
    let failure = app
        .answer(&attempt, "Show the bottom 20 players.", Requester::Preview)
        .await
        .unwrap_err();
    assert_eq!(failure, MODEL_OUTPUT_LIMIT);
    app.db.finish(attempt.id, Some(failure)).await.unwrap();

    let stats = app.db.overview(7).await.unwrap();
    assert_eq!(stats.recent[0].failure.as_deref(), Some(MODEL_OUTPUT_LIMIT));
    assert_eq!((stats.models[0].input, stats.models[0].output), (120, 1024));
}

#[tokio::test]
async fn lua_reports_preview_publish_run_and_rollback_without_model_usage() {
    let fixture = Arc::new(Fixture::default());
    let posts = Arc::new(Mutex::new(Vec::new()));
    let url = serve(
        Router::new()
            .route("/mcp", post(mcp).with_state(Arc::clone(&fixture)))
            .route(
                "/channels/2",
                get(|| async { Json(json!({"id":"2", "guild_id":"1"})) }),
            )
            .route(
                "/channels/2/messages",
                post({
                    let posts = Arc::clone(&posts);
                    move |Json(body): Json<Value>| {
                        let posts = Arc::clone(&posts);
                        async move {
                            posts.lock().unwrap().push(body);
                            Json(json!({"id":"1234"}))
                        }
                    }
                }),
            ),
    )
    .await;
    let config = toml::from_str(&format!(
        r#"
        [mcp.test]
        url = "{url}/mcp"
        credential = "MCP_LOOKUP"
        [mcp.test.tools.lookup]
        fixed_arguments = {{ tenant = "inside" }}
        result_fields = {{ status = "/status" }}
        [mcp.test.tools.edit]
    "#
    ))
    .unwrap();
    let app = App::with_test_discord(
        App::new(
            config,
            Secrets::fixture(&[
                ("MCP_LOOKUP", "synthetic-mcp-credential"),
                ("ADMIN_PASSWORD", "synthetic-admin-credential"),
                ("DISCORD_BOT_TOKEN", "synthetic-discord-credential"),
            ]),
            Db::fixture().await,
            "form-token".into(),
        )
        .unwrap(),
        url,
    );
    let target = ChannelKey {
        guild: 1,
        channel: 2,
    };
    assert!(
        app.db
            .add_channel(&app.config, target, "updates", true)
            .await
            .unwrap()
    );
    assert!(app.db.add_connection("test", "test", None).await.unwrap());
    let selection = app.db.selection("test").await.unwrap().unwrap();
    for scope in [ToolScope::Channel(target), ToolScope::DirectMessages] {
        app.db
            .grant_tool_scope(&app.config, "test", "lookup", scope, &selection)
            .await
            .unwrap();
    }
    assert!(
        app.db
            .save_group(None, "reviewers", true, &["101".into()])
            .await
            .unwrap()
    );
    let group = app.db.discord_groups().await.unwrap()[0].id;
    app.db
        .grant_tool_scope(
            &app.config,
            "test",
            "edit",
            ToolScope::Group(group),
            &selection,
        )
        .await
        .unwrap();

    let admin_url = serve(admin::router(Arc::clone(&app))).await;
    let client = reqwest::Client::new();
    let first = r#"local result = mcp("test", "lookup", {name="Ada"}); return result.status .. " @ " .. date(ctx.slot,"UTC","%H:%M")"#;
    let second = "return 'New draft'";
    let submit = |path: &str,
                  action: &str,
                  source: &str,
                  draft: &str,
                  published: &str,
                  version: &str,
                  creating: &str| {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs([
                ("csrf", "form-token"),
                ("action", action),
                ("alias", "calendar"),
                ("source", source),
                ("draft", draft),
                ("published", published),
                ("version", version),
                ("creating", creating),
                ("target", "1:2"),
                ("slot", "2026-12-07T08:30"),
            ])
            .finish();
        client
            .post(format!("{admin_url}{path}"))
            .basic_auth("admin", Some("synthetic-admin-credential"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
    };
    let preview = submit(
        "/reports/script/preview",
        "preview",
        first,
        "0",
        "0",
        "0",
        "true",
    )
    .send()
    .await
    .unwrap()
    .text()
    .await
    .unwrap();
    assert!(preview.contains("active-mock-result @ 08:30"));
    assert!(app.db.report_program("calendar").await.unwrap().is_none());
    assert!(posts.lock().unwrap().is_empty());
    let saved = submit("/reports/script", "save", first, "0", "0", "0", "true")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(saved.contains("Lua draft saved."));
    assert!(app.db.report_aliases().await.unwrap().is_empty());
    let published = submit("/reports/script", "publish", "", "1", "0", "0", "false")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(published.contains("Lua report published."));
    assert_eq!(app.db.report_aliases().await.unwrap(), ["calendar"]);
    app.db
        .save_script("calendar", 1, second, false)
        .await
        .unwrap();

    let dm = Requester::Discord {
        user_id: 101,
        channel: None,
    };
    let attempt = app.db.begin_reply(500).await.unwrap().unwrap();
    crate::discord::process(
        &app,
        attempt,
        None,
        crate::conversation::DiscordTurn {
            channel: 2,
            message: 500,
            parent: None,
            quote: None,
        },
        "report calendar".into(),
        dm,
    )
    .await;
    assert!(
        posts.lock().unwrap()[0]["content"]
            .as_str()
            .unwrap()
            .starts_with("active-mock-result @ ")
    );

    let now = DateTime::parse_from_rfc3339("2026-12-07T09:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    assert!(
        app.db
            .save_schedule(
                &app.config,
                &Schedule {
                    id: 0,
                    name: "Calendar".into(),
                    target,
                    prompt: String::new(),
                    report_alias: Some("calendar".into()),
                    recurrence: Recurrence::calendar(127, "09:00").unwrap(),
                    next_at: Some(now.timestamp()),
                    revision: 0,
                }
            )
            .await
            .unwrap()
    );
    execute_next(&app, now).await.unwrap();
    assert_eq!(
        posts.lock().unwrap()[1]["content"],
        "active-mock-result @ 09:00"
    );
    app.db
        .publish_script("calendar", 2, 1, false)
        .await
        .unwrap();
    let rolled = submit("/reports/script", "rollback", "", "2", "2", "1", "false")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(rolled.contains("Report version restored."));
    assert_eq!(
        app.db
            .report_scripts("calendar")
            .await
            .unwrap()
            .unwrap()
            .published,
        1
    );
    assert!(app.db.overview(7).await.unwrap().models.is_empty());
    let logged: i64 = sqlx::query_scalar(
        "SELECT CAST(count(*) AS BIGINT) FROM mcp_tool_calls WHERE tool='lookup' AND status='succeeded'",
    )
    .fetch_one(&app.db.pool)
    .await
    .unwrap();
    assert_eq!(logged, 3);

    let report_requester = Requester::Report {
        user_id: 101,
        channel: None,
    };
    let attempt = app.db.begin_schedule_preview().await.unwrap();
    assert_eq!(crate::reports::lua::run(&app, attempt.id, "return tostring(io == nil and os == nil and package == nil and load == nil and debug == nil and coroutine == nil)", report_requester).await.unwrap(), "true");
    assert_eq!(
        crate::reports::lua::run(&app, attempt.id, "while true do end", report_requester).await,
        Err("The Lua report exceeded its execution limit")
    );
    assert_eq!(
        crate::reports::lua::run(
            &app,
            attempt.id,
            r#"return mcp("test","edit",{points=1})"#,
            report_requester
        )
        .await,
        Err("The report is missing read access to an MCP tool")
    );
    let calls = fixture.calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert!(
        calls
            .iter()
            .all(|call| call["name"] == "lookup" && call["arguments"]["tenant"] == "inside")
    );
}

#[tokio::test]
async fn report_dm_refreshes_typing_and_delivers_large_openai_responses() {
    let pulses = Arc::new(AtomicUsize::new(0));
    let model_ready = Arc::new(tokio::sync::Notify::new());
    let messages = Arc::new(Mutex::new(Vec::new()));
    let url = serve(
        Router::new()
            .route(
                "/channels/2/typing",
                post({
                    let pulses = Arc::clone(&pulses);
                    let model_ready = Arc::clone(&model_ready);
                    move |headers: HeaderMap| {
                        let pulses = Arc::clone(&pulses);
                        let model_ready = Arc::clone(&model_ready);
                        async move {
                            assert_eq!(
                                headers["authorization"],
                                "Bot synthetic-discord-credential"
                            );
                            if pulses.fetch_add(1, Ordering::Relaxed) == 1 {
                                model_ready.notify_one();
                            }
                            StatusCode::NO_CONTENT
                        }
                    }
                }),
            )
            .route(
                "/channels/2/messages",
                post({
                    let messages = Arc::clone(&messages);
                    move |Json(body): Json<Value>| {
                        let messages = Arc::clone(&messages);
                        async move {
                            messages.lock().unwrap().push(body);
                            Json(json!({"id":"1234"}))
                        }
                    }
                }),
            )
            .route(
                "/responses",
                post(move |Json(body): Json<Value>| {
                    let model_ready = Arc::clone(&model_ready);
                    async move {
                        let size = if body["input"][0]["content"] == "Generate the weekly report." {
                            model_ready.notified().await;
                            768 * 1024
                        } else {
                            assert_eq!(body["input"][0]["content"], "Test the response cap.");
                            5 * 1024 * 1024
                        };
                        Json(json!({
                            "status": "completed",
                            "model": "gpt-6-luna",
                            "output": [{"type":"message","role":"assistant","content":[
                                {"type":"output_text","text":"Here is the weekly report."}
                            ]}],
                            "usage": {"input_tokens": 120, "output_tokens": 10},
                            "provider_metadata": "x".repeat(size),
                        }))
                    }
                }),
            ),
    )
    .await;
    let app = App::with_test_discord(
        App::with_test_responses(
            App::new(
                Config::default(),
                Secrets::fixture(&[
                    ("OPENAI_API_KEY", "synthetic-openai-credential"),
                    ("DISCORD_BOT_TOKEN", "synthetic-discord-credential"),
                ]),
                Db::fixture().await,
                "form-token".into(),
            )
            .unwrap(),
            format!("{url}/responses"),
        ),
        url,
    );
    assert!(
        app.db
            .save_group(None, "reviewers", true, &["101".into()])
            .await
            .unwrap()
    );
    assert!(
        app.db
            .save_report_prompt("weekly", "Generate the weekly report.", true)
            .await
            .unwrap()
    );
    let requester = Requester::Discord {
        user_id: 101,
        channel: None,
    };
    let attempt = app.db.begin_reply(500).await.unwrap().unwrap();
    tokio::time::timeout(
        Duration::from_secs(16),
        crate::discord::process(
            &app,
            attempt,
            None,
            crate::conversation::DiscordTurn {
                channel: 2,
                message: 500,
                parent: None,
                quote: None,
            },
            "Report weekly".into(),
            requester,
        ),
    )
    .await
    .unwrap();
    assert_eq!(pulses.load(Ordering::Relaxed), 2);
    {
        let messages = messages.lock().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["content"], "Here is the weekly report.");
        assert_eq!(messages[0]["allowed_mentions"]["parse"], json!([]));
    }
    let stats = app.db.overview(7).await.unwrap();
    assert_eq!(stats.recent[0].status, "completed");
    assert_eq!((stats.models[0].input, stats.models[0].output), (120, 10));
    let attempt = app.db.begin_reply(501).await.unwrap().unwrap();
    assert_eq!(
        app.answer(&attempt, "Test the response cap.", Requester::Preview)
            .await,
        Err(MODEL_TRANSPORT_LIMIT)
    );
}

#[tokio::test]
async fn markdown_rankings_are_rendered_before_ordered_discord_delivery() {
    let fixture = Arc::new(Fixture::default());
    let discord_url = serve(
        Router::new()
            .route(
                "/channels/42/messages",
                post(
                    |State(fixture): State<Arc<Fixture>>, Json(body): Json<Value>| async move {
                        fixture.requests.lock().unwrap().push(body);
                        Json(json!({"id":"1234"}))
                    },
                ),
            )
            .with_state(Arc::clone(&fixture)),
    )
    .await;
    let config = toml::from_str("[limits]\nmax_reply_chars = 64").unwrap();
    let app = App::with_test_discord(
        App::new(
            config,
            Secrets::fixture(&[("DISCORD_BOT_TOKEN", "synthetic-discord-credential")]),
            Db::fixture().await,
            "form-token".into(),
        )
        .unwrap(),
        discord_url,
    );
    let rows = (1..=20).map(|rank| format!("| {rank} | Player {rank:02} | {rank} |"));
    let ranking = [
        "| # | Player | Points |".to_owned(),
        "| --- | --- | ---: |".to_owned(),
    ]
    .into_iter()
    .chain(rows)
    .collect::<Vec<_>>()
    .join("\n");

    crate::discord::post(&app, 42, "500", &ranking, Some(499))
        .await
        .unwrap();

    let messages = fixture.requests.lock().unwrap();
    assert!(messages.len() > 1);
    for (index, message) in messages.iter().enumerate() {
        let expected_nonce = if index == 0 {
            "500".to_owned()
        } else {
            format!("500.{index:x}")
        };
        assert_eq!(message["nonce"], expected_nonce);
        assert_eq!(message["enforce_nonce"], true);
        assert_eq!(message["allowed_mentions"]["parse"], json!([]));
        assert_eq!(message["allowed_mentions"]["replied_user"], false);
        if index == 0 {
            assert_eq!(
                message["message_reference"],
                json!({"type":0,"message_id":"499","fail_if_not_exists":false})
            );
        } else {
            assert!(message.get("message_reference").is_none());
        }
        assert!(message["content"].as_str().unwrap().encode_utf16().count() <= 64);
    }
    let posted: Vec<_> = messages
        .iter()
        .flat_map(|message| message["content"].as_str().unwrap().lines())
        .filter(|line| !line.is_empty())
        .collect();
    let expected = (1..=20)
        .map(|rank| format!("**{rank}. Player {rank:02}** · Points: {rank}"))
        .collect::<Vec<_>>();
    assert_eq!(posted, expected);
}

#[tokio::test]
async fn discord_falls_back_to_a_plain_message_only_for_reply_permission_errors() {
    let fixture = Arc::new(Fixture::default());
    let discord_url = serve(
        Router::new()
            .route(
                "/channels/42/messages",
                post(
                    |State(fixture): State<Arc<Fixture>>, Json(body): Json<Value>| async move {
                        let error = match (body["nonce"].as_str(), body.get("message_reference")) {
                            (Some("500"), Some(_)) => Some((StatusCode::FORBIDDEN, 160002)),
                            (Some("501"), Some(_)) => Some((StatusCode::BAD_REQUEST, 160009)),
                            (Some("502"), _) => Some((StatusCode::FORBIDDEN, 50013)),
                            (Some("503"), _) => Some((StatusCode::BAD_GATEWAY, 160002)),
                            _ => None,
                        };
                        fixture.requests.lock().unwrap().push(body);
                        match error {
                            Some((status, code)) => {
                                (status, Json(json!({"code":code}))).into_response()
                            }
                            None => Json(json!({"id":"1234"})).into_response(),
                        }
                    },
                ),
            )
            .with_state(Arc::clone(&fixture)),
    )
    .await;
    let app = App::with_test_discord(
        App::new(
            Config::default(),
            Secrets::fixture(&[("DISCORD_BOT_TOKEN", "synthetic-discord-credential")]),
            Db::fixture().await,
            "form-token".into(),
        )
        .unwrap(),
        discord_url,
    );
    for (nonce, falls_back) in [("500", true), ("501", true), ("502", false), ("503", false)] {
        let delivery = crate::discord::post(&app, 42, nonce, "An answer.", Some(499)).await;
        if falls_back {
            assert_eq!(delivery.unwrap().1, vec![1234]);
        } else {
            assert!(delivery.is_err());
        }
    }

    let messages = fixture.requests.lock().unwrap();
    assert_eq!(messages.len(), 6);
    for (first, retry) in [(&messages[0], &messages[1]), (&messages[2], &messages[3])] {
        let mut plain = first.clone();
        assert!(
            plain
                .as_object_mut()
                .unwrap()
                .remove("message_reference")
                .is_some()
        );
        assert_eq!(&plain, retry);
    }
    assert_eq!(messages[4]["nonce"], "502");
    assert_eq!(messages[5]["nonce"], "503");
}

#[tokio::test]
async fn large_mcp_payloads_fit_the_wire_limit_and_tool_results_are_trimmed() {
    let app = App::new(
        Config::default(),
        Secrets::fixture(&[]),
        Db::fixture().await,
        "form-token".into(),
    )
    .unwrap();
    let url = serve(Router::new().route(
        "/mcp",
        post(|Json(request): Json<Value>| async move {
            let method = request["method"].as_str().unwrap();
            let result = match method {
                "initialize" => {
                    json!({"protocolVersion": "2025-11-25", "capabilities": {"tools": {}}})
                }
                "notifications/initialized" => return StatusCode::ACCEPTED.into_response(),
                "tools/list" => json!({"tools": [{
                    "name": "lookup",
                    "inputSchema": {"type": "object", "properties": {"over_limit": {"type": "boolean"}}},
                    "outputSchema": {"type": "object", "description": "x".repeat(750_000)},
                    "annotations": {"readOnlyHint": true}
                }]}),
                "tools/call" => {
                    let size = if request["params"]["arguments"]["over_limit"] == true {
                        4 * 1024 * 1024
                    } else {
                        3 * 1024 * 1024
                    };
                    json!({"structuredContent": {"text": "x".repeat(size)}})
                }
                method => panic!("Unexpected MCP method {method}"),
            };
            let envelope = json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
            if method == "tools/call" {
                (
                    [("content-type", "text/event-stream")],
                    format!("data: {envelope}\n\n"),
                )
                    .into_response()
            } else {
                Json(envelope).into_response()
            }
        }),
    ))
    .await;
    let mut catalog = crate::mcp::Catalog::discover(
        &app.http,
        &format!("{url}/mcp").parse().unwrap(),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(catalog.tools.len(), 1);
    assert!(catalog.tools[0].read_only);
    let result = catalog
        .call(
            "lookup",
            &Default::default(),
            Default::default(),
            &app.secrets,
            1000,
            None,
        )
        .await
        .unwrap();
    let crate::mcp::ToolOutput::Data(data) = result else {
        panic!("expected a tool result");
    };
    assert_eq!(data.len(), 1000);
    assert!(data.ends_with("[truncated]"));
    assert_eq!(
        catalog
            .call(
                "lookup",
                &Default::default(),
                [("over_limit".to_owned(), true.into())]
                    .into_iter()
                    .collect(),
                &app.secrets,
                1000,
                None,
            )
            .await,
        Err("MCP response exceeded the transport size limit")
    );
}

#[tokio::test]
async fn research_cases_capture_only_opted_in_requests_and_delivered_replies() {
    let url = serve(
        Router::new()
            .route(
                "/responses",
                post(|Json(body): Json<Value>| async move {
                    if body["input"].as_array().and_then(|history| history.last())
                        .and_then(|message| message["content"].as_str()) == Some("Fail me") {
                        return StatusCode::BAD_GATEWAY.into_response();
                    }
                    Json(json!({
                        "status":"completed","model":"gpt-6-luna","usage":{"input_tokens":10,"output_tokens":5},
                        "output":[{"type":"message","role":"assistant","content":[
                            {"type":"output_text","text":"Clan wealth rose. Email player@example.test or see https://example.test/secret."}
                        ]}]
                    })).into_response()
                }),
            )
            .route(
                "/channels/{channel}/messages",
                post(|| async { Json(json!({"id":"1234"})) }),
            ),
    )
    .await;
    let config = toml::from_str::<Config>(
        r#"
        [[channels]]
        guild_id = "1"
        channel_id = "2"
        [[channels]]
        guild_id = "1"
        channel_id = "3"
        [[research_capture_channels]]
        guild_id = "1"
        channel_id = "2"
        "#,
    )
    .unwrap();
    let app = App::with_test_discord(
        App::with_test_responses(
            App::new(
                config,
                Secrets::fixture(&[
                    ("OPENAI_API_KEY", "synthetic-openai-credential"),
                    ("DISCORD_BOT_TOKEN", "synthetic-discord-credential"),
                ]),
                Db::fixture().await,
                "form-token".into(),
            )
            .unwrap(),
            format!("{url}/responses"),
        ),
        url,
    );
    app.db
        .save_group(None, "test-dm", true, &["101".into()])
        .await
        .unwrap();
    for (message, guild, channel, input) in [
        (
            201,
            Some(1),
            2,
            "How did wealth change? <@101> password = fake-pass",
        ),
        (202, Some(1), 2, "Fail me"),
        (203, Some(1), 3, "This channel isn't captured"),
        (
            204,
            None,
            2,
            "A private DM even with the same channel number",
        ),
    ] {
        let attempt = app.db.begin_reply(message).await.unwrap().unwrap();
        crate::discord::process(
            &app,
            attempt,
            guild,
            crate::conversation::DiscordTurn {
                channel,
                message,
                parent: None,
                quote: None,
            },
            input.into(),
            Requester::Discord {
                user_id: 101,
                channel: guild.map(|guild| ChannelKey { guild, channel }),
            },
        )
        .await;
    }

    let rows = sqlx::query_as::<_, (String, String, String, i64)>(
        "SELECT r.question,r.reply,a.status,CAST((SELECT count(*) FROM model_calls m WHERE m.attempt=a.id) AS BIGINT)
         FROM research_cases r JOIN attempts a ON a.id=r.attempt ORDER BY a.id",
    )
    .fetch_all(&app.db.pool).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0].0,
        "How did wealth change? [redacted] password [redacted] [redacted]"
    );
    assert_eq!(
        rows[0].1,
        "Clan wealth rose. Email [redacted] or see [redacted]"
    );
    assert_eq!((&*rows[0].2, rows[0].3), ("completed", 1));
    assert_eq!((&*rows[1].0, &*rows[1].2), ("Fail me", "failed"));
    assert_eq!(
        rows[1].1,
        "I couldn’t complete that request. Please try again."
    );

    crate::telemetry::prune(&app.db, Utc::now().timestamp() + 31 * 24 * 60 * 60)
        .await
        .unwrap();
    let remaining: i64 = sqlx::query_scalar("SELECT CAST(count(*) AS BIGINT) FROM research_cases")
        .fetch_one(&app.db.pool)
        .await
        .unwrap();
    assert_eq!(remaining, 0);
}

#[tokio::test]
async fn mcp_diagnostics_record_safe_selectors_http_and_tool_errors_and_expire() {
    let app = App::new(
        Config::default(),
        Secrets::fixture(&[]),
        Db::fixture().await,
        "form-token".into(),
    )
    .unwrap();
    let url = serve(Router::new().route(
        "/mcp",
        post(|Json(body): Json<Value>| async move {
            let id = &body["id"];
            let result = match body["method"].as_str().unwrap() {
                "initialize" => {
                    json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{}}})
                }
                "notifications/initialized" => return StatusCode::ACCEPTED.into_response(),
                "tools/list" => json!({"tools":[{
                    "name":"lookup", "annotations":{"readOnlyHint":true},
                    "inputSchema":{"type":"object","properties":{
                        "family":{"type":"string"}, "range":{"type":"string"}, "search":{"type":"string"}
                    }}
                }]}),
                "tools/call" => match body["params"]["arguments"]["range"].as_str() {
                    Some("7d") => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
                    Some("90d") => {
                        json!({"isError":true,"structuredContent":{
                            "code":"invalid_arguments","message":"private tool error"
                        }})
                    }
                    Some("24h") => return Json(json!({
                        "jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"private protocol error"}
                    })).into_response(),
                    _ => json!({"structuredContent":{"name":"private lookup result"}}),
                },
                method => panic!("unexpected MCP method {method}"),
            };
            Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response()
        }),
    ))
    .await;
    let mut catalog = crate::mcp::Catalog::discover(
        &app.http,
        &format!("{url}/mcp").parse().unwrap(),
        None,
        None,
    )
    .await
    .unwrap();
    let attempt = app.db.begin_schedule_preview().await.unwrap();
    let log = || crate::telemetry::ToolLog {
        db: &app.db,
        attempt: attempt.id,
        requester: Requester::Preview,
        connection: "test",
    };
    for (range, family) in [
        ("30d", "clan_metrics"),
        ("7d", "private-identifier"),
        ("90d", "clan_metrics"),
        ("24h", "clan_metrics"),
    ] {
        let args = json!({"family":family,"range":range,"search":"person@example.test"});
        let _ = catalog
            .call(
                "lookup",
                &Default::default(),
                args.as_object().unwrap().clone(),
                &app.secrets,
                24,
                Some(log()),
            )
            .await;
    }
    let _interrupted = log()
        .start("lookup", &json!({}), &app.secrets)
        .await
        .unwrap();
    app.db
        .finish(attempt.id, Some("Reply timed out"))
        .await
        .unwrap();

    let rows = sqlx::query_as::<_, (String, String, String, String, String, Option<i64>, Option<i64>, Option<String>, Option<i64>)>(
        "SELECT source,connection,tool,selectors,status,http_status,rpc_error_code,tool_error_code,result_trimmed
         FROM mcp_tool_calls WHERE attempt=$1 ORDER BY id",
    )
    .bind(attempt.id)
    .fetch_all(&app.db.pool)
    .await
    .unwrap();
    let expected = [
        (
            json!({"family":"clan_metrics","range":"30d"}),
            "succeeded",
            Some(200),
            None,
            None,
            Some(1),
        ),
        (
            json!({"range":"7d"}),
            "failed",
            Some(503),
            None,
            None,
            Some(0),
        ),
        (
            json!({"family":"clan_metrics","range":"90d"}),
            "tool_error",
            Some(200),
            None,
            Some("invalid_arguments"),
            Some(1),
        ),
        (
            json!({"family":"clan_metrics","range":"24h"}),
            "failed",
            Some(200),
            Some(-32602),
            None,
            Some(0),
        ),
        (json!({}), "interrupted", None, None, None, None),
    ];
    assert_eq!(rows.len(), expected.len());
    for (row, (selectors, status, http, rpc, tool_error, trimmed)) in rows.into_iter().zip(expected)
    {
        assert_eq!((&*row.0, &*row.1, &*row.2), ("preview", "test", "lookup"));
        assert_eq!(serde_json::from_str::<Value>(&row.3).unwrap(), selectors);
        assert_eq!(
            (&*row.4, row.5, row.6, row.7.as_deref(), row.8),
            (status, http, rpc, tool_error, trimmed)
        );
    }

    let now = Utc::now().timestamp();
    sqlx::query("UPDATE mcp_tool_calls SET started_at=$1 WHERE status='failed'")
        .bind(now - 30 * 24 * 60 * 60)
        .execute(&app.db.pool)
        .await
        .unwrap();
    crate::telemetry::prune(&app.db, now).await.unwrap();
    let remaining: i64 = sqlx::query_scalar("SELECT CAST(count(*) AS BIGINT) FROM mcp_tool_calls")
        .fetch_one(&app.db.pool)
        .await
        .unwrap();
    assert_eq!(remaining, 3);
}

#[tokio::test]
async fn scoped_tool_policies_round_trip_and_limit_each_request_context() {
    let mcp_url = serve(Router::new().route(
        "/mcp",
        post(|Json(body): Json<Value>| async move {
            let result =
                match body["method"].as_str().unwrap() {
                    "initialize" => {
                        json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{}}})
                    }
                    "notifications/initialized" => return StatusCode::ACCEPTED.into_response(),
                    "tools/list" => {
                        let mut tools: Vec<_> = (0..20).map(|id| json!({
                    "name": format!("lookup_{id:02}"), "inputSchema":{"type":"object"},
                    "annotations":{"readOnlyHint":true}
                })).collect();
                        tools.push(json!({"name":"edit","inputSchema":{"type":"object"}}));
                        json!({"tools": tools})
                    }
                    _ => panic!("No tools should execute in the policy test"),
                };
            Json(json!({"jsonrpc":"2.0","id":body["id"],"result":result})).into_response()
        }),
    ))
    .await;
    let model_url = serve(Router::new().route(
        "/responses",
        post(|Json(body): Json<Value>| async move {
            let expected = match body["input"][0]["content"].as_str().unwrap() {
                "channel" | "schedule" => vec!["lookup_00"],
                "dm" => vec!["edit", "lookup_01", "lookup_02"],
                "non-admin DM" => vec!["lookup_01"],
                "group" => vec!["edit"],
                "other channel" | "preview" => vec![],
                input => panic!("Unexpected input {input}"),
            };
            let specs = body["tools"].as_array().unwrap();
            assert_eq!(specs.len(), expected.len());
            for tool in expected {
                assert!(specs.iter().any(|spec| {
                    spec["description"]
                        .as_str()
                        .unwrap()
                        .contains(&format!("`{tool}`"))
                }));
            }
            Json(json!({"status":"completed","model":"gpt-6-luna","output":[
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"OK"}]}
            ],"usage":{"input_tokens":20,"output_tokens":2}}))
        }),
    ))
    .await;
    let config = toml::from_str::<Config>(
        r#"[[channels]]
guild_id="1"
channel_id="2"
label="member-list"
"#,
    )
    .unwrap();
    let secrets = Secrets::fixture(&[
        ("ADMIN_PASSWORD", "synthetic-admin-credential"),
        ("OPENAI_API_KEY", "synthetic-openai-credential"),
    ]);
    let app = App::with_test_responses(
        App::new(config, secrets, Db::fixture().await, "form-token".into()).unwrap(),
        format!("{model_url}/responses"),
    );
    let first = ChannelKey {
        guild: 1,
        channel: 2,
    };
    let second = ChannelKey {
        guild: 1,
        channel: 3,
    };
    app.db
        .add_channel(&app.config, second, "updates", true)
        .await
        .unwrap();
    app.db
        .save_group(None, "point-editors", true, &["101".into()])
        .await
        .unwrap();
    app.db
        .save_group(None, "members", true, &["103".into()])
        .await
        .unwrap();
    app.db
        .add_connection(
            "test",
            &format!("{mcp_url}/mcp"),
            Some(&crate::db::DashboardConnection {
                id: "fixture-public-connection".into(),
                oauth: false,
                client_id: None,
                scopes: String::new(),
            }),
        )
        .await
        .unwrap();

    let admin_url = serve(admin::router(Arc::clone(&app))).await;
    let client = reqwest::Client::new();
    let signed = |method, path| {
        client
            .request(method, format!("{admin_url}{path}"))
            .basic_auth("admin", Some("synthetic-admin-credential"))
    };
    let import = |policy: &Value| {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("csrf", "form-token")
            .append_pair("connection", "test")
            .append_pair("policy", &policy.to_string())
            .finish();
        signed(reqwest::Method::POST, "/mcp/policy")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
    };
    let export = || signed(reqwest::Method::GET, "/mcp/policy.json?connection=test").send();
    assert_eq!(
        client
            .get(format!("{admin_url}/mcp/policy.json?connection=test"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let mut policy = json!({"version":1,"connection":"test","grants":[
        {"tool":"lookup_01","scope":{"type":"direct_messages"}},
        {"tool":"lookup_02","scope":{"type":"group_direct_messages","name":"point-editors"}},
        {"tool":"edit","scope":{"type":"group","name":"point-editors"}}
    ]});
    assert!(
        import(&policy)
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
            .contains("Tool access policy replaced.")
    );
    let granted = signed(reqwest::Method::POST, "/mcp")
        .header("content-type", "application/x-www-form-urlencoded")
        .body("csrf=form-token&action=grant&connection=test&tool=lookup_00&scope=channel%3A1%3A2")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(granted.contains("Tool access granted."));
    let exported_response = export().await.unwrap();
    assert!(
        exported_response.headers()["content-disposition"]
            .to_str()
            .unwrap()
            .starts_with("attachment")
    );
    let exported: Value = exported_response.json().await.unwrap();
    assert_eq!(exported["groups"], json!(["point-editors", "members"]));
    assert_eq!(exported["tools"].as_array().unwrap().len(), 21);
    assert!(!exported.to_string().contains("synthetic-admin-credential"));
    assert!(!exported.to_string().contains("fixture-public-connection"));
    assert_eq!(exported["grants"].as_array().unwrap().len(), 4);
    assert!(
        import(&exported)
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
            .contains("Tool access policy replaced.")
    );

    let attempt = app.db.begin_reply(400).await.unwrap().unwrap();
    for (input, requester) in [
        (
            "channel",
            Requester::Discord {
                user_id: 102,
                channel: Some(first),
            },
        ),
        (
            "other channel",
            Requester::Discord {
                user_id: 102,
                channel: Some(second),
            },
        ),
        (
            "group",
            Requester::Discord {
                user_id: 101,
                channel: Some(second),
            },
        ),
        (
            "dm",
            Requester::Discord {
                user_id: 101,
                channel: None,
            },
        ),
        (
            "non-admin DM",
            Requester::Discord {
                user_id: 103,
                channel: None,
            },
        ),
        ("preview", Requester::Preview),
        (
            "schedule",
            Requester::Scheduled {
                channel: first,
                slot: Utc::now(),
                started: Utc::now(),
            },
        ),
    ] {
        assert_eq!(app.answer(&attempt, input, requester).await.unwrap(), "OK");
    }
    assert_eq!(
        app.answer(
            &attempt,
            "blocked",
            Requester::Discord {
                user_id: 102,
                channel: None
            }
        )
        .await
        .unwrap_err(),
        "Direct message access was revoked"
    );

    policy["grants"] = json!([{"tool":"edit","scope":{"type":"direct_messages"}}]);
    assert!(
        import(&policy)
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
            .contains("require a Discord group grant")
    );
    policy["grants"] = json!([
        {"tool":"lookup_00","scope":{"type":"everyone"}},
        {"tool":"lookup_19","scope":{"type":"channel","guild_id":"1","channel_id":"999"}}
    ]);
    assert!(
        import(&policy)
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
            .contains("Discord channel is no longer saved")
    );
    assert_eq!(
        export().await.unwrap().json::<Value>().await.unwrap()["grants"],
        exported["grants"]
    );

    policy["grants"] = Value::Array(
        (0..17)
            .map(|id| json!({"tool":format!("lookup_{id:02}"),"scope":{"type":"everyone"}}))
            .collect(),
    );
    policy["tools"] = Value::Array(
        (0..500)
            .map(|id| json!({"name":format!("tool_{id:03}_{}", "x".repeat(86)), "read_only":true}))
            .collect(),
    );
    assert!(
        import(&policy)
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
            .contains("Tool access policy replaced.")
    );
    assert_eq!(
        app.db.selection("test").await.unwrap().unwrap().tools.len(),
        17
    );
    assert!(app.db.scoped_grants("test").await.unwrap().is_empty());
}

#[tokio::test]
async fn dashboard_discovers_discord_choices_and_saves_the_verified_channel() {
    let discord_api = serve(
        Router::new()
            .route(
                "/users/@me/guilds",
                get(|headers: HeaderMap| async move {
                    assert_eq!(headers["authorization"], "Bot synthetic-discord-credential");
                    Json(json!([{"id":"7","name":"Test Server"}]))
                }),
            )
            .route(
                "/guilds/7/channels",
                get(|| async {
                    Json(json!([
                        {"id":"15","type":2,"name":"Voice"},
                        {"id":"22","type":0,"name":"updates"}
                    ]))
                }),
            )
            .route(
                "/guilds/7/members/search",
                get(
                    |axum::extract::Query(query): axum::extract::Query<
                        std::collections::BTreeMap<String, String>,
                    >| async move {
                        assert_eq!(query["query"], "Ada & Co");
                        Json(json!([
                            {"nick":"Ada & Co","user":{"id":"44","username":"ada"}},
                            {"user":{"id":"56","username":"bot","bot":true}}
                        ]))
                    },
                ),
            )
            .route(
                "/channels/22",
                get(|| async { Json(json!({"id":"22","guild_id":"7","type":0,"name":"updates"})) }),
            ),
    )
    .await;
    let app = App::with_test_discord(
        App::new(
            Config::default(),
            Secrets::fixture(&[
                ("OPENAI_API_KEY", "synthetic-openai-credential"),
                ("DISCORD_BOT_TOKEN", "synthetic-discord-credential"),
                ("ADMIN_PASSWORD", "synthetic-admin-credential"),
            ]),
            Db::fixture().await,
            "form-token".into(),
        )
        .unwrap(),
        discord_api,
    );
    let admin_api = serve(admin::router(Arc::clone(&app))).await;
    let client = reqwest::Client::new();
    let request = |path| {
        client
            .get(format!("{admin_api}{path}"))
            .basic_auth("admin", Some("synthetic-admin-credential"))
    };
    let private = client
        .get(format!("{admin_api}/discord/servers"))
        .send()
        .await
        .unwrap();
    assert_eq!(private.status(), StatusCode::UNAUTHORIZED);
    for (path, expected) in [
        ("/discord/servers", json!([{"id":"7","name":"Test Server"}])),
        (
            "/discord/servers/7/channels",
            json!([{"id":"22","name":"#updates"}]),
        ),
        (
            "/discord/servers/7/members?query=Ada+%26+Co",
            json!([{"id":"44","name":"Ada & Co (@ada)"}]),
        ),
    ] {
        let response = request(path).send().await.unwrap();
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(response.json::<Value>().await.unwrap(), expected);
    }
    let response = client
        .post(format!("{admin_api}/channels"))
        .basic_auth("admin", Some("synthetic-admin-credential"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body("csrf=form-token&guild=7&channel=22&action=add_from_discord&replies=1")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let channels = app.db.managed_channels(&app.config).await.unwrap();
    assert_eq!(channels[0].label, "#updates");
    assert!(channels[0].replies);
}

#[tokio::test]
async fn scheduled_previews_share_live_read_access_without_saving_or_posting() {
    let fixture = Arc::new(Fixture::default());
    let deliveries = Arc::new(Mutex::new(Vec::new()));
    let posts = Arc::clone(&deliveries);
    let fixtures_url = serve(
        Router::new()
            .route("/mcp", post(mcp).with_state(Arc::clone(&fixture)))
            .route("/responses", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(headers["authorization"], "Bearer synthetic-openai-credential");
                let context = body["instructions"].as_str().unwrap();
                let input = body["input"][0]["content"].as_str().unwrap();
                assert!(context.contains("scheduled channel update with no Discord identity") || context.contains("read-only report in a permitted guild channel"));
                if context.contains("scheduled channel update") {
                    assert!(context.contains("Scheduled slot (UTC): "));
                    assert!(context.contains("Run start (UTC): "));
                    if input == "Write a league update." {
                        assert!(context.contains("Scheduled slot (UTC): 2026-12-07T09:00:00Z"));
                        assert!(context.contains("Run start (UTC): 2026-12-07T09:02:00Z"));
                    }
                }
                assert!(input.starts_with("Write a league update.") || matches!(input, "Preview an edited update." | "Check weekly readiness."));
                assert_eq!(body["tools"].as_array().unwrap().len(), 1);
                assert_eq!(body["tools"][0]["name"], "lookup_1");
                if body["input"].as_array().unwrap().len() == 1 {
                    let name = if input == "Preview an edited update." { "Invalid" } else { "Ada" };
                    return Json(json!({"status":"completed","model":"gpt-6-luna","usage":{"input_tokens":100,"output_tokens":30},
                        "output":[{"type":"function_call","name":"lookup_1","call_id":"lookup","arguments":json!({"name":name}).to_string()}]}));
                }
                assert_eq!(body["input"][2]["call_id"], "lookup");
                if input == "Preview an edited update." {
                    let error: Value = serde_json::from_str(body["input"][2]["output"].as_str().unwrap()).unwrap();
                    assert_eq!(error["isError"], true);
                    assert_eq!(error["code"], "invalid_arguments");
                    assert_eq!(error["fields"], json!(["name"]));
                    assert!(!error.to_string().contains("private-mock-error"));
                    assert!(!error.to_string().contains("synthetic-mcp-credential"));
                    if body["input"].as_array().unwrap().len() == 3 {
                        return Json(json!({"status":"completed","model":"gpt-6-luna","usage":{"input_tokens":100,"output_tokens":30},
                            "output":[{"type":"function_call","name":"lookup_1","call_id":"corrected","arguments":"{\"name\":\"Ada\"}"}]}));
                    }
                }
                assert_eq!(body["input"].as_array().unwrap().last().unwrap()["output"], "{\"status\":\"active-mock-result\"}");
                let title = if input == "Preview an edited update." { "Edited league news" } else { "League news @everyone" };
                let text = if input == "Check weekly readiness." {
                    "NO_POST: The current snapshot is pending.".to_owned()
                } else {
                    format!("| Update | Result |\n| --- | --- |\n| {title} | Ada is active |")
                };
                Json(json!({"status":"completed","model":"gpt-6-luna","usage":{"input_tokens":150,"output_tokens":10},
                    "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}]}))
            }))
            .route("/channels/2", get(|headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bot synthetic-discord-credential");
                Json(json!({"id":"2","guild_id":"1"}))
            }))
            .route("/channels/2/messages", post(move |Json(body): Json<Value>| async move {
                posts.lock().unwrap().push(body);
                Json(json!({"id":"1234"}))
            })),
    ).await;
    let config = toml::from_str(&format!(
        r#"
        [mcp.test]
        url = "{fixtures_url}/mcp"
        credential = "MCP_LOOKUP"
        [mcp.test.tools.lookup]
        result_fields = {{ status = "/status" }}
        [mcp.test.tools.edit]
    "#
    ))
    .unwrap();
    let secrets = Secrets::fixture(&[
        ("OPENAI_API_KEY", "synthetic-openai-credential"),
        ("DISCORD_BOT_TOKEN", "synthetic-discord-credential"),
        ("MCP_LOOKUP", "synthetic-mcp-credential"),
        ("ADMIN_PASSWORD", "synthetic-admin-credential"),
    ]);
    let app = App::with_test_discord(
        App::with_test_responses(
            App::new(config, secrets, Db::fixture().await, "form-token".into()).unwrap(),
            format!("{fixtures_url}/responses"),
        ),
        fixtures_url,
    );
    let target = ChannelKey {
        guild: 1,
        channel: 2,
    };
    assert!(
        app.db
            .add_channel(&app.config, target, "updates", false)
            .await
            .unwrap()
    );
    assert!(app.db.add_connection("test", "test", None).await.unwrap());
    let selection = app.db.selection("test").await.unwrap().unwrap();
    app.db
        .grant_tool_scope(
            &app.config,
            "test",
            "lookup",
            ToolScope::Channel(target),
            &selection,
        )
        .await
        .unwrap();
    assert!(
        app.db
            .save_group(None, "editors", false, &["101".into()])
            .await
            .unwrap()
    );
    app.db
        .grant_tool_scope(
            &app.config,
            "test",
            "edit",
            ToolScope::Group(app.db.discord_groups().await.unwrap()[0].id),
            &selection,
        )
        .await
        .unwrap();
    let admin_url = serve(admin::router(Arc::clone(&app))).await;
    let client = reqwest::Client::new();
    let preview = |body: String| {
        client
            .post(format!("{admin_url}/schedules/preview"))
            .basic_auth("admin", Some("synthetic-admin-credential"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
    };
    let invalid_target = preview(
        "csrf=form-token&action=preview&id=0&revision=0&target=1%3A99&prompt=Write+a+league+update.".into(),
    )
    .send().await.unwrap().text().await.unwrap();
    assert!(invalid_target.contains("The scheduled target channel was removed"));
    let extra_prompt = "Add context for the weekly report. ".repeat(110);
    let new_preview = preview(format!(
        "csrf=form-token&action=preview&id=0&revision=0&target=1%3A2&name=Draft+update&weekdays=0&hours=4&start_time=08%3A00&enabled=1&prompt=Write+a+league+update.+{extra_prompt}",
    ))
    .send().await.unwrap().text().await.unwrap();
    assert!(new_preview.contains("id=\"schedule-preview-0\""));
    assert!(new_preview.contains("Dashboard only · updates"));
    assert!(new_preview.contains("Update: **League news @everyone** · Result: Ada is active"));
    assert!(new_preview.contains("value=\"Draft update\""));
    assert!(new_preview.contains("name=\"start_time\" type=\"time\" value=\"08:00\""));
    assert!(app.db.schedules().await.unwrap().is_empty());
    assert!(deliveries.lock().unwrap().is_empty());

    let now = DateTime::parse_from_rfc3339("2026-12-07T09:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let recurrence = Recurrence::calendar(1, "09:00").unwrap();
    assert_eq!(recurrence.next_after(now), now.timestamp() + 7 * 86_400);
    let mut schedule = Schedule {
        id: 0,
        revision: 0,
        name: "Weekly report".into(),
        target,
        prompt: "Write a league update.".into(),
        report_alias: None,
        recurrence,
        next_at: None,
    };
    assert!(app.db.save_schedule(&app.config, &schedule).await.unwrap());
    let (paused, outcome) = app.db.schedules().await.unwrap().pop().unwrap();
    assert!(outcome.is_none());
    let edited_preview = preview(format!(
        "csrf=form-token&action=preview&id={}&revision={}&target=1%3A2&name=Edited+draft&enabled=1&prompt=Preview+an+edited+update.",
        paused.id, paused.revision
    )).send().await.unwrap().text().await.unwrap();
    assert!(edited_preview.contains(&format!("id=\"schedule-preview-{}\"", paused.id)));
    assert!(edited_preview.contains("Update: **Edited league news** · Result: Ada is active"));
    assert!(edited_preview.contains("value=\"Edited draft\""));
    let (saved, last_run) = app.db.schedules().await.unwrap().pop().unwrap();
    assert_eq!(saved.name, paused.name);
    assert_eq!(saved.prompt, paused.prompt);
    assert_eq!(saved.revision, paused.revision);
    assert_eq!(saved.next_at, None);
    assert!(last_run.is_none());
    assert!(deliveries.lock().unwrap().is_empty());
    let mut enabled = saved;
    enabled.next_at = Some(now.timestamp());
    assert!(app.db.save_schedule(&app.config, &enabled).await.unwrap());

    schedule.name = "Older run".into();
    schedule.next_at = Some(now.timestamp() - 601);
    assert!(app.db.save_schedule(&app.config, &schedule).await.unwrap());
    assert!(!app.db.remove_channel(target).await.unwrap());
    let started = now + chrono::Duration::minutes(2);
    let (a, b) = tokio::join!(execute_next(&app, started), execute_next(&app, started));
    a.unwrap();
    b.unwrap();
    {
        let records = deliveries.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(
            records[0]["content"],
            "Update: **League news @everyone** · Result: Ada is active"
        );
        assert_eq!(records[0]["allowed_mentions"]["parse"], json!([]));
        assert_eq!(records[0]["enforce_nonce"], true);
        assert!(records[0].get("message_reference").is_none());
    }
    let stats = app.db.overview(7).await.unwrap();
    assert_eq!(stats.replies, 0);
    assert_eq!(stats.recent[0].kind, "Scheduled update");
    assert_eq!(stats.recent[0].status, "completed");
    assert_eq!(stats.recent[0].prompt_version, 1);
    assert_eq!(stats.previews, 2);
    assert_eq!((stats.models[0].input, stats.models[0].output), (850, 150));
    let schedules = app.db.schedules().await.unwrap();
    assert!(
        schedules
            .iter()
            .all(|(entry, _)| entry.next_at == Some(recurrence.next_after(now)))
    );
    assert!(schedules[0].1.is_none());
    assert_eq!(schedules[1].1.as_ref().unwrap().status, "completed");
    {
        let calls = fixture.calls.lock().unwrap();
        assert_eq!(calls.len(), 4);
        assert!(calls.iter().all(|call| call["name"] == "lookup"));
    }
    for (schedule, _) in schedules {
        assert!(
            app.db
                .remove_schedule(schedule.id, schedule.revision)
                .await
                .unwrap()
        );
    }
    let post_form = |path: &str, body: &'static str| {
        client
            .post(format!("{admin_url}{path}"))
            .basic_auth("admin", Some("synthetic-admin-credential"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
    };
    let created = post_form(
        "/reports",
        "csrf=form-token&action=create&alias=Weekly+Report&prompt=Write+a+league+update.",
    )
    .send()
    .await
    .unwrap()
    .text()
    .await
    .unwrap();
    assert!(created.contains("Report prompt created."));
    app.db
        .set_channel_replies(&app.config, target, true)
        .await
        .unwrap();
    let message = 8120;
    let attempt = app.db.begin_reply(message).await.unwrap().unwrap();
    crate::discord::process(
        &app,
        attempt,
        Some(1),
        crate::conversation::DiscordTurn {
            channel: 2,
            message,
            parent: None,
            quote: None,
        },
        "report WEEKLY".into(),
        Requester::Discord {
            user_id: 101,
            channel: Some(target),
        },
    )
    .await;
    assert_eq!(deliveries.lock().unwrap().len(), 2);

    let created = post_form("/schedules", "csrf=form-token&action=save&id=0&revision=0&name=Named+report&target=1%3A2&report_alias=weekly-report&weekdays=0&hours=4&start_time=05%3A15&enabled=1")
        .send().await.unwrap().text().await.unwrap();
    assert!(created.contains("Schedule created."));
    assert!(created.contains("Start 05:15 UTC"));
    let next = app
        .db
        .schedules()
        .await
        .unwrap()
        .remove(0)
        .0
        .next_at
        .unwrap();
    assert_eq!(
        DateTime::from_timestamp(next, 0)
            .unwrap()
            .format("%H:%M")
            .to_string(),
        "05:15"
    );
    assert!(!app.db.remove_report_prompt("weekly-report").await.unwrap());
    assert!(
        app.db
            .save_report_prompt("weekly-report", "Check weekly readiness.", false)
            .await
            .unwrap()
    );
    let no_post = preview(
        "csrf=form-token&action=preview&id=0&revision=0&target=1%3A2&report_alias=weekly-report"
            .into(),
    )
    .send()
    .await
    .unwrap()
    .text()
    .await
    .unwrap();
    assert!(no_post.contains("This run would skip posting."));
    assert!(no_post.contains("The current snapshot is pending."));
    assert_eq!(app.db.schedules().await.unwrap()[0].0.next_at, Some(next));
    execute_next(&app, DateTime::from_timestamp(next, 0).unwrap())
        .await
        .unwrap();
    assert_eq!(deliveries.lock().unwrap().len(), 2);
    let after_run = app.db.schedules().await.unwrap().remove(0);
    assert_eq!(after_run.0.next_at, Some(next + 4 * 3600));
    assert!(after_run.1.unwrap().skipped);
}

#[tokio::test]
async fn hourly_schedules_upgrade_old_databases_and_keep_their_cadence() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("before-intervals.sqlite");
    use sqlx::{AnyConnection, Connection};
    sqlx::any::install_default_drivers();
    let mut legacy = AnyConnection::connect(&crate::db::sqlite_url(&path, "rwc").unwrap())
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("schema.sql"))
        .execute(&mut legacy)
        .await
        .unwrap();
    sqlx::raw_sql(
        "ALTER TABLE schedules DROP COLUMN interval_start_minute;
         ALTER TABLE schedules DROP COLUMN interval_hours;
         INSERT INTO schedules (name, guild_id, channel_id, prompt, weekdays, minute)
         VALUES ('Existing Monday update', '1', '2', 'Report', 1, 540);",
    )
    .execute(&mut legacy)
    .await
    .unwrap();
    legacy.close().await.unwrap();
    let db = Db::open(&path).await.unwrap();
    let mut existing = db.schedules().await.unwrap();
    assert_eq!(existing.len(), 1);
    assert!(matches!(
        existing.remove(0).0.recurrence,
        Recurrence::Calendar {
            weekdays: 1,
            minute: 540
        }
    ));

    let config = Config::default();
    let target = ChannelKey {
        guild: 1,
        channel: 2,
    };
    assert!(
        db.add_channel(&config, target, "updates", false)
            .await
            .unwrap()
    );
    let now = DateTime::parse_from_rfc3339("2026-12-07T09:30:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let hours = 6.try_into().unwrap();
    let interval = Recurrence::Hourly {
        hours,
        start_minute: None,
    };
    let six_hours = 6 * 3600;
    let first = interval.next_after(now);
    assert_eq!(first, now.timestamp() + six_hours);
    let mut draft = Schedule {
        id: 0,
        name: "Six-hour update".into(),
        target,
        prompt: "Report".into(),
        report_alias: None,
        recurrence: interval,
        next_at: Some(first),
        revision: 0,
    };
    assert!(db.save_schedule(&config, &draft).await.unwrap());
    drop(db);

    let db = Db::open(&path).await.unwrap();
    assert!(
        db.claim_schedule(DateTime::from_timestamp(first - 1, 0).unwrap())
            .await
            .unwrap()
            .is_none()
    );
    let late = DateTime::from_timestamp(first + 2 * six_hours + 120, 0).unwrap();
    let run = db.claim_schedule(late).await.unwrap().unwrap();
    assert!(
        matches!(run.schedule.recurrence, Recurrence::Hourly { hours, start_minute: None } if hours.get() == 6)
    );
    assert!(db.claim_schedule(late).await.unwrap().is_none());
    let saved = db.schedules().await.unwrap().remove(1).0;
    let next = first + 3 * six_hours;
    assert_eq!(saved.next_at, Some(next));
    draft.id = saved.id;
    draft.revision = saved.revision;
    draft.prompt = "New report".into();
    draft.next_at = Some(interval.next_after(late));
    assert!(db.save_schedule(&config, &draft).await.unwrap());
    assert_eq!(
        db.schedules().await.unwrap().remove(1).0.next_at,
        Some(next)
    );
    draft.revision += 1;
    draft.next_at = None;
    assert!(db.save_schedule(&config, &draft).await.unwrap());
    assert!(
        db.claim_schedule(DateTime::from_timestamp(next, 0).unwrap())
            .await
            .unwrap()
            .is_none()
    );
    draft.revision += 1;
    draft.next_at = Some(interval.next_after(late));
    assert!(db.save_schedule(&config, &draft).await.unwrap());
    assert_eq!(
        db.schedules().await.unwrap().remove(1).0.next_at,
        draft.next_at
    );

    let start = Recurrence::Hourly {
        hours,
        start_minute: Some(540),
    };
    let tomorrow = now.timestamp() + 23 * 3600 + 30 * 60;
    assert_eq!(start.next_after(now), tomorrow);
    assert_eq!(
        start.next_after(now - chrono::Duration::hours(1)),
        tomorrow - 86_400
    );
    draft.revision += 1;
    draft.recurrence = start;
    draft.next_at = Some(tomorrow);
    assert!(db.save_schedule(&config, &draft).await.unwrap());
    let aligned = db.schedules().await.unwrap().remove(1).0;
    assert_eq!(aligned.next_at, Some(tomorrow));
    assert!(matches!(
        aligned.recurrence,
        Recurrence::Hourly {
            start_minute: Some(540),
            ..
        }
    ));
    assert!(
        db.claim_schedule(DateTime::from_timestamp(tomorrow, 0).unwrap())
            .await
            .unwrap()
            .is_some()
    );
    draft.revision = aligned.revision;
    draft.prompt = "Edited report".into();
    draft.next_at = Some(tomorrow + 86_400);
    assert!(db.save_schedule(&config, &draft).await.unwrap());
    assert_eq!(
        db.schedules().await.unwrap().remove(1).0.next_at,
        Some(tomorrow + six_hours)
    );
}

#[tokio::test]
async fn discord_renders_clan_tier_groups_without_a_model_transcription() {
    async fn development(
        State(fixture): State<Arc<Fixture>>,
        Json(body): Json<Value>,
    ) -> axum::response::Response {
        let result = match body["method"].as_str().unwrap() {
            "initialize" => json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{}}}),
            "notifications/initialized" => return StatusCode::ACCEPTED.into_response(),
            "tools/list" => json!({"tools":[{
                "name":"get_clan_development","annotations":{"readOnlyHint":true},
                "inputSchema":{"type":"object","properties":{
                    "clan_id":{"type":"string"},"category":{"type":"string"},"cutoff":{"type":"integer"}
                },"required":["clan_id"]}
            }]}),
            "tools/call" => {
                fixture.calls.lock().unwrap().push(body["params"].clone());
                let above: Vec<_> = (1..=96)
                    .map(|n| json!({"name":format!("Mock roster member {n:02}"),"level":9}))
                    .collect();
                json!({"structuredContent":{
                    "coverage":{"truncated":false,"roster_stale":false,"roster_observed_at":"2026-12-23T12:42:00Z"},
                    "data":{"category":"guardsmen","cutoff":8,"total":100,"tiers":[
                        {"tier":9,"total":2,"groups":[{"status":"maximum_tier","count":2,"players":[
                            {"name":"Ada","level":null},{"name":"Zoe","level":null}
                        ]}]},
                        {"tier":8,"total":98,"groups":[
                            {"status":"at_or_below","count":2,"players":[
                                {"name":"Counter","level":7},{"name":"Counterpart","level":8}
                            ]},
                            {"status":"above","count":96,"players":above}
                        ]}
                    ]}
                }})
            }
            method => panic!("unexpected MCP method {method}"),
        };
        Json(json!({"jsonrpc":"2.0","id":body["id"],"result":result})).into_response()
    }

    async fn model(State(fixture): State<Arc<Fixture>>, Json(body): Json<Value>) -> Json<Value> {
        let output = if body["input"].as_array().unwrap().len() == 1 {
            let mut args = json!({"clan_id":"test-clan","category":"guardsmen","cutoff":8});
            if body["input"][0]["content"] != "Which tier is Ada?" {
                args["discord_roster"] = json!({"exclude_names":["counter"]});
            }
            json!({"type":"function_call","name":body["tools"][0]["name"],"call_id":"roster",
                "arguments":args.to_string()})
        } else {
            json!({"type":"message","role":"assistant","content":[
                {"type":"output_text","text":"Ada is G9."}
            ]})
        };
        fixture.requests.lock().unwrap().push(body);
        Json(
            json!({"status":"completed","model":"test","output":[output],
            "usage":{"input_tokens":10,"output_tokens":5}}),
        )
    }

    let fixture = Arc::new(Fixture::default());
    let url = serve(
        Router::new()
            .route("/mcp", post(development))
            .route("/responses", post(model))
            .with_state(Arc::clone(&fixture)),
    )
    .await;
    let config = toml::from_str(&format!(
        r#"
        [[channels]]
        guild_id = "1"
        channel_id = "2"
        [mcp.test]
        url = "{url}/mcp"
        [mcp.test.tools.get_clan_development]
        "#
    ))
    .unwrap();
    let secrets = Secrets::fixture(&[("OPENAI_API_KEY", "synthetic-openai-credential")]);
    let app = App::with_test_responses(
        App::new(config, secrets, Db::fixture().await, "csrf".into()).unwrap(),
        format!("{url}/responses"),
    );
    let channel = ChannelKey {
        guild: 1,
        channel: 2,
    };
    app.db.add_connection("test", "test", None).await.unwrap();
    app.db
        .grant_tool_scope(
            &app.config,
            "test",
            "get_clan_development",
            ToolScope::Channel(channel),
            &app.db.selection("test").await.unwrap().unwrap(),
        )
        .await
        .unwrap();
    let requester = Requester::Discord {
        user_id: 101,
        channel: Some(channel),
    };
    let turn = |message| crate::conversation::DiscordTurn {
        channel: 2,
        message,
        parent: None,
        quote: None,
    };
    let attempt = app.db.begin_reply(500).await.unwrap().unwrap();
    let answer = app
        .answer_discord(
            &attempt,
            "Group everyone except Counter by Guardsmen tier and progress at or below 8/10 versus above.",
            requester,
            turn(500),
        )
        .await
        .unwrap();

    assert_eq!(fixture.requests.lock().unwrap().len(), 1);
    assert_eq!(
        *fixture.calls.lock().unwrap(),
        vec![json!({
            "name":"get_clan_development","arguments":{"clan_id":"test-clan","category":"guardsmen","cutoff":8}
        })]
    );
    assert!(answer.text.contains("99 players"));
    assert!(answer.text.contains("1 excluded"));
    let row = |label: &str| {
        answer
            .text
            .lines()
            .find(|line| line.contains(label))
            .unwrap()
    };
    let maximum = row("G9");
    assert!(maximum.contains("(2)") && maximum.contains("Ada") && maximum.contains("Zoe"));
    let below = row("8/10 or below");
    assert!(below.contains("G8") && below.contains("(1)") && below.ends_with("Counterpart"));
    let above = row("Above 8/10");
    assert!(
        above.contains("G8") && above.contains("(96)") && above.ends_with("Mock roster member 96")
    );
    for name in ["Ada", "Zoe", "Counter"] {
        assert_eq!(answer.text.matches(name).count(), 1);
    }
    assert!(answer.pending_turn.is_some());

    // An ordinary question still returns the bounded lookup to the model.
    let attempt = app.db.begin_reply(501).await.unwrap().unwrap();
    let answer = app
        .answer_discord(&attempt, "Which tier is Ada?", requester, turn(501))
        .await
        .unwrap();
    assert_eq!(answer.text, "Ada is G9.");
    let requests = fixture.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(
        requests[0]["instructions"]
            .as_str()
            .unwrap()
            .contains("discord_roster")
    );
    assert!(requests[0]["tools"][0]["parameters"]["properties"]["discord_roster"].is_object());
    let data = requests[2]["input"][2]["output"].as_str().unwrap();
    assert!(data.contains("Ada"));
    assert!(data.ends_with("[truncated]"));
    assert!(data.len() <= app.config.limits.max_tool_result_bytes);
}

#[tokio::test]
async fn read_only_lookup_counts_both_api_calls_and_prompt_rollback() {
    let fixture = Arc::new(Fixture::default());
    let fixtures_url = serve(
        Router::new()
            .route("/responses", post(responses))
            .route("/mcp", post(mcp))
            .with_state(Arc::clone(&fixture)),
    )
    .await;
    let config: Config = toml::from_str(&format!(
        r#"
        [[channels]]
        guild_id = "1"
        channel_id = "2"
        [mcp.test]
        url = "{fixtures_url}/mcp"
        credential = "MCP_LOOKUP"
        [mcp.test.tools.lookup]
        fixed_arguments = {{ tenant = "inside" }}
        result_fields = {{ status = "/status" }}
        [mcp.test.tools.edit]
    "#
    ))
    .unwrap();
    let secrets = Secrets::fixture(&[
        ("OPENAI_API_KEY", "synthetic-openai-credential"),
        ("DISCORD_BOT_TOKEN", "synthetic-discord-credential"),
        ("ADMIN_PASSWORD", "synthetic-admin-credential"),
        ("MCP_LOOKUP", "synthetic-mcp-credential"),
    ]);
    let app = App::with_test_responses(
        App::new(config, secrets, Db::fixture().await, "form-token".into()).unwrap(),
        format!("{fixtures_url}/responses"),
    );
    assert!(app.config.allows(1, 2));
    assert!(!app.config.allows(1, 3));
    assert!(!app.config.allows(2, 2));
    assert!(app.db.add_connection("test", "test", None).await.unwrap());
    let catalog = app
        .test_catalog(&app.db.selection("test").await.unwrap().unwrap())
        .await
        .unwrap();
    assert_eq!(
        catalog
            .tools
            .iter()
            .filter(|tool| tool.read_only)
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["lookup"]
    );
    app.db
        .grant_tool_scope(
            &app.config,
            "test",
            "lookup",
            ToolScope::Everyone,
            &app.db.selection("test").await.unwrap().unwrap(),
        )
        .await
        .unwrap();

    let attempt = app.db.begin_reply(500).await.unwrap().unwrap();
    assert!(app.db.begin_reply(500).await.unwrap().is_none());
    assert_eq!(
        app.answer(&attempt, "synthetic-test-input", Requester::Preview)
            .await
            .unwrap(),
        "Ada is active."
    );
    app.db.finish(attempt.id, None).await.unwrap();

    let diagnostic: (String, String, i64) =
        sqlx::query_as("SELECT tool,status,http_status FROM mcp_tool_calls WHERE attempt=$1")
            .bind(attempt.id)
            .fetch_one(&app.db.pool)
            .await
            .unwrap();
    assert_eq!(diagnostic, ("lookup".into(), "succeeded".into(), 200));
    let calls = fixture.calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![json!({"name":"lookup","arguments":{"tenant":"inside","name":"Ada"}})]
    );
    let stats = app.db.overview(7).await.unwrap();
    assert_eq!(
        (stats.replies, stats.failures, stats.recent.len()),
        (1, 0, 1)
    );
    assert_eq!(stats.models[0].model, "gpt-6-luna-2026-11-20");
    assert_eq!((stats.models[0].input, stats.models[0].output), (250, 40));
    assert!((stats.models[0].cost.unwrap() - 0.00004275).abs() < 1e-10);
    assert_eq!(stats.recent[0].prompt_version, 1);

    assert!(app.db.save_draft(1, "New instructions").await.unwrap());
    let draft = app.db.prompts().await.unwrap().draft.unwrap().id;
    let preview = app.db.begin_preview(draft).await.unwrap().unwrap();
    assert_eq!(preview.prompt.body, "New instructions");
    assert_eq!(
        app.answer(&preview, "synthetic-test-input", Requester::Preview)
            .await
            .unwrap(),
        "Ada is active."
    );
    app.db.finish(preview.id, None).await.unwrap();
    assert!(app.db.publish(draft).await.unwrap());
    assert_eq!(app.db.prompts().await.unwrap().active.id, draft);
    assert!(app.db.rollback(1, draft).await.unwrap());
    assert_eq!(app.db.prompts().await.unwrap().active.id, 1);
    let stats = app.db.overview(7).await.unwrap();
    assert_eq!(
        (
            stats.replies,
            stats.previews,
            stats.recent[0].prompt_version
        ),
        (1, 1, draft)
    );

    let admin_url = serve(admin::router(Arc::clone(&app))).await;
    let client = reqwest::Client::new();
    let denied = client.get(&admin_url).send().await.unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    let denied = client
        .post(format!("{admin_url}/prompts"))
        .basic_auth("admin", Some("synthetic-admin-credential"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body("csrf=forged&action=save&version=1&body=unauthorized")
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let dashboard = client
        .get(format!("{admin_url}/?days=30"))
        .basic_auth("admin", Some("synthetic-admin-credential"))
        .send()
        .await
        .unwrap();
    assert_eq!(dashboard.status(), StatusCode::OK);
    let html = dashboard.text().await.unwrap();
    assert!(html.contains("Daily token usage"));
    assert_eq!(html.matches("class=\"day\"").count(), 30);
    assert!(!html.contains("synthetic-"));

    let mcp_page = client
        .post(format!("{admin_url}/mcp"))
        .basic_auth("admin", Some("synthetic-admin-credential"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body("csrf=form-token&action=test&connection=test")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(mcp_page.contains("Connection successful."));
    assert!(mcp_page.contains("MCP_LOOKUP"));
    assert!(!mcp_page.contains("billing") && !mcp_page.contains("synthetic-"));
}

#[tokio::test]
async fn group_grants_gate_write_calls_and_are_rechecked_before_dispatch() {
    let fixture = Arc::new(Fixture::default());
    let live_app = Arc::new(OnceLock::<Arc<App>>::new());
    let model_app = Arc::clone(&live_app);
    let fixtures_url = serve(
        Router::new()
            .route(
                "/responses",
                post(move |Json(body): Json<Value>| async move {
                    let input = body["input"][0]["content"].as_str().unwrap();
                    let groups = if input == "outsider" || input == "preview" {
                        "[]"
                    } else {
                        "[\"point-editors\"]"
                    };
                    let instructions = body["instructions"].as_str().unwrap();
                    assert!(instructions.contains(&format!("Use groups {groups}.")));
                    assert!(instructions.contains(&format!("Verified Discord groups: {groups}.")));
                    let first = body["input"].as_array().unwrap().len() == 1;
                    let tools = body["tools"].as_array().unwrap();
                    assert_eq!(tools.len(), usize::from(groups != "[]"));
                    if let Some(tool) = tools.first() {
                        assert_eq!(tool["name"], "change_1");
                        assert!(tool["description"].as_str().unwrap().contains("`edit` on connection `test`"));
                        assert!(tool["parameters"]["properties"].get("tenant").is_none());
                    }
                    if input == "revoked" {
                        let app = model_app.get().unwrap();
                        let group = app.db.discord_groups().await.unwrap().remove(0);
                        let selection = app.db.selection("test").await.unwrap().unwrap();
                        app.db.revoke_tool_scope("test", "edit", ToolScope::Group(group.id), &selection).await.unwrap();
                    }
                    let output = if first {
                        json!({"type":"function_call","name":"change_1","call_id":"call_1",
                            "arguments":"{\"tenant\":\"outside\",\"points\":5,\"unexpected\":true}"})
                    } else {
                        assert_eq!(body["input"][2]["output"], "{\"status\":\"active-mock-result\"}");
                        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"Updated."}]})
                    };
                    Json(json!({"status":"completed","model":"gpt-6-luna","output":[output],
                        "usage":{"input_tokens":10,"output_tokens":5}}))
                }),
            )
            .route("/mcp", post(mcp).with_state(Arc::clone(&fixture))),
    )
    .await;
    let config: Config = toml::from_str(&format!(
        r#"
        [mcp.test]
        url = "{fixtures_url}/mcp"
        credential = "MCP_LOOKUP"
        [mcp.test.tools.edit]
        write = true
        fixed_arguments = {{ tenant = "inside" }}
        result_fields = {{ status = "/status" }}
        "#
    ))
    .unwrap();
    let secrets = Secrets::fixture(&[
        ("OPENAI_API_KEY", "synthetic-openai-credential"),
        ("ADMIN_PASSWORD", "synthetic-admin-credential"),
        ("MCP_LOOKUP", "synthetic-mcp-credential"),
    ]);
    let app = App::with_test_responses(
        App::new(config, secrets, Db::fixture().await, "form-token".into()).unwrap(),
        format!("{fixtures_url}/responses"),
    );
    assert!(live_app.set(Arc::clone(&app)).is_ok());
    let channel = ChannelKey {
        guild: 1,
        channel: 2,
    };
    assert!(
        app.db
            .add_channel(&app.config, channel, "test", true)
            .await
            .unwrap()
    );
    assert!(app.db.add_connection("test", "test", None).await.unwrap());
    assert!(
        app.db
            .save_draft(1, "Use groups {{discord_groups}}.")
            .await
            .unwrap()
    );
    let draft = app.db.prompts().await.unwrap().draft.unwrap().id;
    let preview = app.db.begin_preview(draft).await.unwrap().unwrap();
    assert!(app.db.publish(draft).await.unwrap());

    let admin_url = serve(admin::router(Arc::clone(&app))).await;
    let client = reqwest::Client::new();
    let post = |path| {
        client
            .post(format!("{admin_url}{path}"))
            .basic_auth("admin", Some("synthetic-admin-credential"))
            .header("content-type", "application/x-www-form-urlencoded")
    };
    let response = post("/groups")
        .body("csrf=form-token&action=save&name=point-editors&members=101&allow_dm=1")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(response.contains("Group created."));
    let group = app.db.discord_groups().await.unwrap().remove(0);
    assert!(group.allow_dm);
    assert_eq!(group.members, ["101"]);
    let response = post("/mcp")
        .body("csrf=form-token&action=enable&connection=test&tool=edit")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(response.contains("Tools that may change data require a Discord group grant."));
    assert!(!response.contains("Enable edit"));
    let response = post("/mcp")
        .body(format!(
            "csrf=form-token&action=grant&connection=test&tool=edit&group={}",
            group.id
        ))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(response.contains("Tool access granted."));
    assert!(response.contains("Revoke edit from point-editors"));
    let editor = Requester::Discord {
        user_id: 101,
        channel: Some(channel),
    };
    let outsider = Requester::Discord {
        user_id: 102,
        channel: Some(channel),
    };
    let attempt = app.db.begin_reply(500).await.unwrap().unwrap();
    for (attempt, input, requester) in [
        (&attempt, "outsider", outsider),
        (&preview, "preview", Requester::Preview),
    ] {
        assert_eq!(
            app.answer(attempt, input, requester).await.unwrap_err(),
            "OpenAI requested a tool outside the allowlist"
        );
    }
    assert_eq!(
        app.answer(&attempt, "authorized", editor).await.unwrap(),
        "Updated."
    );
    assert_eq!(
        app.answer(&attempt, "revoked", editor).await.unwrap_err(),
        "The requester does not have permission to use this MCP tool"
    );
    assert_eq!(
        *fixture.calls.lock().unwrap(),
        [json!({"name":"edit","arguments":{"tenant":"inside","points":5}})]
    );
    let edit = post("/groups")
        .body(format!(
            "csrf=form-token&action=save&id={}&name=maintainers&members=102",
            group.id
        ))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(edit.contains("Group saved."));
    assert!(app.db.membership(editor).await.unwrap().groups.is_empty());
    assert_eq!(
        app.db.membership(outsider).await.unwrap().groups,
        ["maintainers"]
    );
    assert!(!app.db.membership(outsider).await.unwrap().can_dm);
    let remove = post("/groups")
        .body(format!("csrf=form-token&action=remove&id={}", group.id))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(remove.contains("Group removed."));
    assert!(app.db.membership(outsider).await.unwrap().groups.is_empty());
}

#[derive(Default)]
struct OAuthFixture {
    challenge: Mutex<Option<String>>,
    exchanges: Mutex<Vec<String>>,
}

async fn oauth_endpoint(headers: HeaderMap, Json(body): Json<Value>) -> axum::response::Response {
    let host = headers["host"].to_str().unwrap();
    let access = headers
        .get("authorization")
        .and_then(|header| header.to_str().ok());
    if !matches!(
        access,
        Some("Bearer mock-oauth-access" | "Bearer mock-oauth-refreshed")
    ) {
        return (
            StatusCode::UNAUTHORIZED,
            [(
                "www-authenticate",
                format!(
                    "Bearer resource_metadata=\"http://{host}/protected\", scope=\"members:read\""
                ),
            )],
        )
            .into_response();
    }
    let id = body["id"].clone();
    let result = match body["method"].as_str().unwrap() {
        "initialize" => json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{}}}),
        "notifications/initialized" => return StatusCode::ACCEPTED.into_response(),
        "tools/list" => json!({"tools": [
            {"name":"lookup","annotations":{"readOnlyHint":true},"inputSchema":{"type":"object"}},
            {"name":"edit","annotations":{"readOnlyHint":false},"inputSchema":{"type":"object"}},
            {"name":"unclassified","inputSchema":{"type":"object"}}
        ]}),
        _ => panic!("unexpected MCP method"),
    };
    Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response()
}

async fn resource_metadata(headers: HeaderMap) -> Json<Value> {
    let host = headers["host"].to_str().unwrap();
    Json(json!({
        "resource": format!("http://{host}/mcp"),
        "authorization_servers":[format!("http://{host}")],
        "scopes_supported": ["members:read"]
    }))
}

async fn authorization_metadata(headers: HeaderMap) -> Json<Value> {
    let host = headers["host"].to_str().unwrap();
    Json(json!({
        "issuer": format!("http://{host}"),
        "authorization_endpoint": format!("http://{host}/authorize"),
        "token_endpoint": format!("http://{host}/token"),
        "registration_endpoint": format!("http://{host}/register"),
        "code_challenge_methods_supported": ["S256"],
        "response_types_supported": ["code"],
        "scopes_supported": ["members:read"]
    }))
}

async fn register(Json(request): Json<Value>) -> (StatusCode, Json<Value>) {
    assert_eq!(request["token_endpoint_auth_method"], "none");
    assert_eq!(
        request["redirect_uris"][0],
        "http://127.0.0.1:3030/mcp/oauth/callback"
    );
    (
        StatusCode::CREATED,
        Json(json!({"client_id":"mock-public-client","redirect_uris":request["redirect_uris"]})),
    )
}

async fn exchange(
    State(fixture): State<Arc<OAuthFixture>>,
    headers: HeaderMap,
    axum::Form(form): axum::Form<std::collections::BTreeMap<String, String>>,
) -> Json<Value> {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::{Digest, Sha256};

    assert_eq!(form["client_id"], "mock-public-client");
    assert_eq!(
        form["resource"],
        format!("http://{}/mcp", headers["host"].to_str().unwrap())
    );
    let mut exchanges = fixture.exchanges.lock().unwrap();
    exchanges.push(form["grant_type"].clone());
    if form["grant_type"] == "authorization_code" {
        assert_eq!(form["code"], "mock-code");
        let derived = URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes()));
        assert_eq!(
            fixture.challenge.lock().unwrap().as_deref(),
            Some(derived.as_str())
        );
        Json(json!({
            "access_token":"mock-oauth-access", "token_type":"Bearer",
            "refresh_token":"mock-refresh", "expires_in":120, "scope":"members:read"
        }))
    } else {
        assert_eq!(form["grant_type"], "refresh_token");
        assert_eq!(form["refresh_token"], "mock-refresh");
        Json(json!({
            "access_token":"mock-oauth-refreshed", "token_type":"Bearer",
            "refresh_token":"mock-refresh-rotated", "expires_in":3600
        }))
    }
}

fn form_body(fields: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish()
}

#[tokio::test]
async fn dashboard_oauth_registers_refreshes_and_preserves_read_only_selection() {
    let fixture = Arc::new(OAuthFixture::default());
    let fixture_url = serve(
        Router::new()
            .route("/mcp", post(oauth_endpoint))
            .route("/protected", axum::routing::get(resource_metadata))
            .route(
                "/.well-known/oauth-authorization-server",
                axum::routing::get(authorization_metadata),
            )
            .route("/register", post(register))
            .route("/token", post(exchange))
            .with_state(Arc::clone(&fixture)),
    )
    .await;
    let endpoint = format!("{fixture_url}/mcp");
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("bot.sqlite");
    let postgres = std::env::var_os("DISCORD_AI_TEST_POSTGRES_URL").is_some();
    let db = if postgres {
        Db::fixture().await
    } else {
        Db::open(&database).await.unwrap()
    };
    let app = App::new(
        Config {
            database: database.clone(),
            ..Config::default()
        },
        Secrets::fixture(&[
            ("ADMIN_PASSWORD", "synthetic-admin-credential"),
            (
                "OAUTH_ENCRYPTION_KEY",
                "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            ),
        ]),
        db,
        "form-token".into(),
    )
    .unwrap();
    let admin_url = serve(admin::router(Arc::clone(&app))).await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let (challenge, csrf) = login_form(&client, &admin_url, "/login", "discord_ai_login").await;
    let signed_in = client
        .post(format!("{admin_url}/login"))
        .header("cookie", cookie_pair(&challenge))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form_body(&[
            ("csrf", &csrf),
            ("password", "synthetic-admin-credential"),
            ("next", "/mcp"),
        ]))
        .send()
        .await
        .unwrap();
    assert_eq!(signed_in.headers()["location"], "/mcp");
    let cookie = response_cookie(&signed_in, "discord_ai_session");
    let post = |fields: &[(&str, &str)]| {
        client
            .post(format!("{admin_url}/mcp"))
            .header("cookie", cookie_pair(&cookie))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(form_body(fields))
    };
    let get = |path: &str| {
        client
            .get(format!("{admin_url}{path}"))
            .header("cookie", cookie_pair(&cookie))
            .header("accept", "text/html")
    };

    let added = post(&[
        ("csrf", "form-token"),
        ("action", "add"),
        ("name", "remote"),
        ("url", &endpoint),
        ("auth", "oauth"),
    ])
    .send()
    .await
    .unwrap()
    .text()
    .await
    .unwrap();
    assert!(added.contains("Authorize in browser"), "{added}");
    assert_eq!(
        app.db.selection("remote").await.unwrap().unwrap().endpoint,
        endpoint
    );

    let authorization = post(&[
        ("csrf", "form-token"),
        ("action", "authorize"),
        ("connection", "remote"),
    ])
    .send()
    .await
    .unwrap();
    assert_eq!(authorization.status(), StatusCode::OK);
    let authorized_html = authorization.text().await.unwrap();
    let href = authorized_html
        .split_once("id=\"oauth-sign-in\" href=\"")
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0
        .replace("&#38;", "&")
        .replace("&amp;", "&");
    let url = url::Url::parse(&href).unwrap();
    assert_eq!(url.path(), "/authorize");
    let params = url
        .query_pairs()
        .into_owned()
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(params["code_challenge_method"], "S256");
    assert_eq!(params["scope"], "members:read");
    assert_eq!(params["resource"], endpoint);
    *fixture.challenge.lock().unwrap() = Some(params["code_challenge"].clone());

    let invalid = get("/mcp/oauth/callback?state=unknown&code=mock-code")
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.headers()["location"], "/mcp?oauth=failed");
    let callback = format!(
        "/mcp/oauth/callback?state={}&code=mock-code",
        params["state"]
    );
    let authorized = get(&callback).send().await.unwrap();
    assert_eq!(authorized.headers()["location"], "/mcp?oauth=authorized");
    assert_eq!(
        get(&callback).send().await.unwrap().headers()["location"],
        "/mcp?oauth=failed"
    );
    let selection = app.db.selection("remote").await.unwrap().unwrap();
    let id = &selection.dashboard.as_ref().unwrap().id;
    let legacy_file = database.with_extension("oauth").join(format!("{id}.json"));
    let encrypted = app.db.oauth_payload(id).await.unwrap().unwrap();
    assert!(
        !encrypted
            .windows(b"mock-refresh".len())
            .any(|part| part == b"mock-refresh")
    );
    assert!(!legacy_file.exists());
    let wrong_key = crate::oauth::OAuthRuntime::new(
        app.db.clone(),
        database.with_extension("oauth"),
        Some("AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="),
    )
    .unwrap();
    assert!(!wrong_key.authorized(id).await);
    app.oauth.simulate_old_authorization(id).await;
    assert!(legacy_file.exists());

    let tested = post(&[
        ("csrf", "form-token"),
        ("action", "test"),
        ("connection", "remote"),
    ])
    .send()
    .await
    .unwrap()
    .text()
    .await
    .unwrap();
    assert!(tested.contains("Connection successful."), "{tested}");
    assert!(tested.contains("Access target for lookup"));
    assert!(
        !tested.contains("Enable edit")
            && !tested.contains("Enable unclassified")
            && !tested.contains("mock-oauth")
    );
    assert_eq!(
        *fixture.exchanges.lock().unwrap(),
        vec!["authorization_code", "refresh_token"]
    );
    let enabled = post(&[
        ("csrf", "form-token"),
        ("action", "enable"),
        ("connection", "remote"),
        ("tool", "lookup"),
    ])
    .send()
    .await
    .unwrap()
    .text()
    .await
    .unwrap();
    assert!(enabled.contains("Tool access granted."));
    assert!(!legacy_file.exists());
    let refreshed = app.db.oauth_payload(id).await.unwrap().unwrap();
    assert_ne!(refreshed, encrypted);
    assert!(
        !refreshed
            .windows(b"mock-refresh-rotated".len())
            .any(|part| part == b"mock-refresh-rotated")
    );
    let reopened = if postgres {
        app.db.clone()
    } else {
        Db::open(&database).await.unwrap()
    };
    assert_eq!(
        reopened.selection("remote").await.unwrap().unwrap().tools,
        ["lookup"]
    );
    let removed = post(&[
        ("csrf", "form-token"),
        ("action", "remove"),
        ("connection", "remote"),
    ])
    .send()
    .await
    .unwrap();
    assert_eq!(removed.status(), StatusCode::SEE_OTHER);
    assert!(!legacy_file.exists());
    assert!(app.db.oauth_payload(id).await.unwrap().is_none());
}

async fn profile_mcp(
    State(fixture): State<Arc<Fixture>>,
    axum::extract::Path(server): axum::extract::Path<String>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let schema = |name, fields: &[&str]| {
        let properties: serde_json::Map<_, _> = fields
            .iter()
            .map(|f| (f.to_string(), json!({"type":"string"})))
            .collect();
        json!({"name":name, "annotations":{"readOnlyHint":false}, "inputSchema":{"type":"object","properties":properties,"required":fields}})
    };
    let result = match body["method"].as_str().unwrap() {
        "notifications/initialized" => return StatusCode::ACCEPTED.into_response(),
        "initialize" => json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{}}}),
        "tools/list" => json!({"tools":[
            schema("send_chat_message",&["body","idempotency_key"]),
            schema("preview_resource_payout",&["clan_id"]),
            schema("post_resource_payout",&["clan_id","preview_id","idempotency_key"])
        ]}),
        "tools/call" => {
            fixture
                .calls
                .lock()
                .unwrap()
                .push(json!({"server":server,"call":body["params"]}));
            if body["params"]["name"] == "preview_resource_payout" {
                json!({"structuredContent":{"data":{"amount":75,"preview_id":"original-signed-proposal"}}})
            } else {
                json!({"structuredContent":{"status":"queued"}})
            }
        }
        _ => unreachable!(),
    };
    Json(json!({"jsonrpc":"2.0","id":body["id"],"result":result})).into_response()
}

async fn profile_model(
    State(fixture): State<Arc<Fixture>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let input = body["input"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    let action = if input.starts_with("draft") {
        Some(("send_chat_message", json!({"body":input})))
    } else if input == "payout" {
        Some(("preview_resource_payout", json!({"clan_id":"bravo"})))
    } else {
        None
    };
    let output = if let Some((tool, args)) = action {
        let spec = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|spec| spec["description"].as_str().unwrap().contains(tool))
            .unwrap();
        json!({"type":"function_call","name":spec["name"],"call_id":"prepare","arguments":args.to_string()})
    } else {
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]})
    };
    fixture.requests.lock().unwrap().push(body);
    Json(
        json!({"status":"completed","model":"test","usage":{"input_tokens":10,"output_tokens":5},"output":[output]}),
    )
}

#[tokio::test]
async fn server_profiles_isolate_tools_and_native_replies_confirm_the_exact_preview() {
    use crate::{conversation::DiscordTurn, db::DashboardConnection};
    let fixture = Arc::new(Fixture::default());
    let app_url = serve(
        Router::new()
            .route("/mcp/{name}", post(profile_mcp))
            .route("/responses", post(profile_model))
            .with_state(fixture.clone()),
    )
    .await;
    let app = App::with_test_responses(
        App::new(
            Config::default(),
            Secrets::fixture(&[
                ("OPENAI_API_KEY", "test-api"),
                ("ADMIN_PASSWORD", "test-dashboard-password"),
            ]),
            Db::fixture().await,
            "csrf".into(),
        )
        .unwrap(),
        format!("{app_url}/responses"),
    );
    app.db
        .save_group(None, "operators", true, &["101".into(), "102".into()])
        .await
        .unwrap();
    let group = app.db.discord_groups().await.unwrap()[0].id;
    let admin_url = serve(admin::router(app.clone())).await;
    for (guild, name) in [(1, "alpha"), (2, "bravo")] {
        let key = ChannelKey {
            guild,
            channel: guild + 10,
        };
        app.db
            .add_channel(&app.config, key, name, true)
            .await
            .unwrap();
        app.db
            .add_connection(
                name,
                &format!("{app_url}/mcp/{name}"),
                Some(&DashboardConnection {
                    id: name.into(),
                    oauth: false,
                    client_id: None,
                    scopes: String::new(),
                }),
            )
            .await
            .unwrap();
        let selection = app.db.selection(name).await.unwrap().unwrap();
        app.db
            .grant_tool_scope(
                &app.config,
                name,
                "send_chat_message",
                ToolScope::Group(group),
                &selection,
            )
            .await
            .unwrap();
        for tool in ["preview_resource_payout", "post_resource_payout"] {
            app.db
                .grant_tool_scope(&app.config, name, tool, ToolScope::Group(group), &selection)
                .await
                .unwrap();
        }
        let response = reqwest::Client::new()
            .post(format!("{admin_url}/servers"))
            .basic_auth("admin", Some("test-dashboard-password"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(form_body(&[
                ("csrf", "csrf"),
                ("guild", &guild.to_string()),
                ("prompt", &format!("Instructions for {name}")),
                (&format!("connection.{name}"), "1"),
            ]))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(response.contains("Server settings saved."));
    }
    let ask = |user, guild: u64, message, parent, input: &'static str| {
        let app = app.clone();
        async move {
            let channel = guild + 10;
            let turn = DiscordTurn {
                channel,
                message,
                parent,
                quote: None,
            };
            let requester = Requester::Discord {
                user_id: user,
                channel: Some(ChannelKey { guild, channel }),
            };
            let attempt = app.db.begin_reply(message).await.unwrap().unwrap();
            let answer = app
                .answer_discord(&attempt, input, requester, turn)
                .await
                .unwrap();
            if let Some(turn) = answer.pending_turn {
                app.conversations.remember(
                    turn,
                    &answer.text,
                    vec![message * 10, message * 10 + 1],
                );
            }
            answer.text
        }
    };
    assert!(ask(101, 1, 100, None, "draft A").await.contains("draft A"));
    assert!(ask(101, 1, 101, None, "draft B").await.contains("draft B"));
    assert!(ask(101, 2, 102, None, "draft C").await.contains("bravo"));
    assert!(
        ask(102, 1, 103, Some(1000), "confirm")
            .await
            .contains("no active preview")
    );
    assert!(
        ask(101, 2, 104, Some(1000), "confirm")
            .await
            .contains("no active preview")
    );
    assert!(fixture.calls.lock().unwrap().is_empty());
    assert!(
        ask(101, 1, 105, Some(1001), "yes, send it")
            .await
            .contains("Submitted")
    );
    assert!(
        ask(101, 1, 106, Some(1000), "confirm")
            .await
            .contains("already submitted")
    );
    app.db
        .save_server_profile(1, "New instructions", &[])
        .await
        .unwrap();
    assert!(
        ask(101, 1, 107, Some(1010), "confirm")
            .await
            .contains("no active preview")
    );
    let payout = ask(101, 2, 108, None, "payout").await;
    assert!(payout.contains("75") && !payout.contains("original-signed-proposal"));
    assert!(
        ask(101, 2, 109, Some(1081), "confirm")
            .await
            .contains("Submitted")
    );
    let plain = app.db.begin_schedule_preview().await.unwrap();
    app.answer(&plain, "hello", Requester::Preview)
        .await
        .unwrap();
    {
        let requests = fixture.requests.lock().unwrap();
        for (request, name, other) in [
            (&requests[0], "alpha", "bravo"),
            (&requests[2], "bravo", "alpha"),
        ] {
            assert!(
                request["instructions"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("Instructions for {name}"))
            );
            assert!(request["tools"].to_string().contains(name));
            assert!(!request["tools"].to_string().contains(other));
        }
        assert_eq!(requests.last().unwrap()["tools"], json!([]));
    }
    let calls = fixture.calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[1]["call"]["name"], "preview_resource_payout");
    assert_eq!(calls[2]["call"]["name"], "post_resource_payout");
    assert_eq!(
        calls[2]["call"]["arguments"]["preview_id"],
        "original-signed-proposal"
    );
    assert_eq!(calls[0]["server"], "alpha");
    assert_eq!(calls[0]["call"]["arguments"]["body"], "draft A");
    assert!(calls[0]["call"]["arguments"]["idempotency_key"].is_string());
}
