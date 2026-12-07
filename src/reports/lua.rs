use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::{
    DateTime, Utc,
    format::{Item, StrftimeItems},
};
use chrono_tz::Tz;
use mlua::{
    HookTriggers, Lua, LuaOptions, LuaSerdeExt, MultiValue, StdLib, Value, VmState,
    chunk::ChunkMode, thread::ThreadStatus,
};

use crate::{
    access::Requester,
    config::Result,
    workflow::{App, ReportTools},
};

use super::RunTime;

pub const MAX_SOURCE_BYTES: usize = 32 * 1024;
const MAX_OUTPUT_BYTES: usize = 16 * 1024;
const MEMORY_BYTES: usize = 32 * 1024 * 1024;
const HOOK_INTERVAL: u32 = 1_000;
const HOOK_TICKS: u32 = 5_000;

fn vm() -> Result<Lua> {
    let lua = Lua::new_with(
        StdLib::COROUTINE | StdLib::MATH | StdLib::STRING | StdLib::TABLE | StdLib::UTF8,
        LuaOptions::default(),
    )
    .map_err(|_| "Could not initialize Lua")?;
    lua.set_memory_limit(MEMORY_BYTES)
        .map_err(|_| "Could not set the Lua memory limit")?;
    Ok(lua)
}

pub fn validate(source: &str) -> Result<()> {
    if source.trim().is_empty() || source.len() > MAX_SOURCE_BYTES {
        return Err("Enter a Lua script of up to 32 KB");
    }
    vm()?
        .load(source)
        .set_mode(ChunkMode::Text)
        .into_function()
        .map(|_| ())
        .map_err(|_| "The report has a Lua syntax error")
}

pub async fn run(app: &App, attempt: i64, source: &str, requester: Requester) -> Result<String> {
    let timeout = Duration::from_secs(app.config.limits.timeout_seconds);
    tokio::time::timeout(
        timeout,
        execute(app, attempt, source, requester, Instant::now() + timeout),
    )
    .await
    .map_err(|_| "The Lua report timed out")?
}

async fn execute(
    app: &App,
    attempt: i64,
    source: &str,
    requester: Requester,
    deadline: Instant,
) -> Result<String> {
    const SETUP: &str = "Could not initialize the Lua report environment";
    let lua = vm()?;
    let env = lua.create_table().map_err(|_| SETUP)?;
    for name in [
        "assert", "error", "ipairs", "pairs", "next", "select", "tonumber", "tostring", "type",
        "math", "string", "table", "utf8",
    ] {
        let value: Value = lua.globals().get(name).map_err(|_| SETUP)?;
        env.set(name, value).map_err(|_| SETUP)?;
    }
    let bridge: mlua::Function = lua
        .load("local yield = coroutine.yield; return function(...) return yield(...) end")
        .eval()
        .map_err(|_| SETUP)?;
    env.set("mcp", bridge).map_err(|_| SETUP)?;
    env.set(
        "ctx",
        lua.to_value(&RunTime::from_requester(requester))
            .map_err(|_| SETUP)?,
    )
    .map_err(|_| SETUP)?;
    let timestamp = lua
        .create_function(|_, text: String| {
            Ok(DateTime::parse_from_rfc3339(&text)
                .ok()
                .map(|value| value.timestamp()))
        })
        .map_err(|_| SETUP)?;
    env.set("timestamp", timestamp).map_err(|_| SETUP)?;
    let format_date = lua
        .create_function(|_, (time, zone, pattern): (i64, String, String)| {
            let items = StrftimeItems::new(&pattern);
            if pattern.len() > 80 || items.clone().any(|item| matches!(item, Item::Error)) {
                return Ok(None);
            }
            Ok(DateTime::<Utc>::from_timestamp(time, 0)
                .zip(zone.parse::<Tz>().ok())
                .map(|(date, zone)| {
                    date.with_timezone(&zone)
                        .format_with_items(items)
                        .to_string()
                }))
        })
        .map_err(|_| SETUP)?;
    env.set("date", format_date).map_err(|_| SETUP)?;

    let function = lua
        .load(source)
        .set_mode(ChunkMode::Text)
        .set_environment(env)
        .into_function()
        .map_err(|_| "The report has a Lua syntax error")?;
    let remaining = Arc::new(AtomicU32::new(HOOK_TICKS));
    let ticks = Arc::clone(&remaining);
    lua.set_global_hook(
        HookTriggers::new().every_nth_instruction(HOOK_INTERVAL),
        move |_, _| {
            if Instant::now() >= deadline || ticks.load(Ordering::Relaxed) == 0 {
                return Err(mlua::Error::RuntimeError(
                    "Report execution limit reached".into(),
                ));
            }
            ticks.fetch_sub(1, Ordering::Relaxed);
            Ok(VmState::Continue)
        },
    )
    .map_err(|_| SETUP)?;
    let thread = lua.create_thread(function).map_err(|_| SETUP)?;
    let mut resume_with = Value::Nil;
    let mut tools = ReportTools::new(app, attempt);
    loop {
        let mut output: MultiValue = thread.resume(resume_with).map_err(|error| {
            if remaining.load(Ordering::Relaxed) == 0 || Instant::now() >= deadline {
                "The Lua report exceeded its execution limit"
            } else if matches!(error, mlua::Error::MemoryError(_)) {
                "The Lua report exceeded its memory limit"
            } else {
                "The Lua report failed while running"
            }
        })?;
        if thread.status() == ThreadStatus::Finished {
            let Some(Value::String(text)) = output.pop_front() else {
                return Err("The Lua report must return message text");
            };
            let text = text
                .to_str()
                .map_err(|_| "The Lua report did not return valid UTF-8")?;
            if text.trim().is_empty() || text.len() > MAX_OUTPUT_BYTES {
                return Err("The Lua report must return between 1 byte and 16 KB of message text");
            }
            return Ok(app.secrets.redact(text.trim()));
        }
        let (Some(Value::String(connection)), Some(Value::String(tool)), Some(Value::Table(args))) =
            (output.pop_front(), output.pop_front(), output.pop_front())
        else {
            return Err("mcp expects a connection, tool name, and argument table");
        };
        let connection = connection
            .to_str()
            .map_err(|_| "Invalid report MCP connection")?
            .to_string();
        let tool = tool
            .to_str()
            .map_err(|_| "Invalid report MCP tool")?
            .to_string();
        if connection.len() > 128 || tool.len() > 128 || !output.is_empty() {
            return Err("Invalid report MCP tool call");
        }
        let args = lua
            .from_value(Value::Table(args))
            .map_err(|_| "Invalid report MCP arguments")?;
        let result = tools.read(app, requester, &connection, &tool, args).await?;
        resume_with = lua
            .to_value(&result)
            .map_err(|_| "Could not load the MCP result into Lua")?;
    }
}
