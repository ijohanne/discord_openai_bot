use std::sync::Arc;

use askama::Template;
use axum::{
    Form,
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Redirect, Response},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::Utc;
use ring::hmac;
use serde::Deserialize;

use super::{App, csrf, random_id, render, secret_eq};

const SESSION_SECONDS: i64 = 7 * 24 * 60 * 60;
const LOGIN_SECONDS: i64 = 10 * 60;
const SESSION_COOKIE: &str = "discord_ai_session";
const LOGIN_COOKIE: &str = "discord_ai_login";

#[derive(Deserialize)]
pub(super) struct LoginQuery {
    next: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct LoginForm {
    next: String,
    csrf: String,
    password: String,
}

#[derive(Deserialize)]
pub(super) struct LogoutForm {
    csrf: String,
}

#[derive(Template)]
#[template(path = "login.html")]
struct LoginPage<'a> {
    next: &'a str,
    csrf: &'a str,
    problem: Option<&'static str>,
}

pub(super) fn wants_html(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|accept| {
            accept.split(',').any(|entry| {
                entry
                    .split(';')
                    .next()
                    .is_some_and(|media_type| media_type.trim().eq_ignore_ascii_case("text/html"))
            })
        })
}

pub(super) fn is_browser(headers: &HeaderMap) -> bool {
    wants_html(headers) || headers.contains_key("sec-fetch-site")
}

pub(super) fn redirect_to_login(uri: &Uri) -> Response {
    let next = uri.path_and_query().map_or("/", |path| path.as_str());
    let next = return_path(next);
    if next == "/" {
        return Redirect::to("/login").into_response();
    }
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("next", next)
        .finish();
    Redirect::to(&format!("/login?{query}")).into_response()
}

pub(super) async fn authenticated(app: &App, headers: &HeaderMap) -> bool {
    let Some(token) = cookie(app, headers, SESSION_COOKIE) else {
        return false;
    };
    app.db
        .has_admin_session(&session_hash(app, token), Utc::now().timestamp())
        .await
        .unwrap_or(false)
}

pub(super) async fn page(State(app): State<Arc<App>>, Query(query): Query<LoginQuery>) -> Response {
    login_page(&app, query.next.as_deref().unwrap_or("/"), None)
}

pub(super) async fn login(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    let next = return_path(&form.next);
    if !cookie(&app, &headers, LOGIN_COOKIE).is_some_and(|token| secret_eq(token, &form.csrf)) {
        return login_page(
            &app,
            next,
            Some("This sign-in form expired. Please try again."),
        );
    }
    if !secret_eq(app.secrets.get("ADMIN_PASSWORD"), &form.password) {
        return login_page(&app, next, Some("Incorrect password."));
    }
    let Ok(token) = random_id() else {
        return unavailable();
    };
    let now = Utc::now().timestamp();
    if app
        .db
        .create_admin_session(&session_hash(&app, &token), now, now + SESSION_SECONDS)
        .await
        .is_err()
    {
        return unavailable();
    }
    let mut response = Redirect::to(next).into_response();
    set_cookie(&app, &mut response, SESSION_COOKIE, &token, SESSION_SECONDS);
    set_cookie(&app, &mut response, LOGIN_COOKIE, "", 0);
    response
}

pub(super) async fn logout(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Form(form): Form<LogoutForm>,
) -> Response {
    if !csrf(&app, &form.csrf) {
        return (StatusCode::FORBIDDEN, "Reload the dashboard and try again.").into_response();
    }
    if let Some(token) = cookie(&app, &headers, SESSION_COOKIE)
        && app
            .db
            .delete_admin_session(&session_hash(&app, token))
            .await
            .is_err()
    {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "Sign-out is temporarily unavailable.",
        )
            .into_response();
    }
    let mut response = Redirect::to("/login").into_response();
    set_cookie(&app, &mut response, SESSION_COOKIE, "", 0);
    response
}

fn login_page(app: &App, next: &str, problem: Option<&'static str>) -> Response {
    let Ok(token) = random_id() else {
        return unavailable();
    };
    let page = render(LoginPage {
        next: return_path(next),
        csrf: &token,
        problem,
    });
    let mut response = match problem {
        Some(_) if page.status().is_success() => (StatusCode::UNAUTHORIZED, page).into_response(),
        _ => page,
    };
    set_cookie(app, &mut response, LOGIN_COOKIE, &token, LOGIN_SECONDS);
    response
}

fn unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "Sign-in is temporarily unavailable.",
    )
        .into_response()
}

fn return_path(next: &str) -> &str {
    if next.len() <= 2_048
        && let Ok(uri) = next.parse::<Uri>()
        && uri.scheme().is_none()
        && uri.authority().is_none()
        && matches!(
            uri.path(),
            "/" | "/channels" | "/mcp" | "/groups" | "/prompts" | "/reports/script"
        )
    {
        next
    } else {
        "/"
    }
}

fn session_hash(app: &App, token: &str) -> String {
    let key = hmac::Key::new(
        hmac::HMAC_SHA256,
        app.secrets.get("ADMIN_PASSWORD").as_bytes(),
    );
    URL_SAFE_NO_PAD.encode(hmac::sign(&key, token.as_bytes()))
}

fn cookie<'a>(app: &App, headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let name = cookie_name(app, name);
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|header| header.to_str().ok())
        .flat_map(|header| header.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find_map(|(key, value)| {
            (key == name
                && value.len() == 43
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
            .then_some(value)
        })
}

fn set_cookie(app: &App, response: &mut Response, name: &str, value: &str, max_age: i64) {
    let same_site = if name == LOGIN_COOKIE {
        "Strict"
    } else {
        "Lax"
    };
    let secure = if secure_cookies(app) { "; Secure" } else { "" };
    let name = cookie_name(app, name);
    let value = format!(
        "{name}={value}; Path=/; Max-Age={max_age}; HttpOnly; SameSite={same_site}{secure}"
    );
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(&value).expect("cookie uses ASCII constants and a base64url token"),
    );
}

fn cookie_name(app: &App, name: &str) -> String {
    if secure_cookies(app) {
        format!("__Host-{name}")
    } else {
        name.to_owned()
    }
}

fn secure_cookies(app: &App) -> bool {
    app.config
        .admin_public_url
        .as_ref()
        .is_some_and(|url| url.scheme() == "https")
}
