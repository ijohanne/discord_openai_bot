mod access;
mod admin;
mod channels;
mod config;
mod confirmation;
mod conversation;
mod db;
mod discord;
mod mcp;
mod oauth;
mod reports;
mod schedules;
mod servers;
mod telemetry;
mod workflow;

use std::{
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use config::{Config, Result, Secrets};
use db::Db;
use workflow::App;

const USAGE: &str = "Usage: discord-ai-bot [--config FILE] [--import-sqlite SNAPSHOT]\nDefault configuration: ./config.toml";

#[tokio::main]
async fn main() -> ExitCode {
    // Network payloads, panic details and upstream errors can contain credential material.
    std::panic::set_hook(Box::new(|_| eprintln!("Unexpected internal error.")));
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let mut path: Option<PathBuf> = None;
    let mut import: Option<PathBuf> = None;
    while let Some(flag) = args.next() {
        if flag == "--help" || flag == "-h" {
            println!("{USAGE}");
            return Ok(());
        }
        if flag == "--version" || flag == "-V" {
            println!("discord-ai-bot {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        let destination = if flag == "--config" && path.is_none() {
            &mut path
        } else if flag == "--import-sqlite" && import.is_none() {
            &mut import
        } else {
            return Err(USAGE);
        };
        *destination = Some(args.next().ok_or(USAGE)?.into());
    }
    let local_path = Path::new("config.toml");
    let config = match path.as_deref() {
        Some(path) => Config::load(path)?,
        None if !config::production() && matches!(local_path.try_exists(), Ok(false)) => {
            Config::default()
        }
        None => Config::load(local_path)?,
    };
    let secrets = Secrets::load(&config)?;
    let postgres_url = if config.database_backend == config::DatabaseBackend::Postgres {
        secrets.get("DATABASE_URL")
    } else {
        ""
    };
    if import.is_some() && config.database_backend != config::DatabaseBackend::Postgres {
        return Err("SQLite import requires a PostgreSQL destination");
    }
    if let Some(source) = import {
        let db = Db::connect(config.database_backend, &config.database, postgres_url).await?;
        db.import_sqlite(&source).await?;
        println!("Imported SQLite snapshot into PostgreSQL.");
        return Ok(());
    }
    let listener = tokio::net::TcpListener::bind(config.admin_bind)
        .await
        .map_err(|_| "Could not bind the admin HTTP listener")?;
    let db = Db::connect(config.database_backend, &config.database, postgres_url).await?;
    db.recover_attempts().await?;
    let mut random = [0; 32];
    getrandom::fill(&mut random).map_err(|_| "Could not create an admin CSRF token")?;
    let app = App::new(config, secrets, db, URL_SAFE_NO_PAD.encode(random))?;
    if let Err(reason) = app.oauth.migrate_legacy().await {
        eprintln!("{reason}");
    }
    let gateway = tokio::spawn(discord::listen(Arc::clone(&app)));
    let scheduler = tokio::spawn(schedules::run(Arc::clone(&app)));
    let conversation_expiry = tokio::spawn(conversation::expire(Arc::clone(&app)));
    let diagnostics_expiry = tokio::spawn(telemetry::expire(app.db.clone()));
    eprintln!("Admin HTTP listener is ready.");
    let result = axum::serve(listener, admin::router(app))
        .with_graceful_shutdown(shutdown())
        .await;
    gateway.abort();
    scheduler.abort();
    conversation_expiry.abort();
    diagnostics_expiry.abort();
    result.map_err(|_| "Admin HTTP listener stopped unexpectedly")
}

async fn shutdown() {
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests;
