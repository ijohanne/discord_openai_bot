CREATE TABLE IF NOT EXISTS admin_sessions (
    token_hash TEXT PRIMARY KEY NOT NULL,
    expires_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS prompt_versions (
    id INTEGER PRIMARY KEY,
    body TEXT NOT NULL,
    published_at TEXT
);

CREATE TABLE IF NOT EXISTS prompt_state (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    active INTEGER NOT NULL REFERENCES prompt_versions(id),
    draft INTEGER REFERENCES prompt_versions(id)
);

CREATE TABLE IF NOT EXISTS attempts (
    id INTEGER PRIMARY KEY,
    message_id TEXT UNIQUE,
    kind TEXT NOT NULL CHECK(kind IN ('Discord', 'Prompt test')),
    prompt_version INTEGER NOT NULL REFERENCES prompt_versions(id),
    started_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    status TEXT NOT NULL DEFAULT 'running' CHECK(status IN ('running','completed','failed')),
    failure TEXT
);

CREATE INDEX IF NOT EXISTS attempts_started_at ON attempts(started_at);

CREATE TABLE IF NOT EXISTS model_calls (
    id INTEGER PRIMARY KEY,
    attempt INTEGER NOT NULL REFERENCES attempts(id),
    model TEXT NOT NULL,
    input INTEGER NOT NULL CHECK(input >= 0),
    cached INTEGER NOT NULL CHECK(cached >= 0),
    output INTEGER NOT NULL CHECK(output >= 0),
    estimated_usd REAL
);

CREATE INDEX IF NOT EXISTS model_calls_attempt ON model_calls(attempt);

CREATE TABLE IF NOT EXISTS mcp_tool_calls (
    id INTEGER PRIMARY KEY,
    attempt INTEGER NOT NULL REFERENCES attempts(id) ON DELETE CASCADE,
    started_at INTEGER NOT NULL,
    source TEXT NOT NULL,
    connection TEXT NOT NULL,
    tool TEXT NOT NULL,
    selectors TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'running' CHECK(status IN ('running','succeeded','tool_error','failed','interrupted')),
    duration_ms INTEGER,
    http_status INTEGER,
    rpc_error_code INTEGER,
    tool_error_code TEXT,
    result_trimmed INTEGER,
    failure TEXT
);

CREATE INDEX IF NOT EXISTS mcp_tool_calls_started_at ON mcp_tool_calls(started_at);
CREATE INDEX IF NOT EXISTS mcp_tool_calls_attempt ON mcp_tool_calls(attempt);

CREATE TABLE IF NOT EXISTS research_cases (
    attempt INTEGER PRIMARY KEY REFERENCES attempts(id) ON DELETE CASCADE,
    captured_at INTEGER NOT NULL,
    question TEXT NOT NULL,
    reply TEXT
);

CREATE INDEX IF NOT EXISTS research_cases_captured_at ON research_cases(captured_at);

CREATE TABLE IF NOT EXISTS connections (
    name TEXT PRIMARY KEY,
    endpoint TEXT NOT NULL UNIQUE
);

CREATE TABLE IF NOT EXISTS allowed_tools (
    connection TEXT NOT NULL REFERENCES connections(name) ON DELETE CASCADE,
    tool TEXT NOT NULL,
    PRIMARY KEY (connection, tool)
);


CREATE TABLE IF NOT EXISTS dashboard_connections (
    connection TEXT PRIMARY KEY REFERENCES connections(name) ON DELETE CASCADE,
    id TEXT NOT NULL UNIQUE,
    oauth INTEGER NOT NULL CHECK(oauth IN (0, 1)),
    client_id TEXT,
    scopes TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS oauth_credentials (
    connection_id TEXT PRIMARY KEY NOT NULL REFERENCES dashboard_connections(id) ON DELETE CASCADE,
    ciphertext BLOB NOT NULL
);

CREATE TABLE IF NOT EXISTS discord_groups (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL UNIQUE,
    allow_dm INTEGER NOT NULL CHECK(allow_dm IN (0, 1))
);

CREATE TABLE IF NOT EXISTS discord_group_members (
    group_id INTEGER NOT NULL REFERENCES discord_groups(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL,
    PRIMARY KEY (group_id, user_id)
);

CREATE INDEX IF NOT EXISTS discord_group_members_user
    ON discord_group_members(user_id, group_id);

CREATE TABLE IF NOT EXISTS group_tool_grants (
    connection TEXT NOT NULL REFERENCES connections(name) ON DELETE CASCADE,
    tool TEXT NOT NULL,
    group_id INTEGER NOT NULL REFERENCES discord_groups(id) ON DELETE CASCADE,
    PRIMARY KEY (connection, tool, group_id)
);

CREATE TABLE IF NOT EXISTS group_dm_tool_grants (
    connection TEXT NOT NULL REFERENCES connections(name) ON DELETE CASCADE,
    tool TEXT NOT NULL,
    group_id INTEGER NOT NULL REFERENCES discord_groups(id) ON DELETE CASCADE,
    PRIMARY KEY (connection, tool, group_id)
);

CREATE TABLE IF NOT EXISTS discord_channels (
    guild_id TEXT NOT NULL,
    channel_id TEXT NOT NULL,
    label TEXT NOT NULL,
    replies INTEGER NOT NULL CHECK(replies IN (0, 1)),
    dashboard INTEGER NOT NULL CHECK(dashboard IN (0, 1)),
    PRIMARY KEY (guild_id, channel_id)
);

CREATE TABLE IF NOT EXISTS channel_tool_grants (
    connection TEXT NOT NULL REFERENCES connections(name) ON DELETE CASCADE,
    tool TEXT NOT NULL,
    guild_id TEXT NOT NULL,
    channel_id TEXT NOT NULL,
    PRIMARY KEY (connection, tool, guild_id, channel_id),
    FOREIGN KEY (guild_id, channel_id) REFERENCES discord_channels(guild_id, channel_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS dm_tool_grants (
    connection TEXT NOT NULL REFERENCES connections(name) ON DELETE CASCADE,
    tool TEXT NOT NULL,
    PRIMARY KEY (connection, tool)
);

CREATE TABLE IF NOT EXISTS report_prompts (
    alias TEXT PRIMARY KEY,
    prompt TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS report_scripts (
    alias TEXT NOT NULL REFERENCES report_prompts(alias) ON DELETE CASCADE,
    version INTEGER NOT NULL,
    source TEXT NOT NULL,
    released INTEGER NOT NULL DEFAULT 0 CHECK(released IN (0,1)),
    published INTEGER NOT NULL DEFAULT 0 CHECK(published IN (0,1)),
    PRIMARY KEY (alias, version)
);
CREATE UNIQUE INDEX IF NOT EXISTS published_report_script ON report_scripts(alias) WHERE published=1;

CREATE TABLE IF NOT EXISTS schedules (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    guild_id TEXT NOT NULL,
    channel_id TEXT NOT NULL,
    prompt TEXT NOT NULL,
    weekdays INTEGER NOT NULL CHECK(weekdays BETWEEN 1 AND 127),
    minute INTEGER NOT NULL CHECK(minute BETWEEN 0 AND 1439),
    next_at INTEGER,
    revision INTEGER NOT NULL DEFAULT 1,
    interval_hours INTEGER CHECK(interval_hours BETWEEN 1 AND 65535),
    interval_start_minute INTEGER CHECK(interval_start_minute BETWEEN 0 AND 1439),
    report_alias TEXT REFERENCES report_prompts(alias)
);

CREATE TABLE IF NOT EXISTS scheduled_runs (
    attempt INTEGER PRIMARY KEY REFERENCES attempts(id),
    schedule INTEGER NOT NULL,
    due_at INTEGER NOT NULL,
    skipped INTEGER NOT NULL DEFAULT 0 CHECK(skipped IN (0,1)),
    UNIQUE (schedule, due_at)
);

CREATE TABLE IF NOT EXISTS server_profiles (
    guild_id TEXT PRIMARY KEY NOT NULL,
    prompt TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS server_connections (
    guild_id TEXT NOT NULL REFERENCES server_profiles(guild_id) ON DELETE CASCADE,
    connection TEXT NOT NULL REFERENCES connections(name) ON DELETE CASCADE,
    PRIMARY KEY (guild_id, connection)
);
