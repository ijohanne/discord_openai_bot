# Product

<!-- impeccable:product-schema 1 -->

## Platform

web

## Stack

Rust with server-rendered HTML and CSS. The dashboard ships in the same binary as the Discord bot. The operator overview is the default view for this implementation.

## Users

The operator of a self-hosted Discord bot. They check whether it is connected, review replies and API usage, manage Discord groups and tool access, and test changes to the system prompt.

## Product Purpose

Answer direct mentions in approved Discord channels and DMs from authorized users. Use live MCP tools within the requester’s permissions. Give the operator a private place to control the bot and trace each attempt to its prompt version.

## Operating Context

One bot across explicitly configured guild and channel pairs, with a Nix development shell and a NixOS service. The operator provides the Discord application and OpenAI project. The dashboard adds MCP servers by URL and handles provider sign-in in the browser.

## Capabilities and Constraints

The dashboard uses runtime authentication. Usage metadata lives in SQLite or PostgreSQL, and the dashboard never displays credential values. Each turn starts fresh. Prompt tests show results in the dashboard and incur API usage. Published prompt versions can be restored.

## Secrets

Inside `nix develop`, the app reads the gitignored `.env` file as dotenv data. The example file lists placeholders for the OpenAI project key, Discord bot token, admin password, database URL, OAuth encryption key, and optional per-endpoint MCP credentials. Secret values are never logged. Browser OAuth stores encrypted tokens in the selected database.

On NixOS, sops-nix supplies decrypted runtime paths and systemd passes the files to the service with `LoadCredential`. The app uses the same credential names and never loads `.env` in production. Keep plaintext credentials out of the Nix store, service arguments, and dashboard.
