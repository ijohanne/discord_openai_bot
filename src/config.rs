use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    net::SocketAddr,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use serde_json::{Map, Value};
use url::Url;

pub type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DatabaseBackend {
    #[default]
    Sqlite,
    Postgres,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub admin_bind: SocketAddr,
    pub admin_public_url: Option<Url>,
    pub database: PathBuf,
    pub database_backend: DatabaseBackend,
    pub legacy_oauth_dir: Option<PathBuf>,
    pub model: String,
    pub discord_message_content: bool,
    pub dm_server_aliases: BTreeMap<String, u64>,
    pub channels: Vec<Channel>,
    pub research_capture_channels: Vec<ResearchChannel>,
    pub limits: Limits,
    pub mcp: BTreeMap<String, Endpoint>,
    pub prices: BTreeMap<String, Price>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            admin_bind: SocketAddr::from(([127, 0, 0, 1], 3030)),
            admin_public_url: None,
            database: "discord-ai.sqlite".into(),
            database_backend: DatabaseBackend::Sqlite,
            legacy_oauth_dir: None,
            model: "gpt-6-luna".into(),
            discord_message_content: false,
            dm_server_aliases: BTreeMap::new(),
            channels: Vec::new(),
            research_capture_channels: Vec::new(),
            limits: Limits::default(),
            mcp: BTreeMap::new(),
            prices: BTreeMap::from([(
                "gpt-6-luna".into(),
                Price {
                    input_per_million: 0.10,
                    cached_input_per_million: Some(0.01),
                    output_per_million: 0.50,
                },
            )]),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Channel {
    pub guild_id: String,
    pub channel_id: String,
    #[serde(default)]
    pub label: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResearchChannel {
    pub guild_id: String,
    pub channel_id: String,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub timeout_seconds: u64,
    pub max_tool_calls: usize,
    pub max_tool_result_bytes: usize,
    pub max_output_tokens: u32,
    pub max_reply_chars: usize,
    pub max_concurrent: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            timeout_seconds: 45,
            max_tool_calls: 4,
            max_tool_result_bytes: 4096,
            max_output_tokens: 16_384,
            max_reply_chars: 2000,
            max_concurrent: 4,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    pub url: Url,
    pub credential: Option<String>,
    pub tools: BTreeMap<String, ToolPolicy>,
    #[serde(default = "yes")]
    pub require_read_only_hint: bool,
}

const fn yes() -> bool {
    true
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolPolicy {
    pub write: bool,
    pub fixed_arguments: Map<String, Value>,
    pub result_fields: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    pub input_per_million: f64,
    pub cached_input_per_million: Option<f64>,
    pub output_per_million: f64,
}

pub fn identifier(name: &str, max: usize) -> bool {
    !name.is_empty()
        && name.len() <= max
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub fn model_identifier(name: &str) -> bool {
    name.len() <= 250
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

pub fn production() -> bool {
    env::var("DISCORD_AI_MODE").as_deref() == Ok("production")
        || env::var_os("CREDENTIALS_DIRECTORY").is_some()
}

pub fn endpoint_url_allowed(url: &Url, production: bool) -> bool {
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    (url.scheme() == "https" || (!production && local && url.scheme() == "http"))
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let contents =
            fs::read_to_string(path).map_err(|_| "Could not read the TOML configuration")?;
        let config: Self = toml::from_str(&contents).map_err(|_| "Invalid TOML configuration")?;
        config.validate(production())?;
        Ok(config)
    }

    pub fn oauth_base(&self) -> Result<Url> {
        if let Some(url) = &self.admin_public_url {
            return Ok(url.clone());
        }
        if !self.admin_bind.ip().is_loopback() {
            return Err("Set admin_public_url before authorizing from a non-loopback dashboard");
        }
        Url::parse(&format!("http://{}/", self.admin_bind)).map_err(|_| "Invalid dashboard URL")
    }

    pub fn allows(&self, guild: u64, channel: u64) -> bool {
        self.channels.iter().any(|entry| {
            entry.guild_id.parse() == Ok(guild) && entry.channel_id.parse() == Ok(channel)
        })
    }

    pub fn captures_research(&self, key: crate::channels::ChannelKey) -> bool {
        self.research_capture_channels.iter().any(|entry| {
            entry.guild_id.parse() == Ok(key.guild) && entry.channel_id.parse() == Ok(key.channel)
        })
    }

    fn validate(&self, production: bool) -> Result<()> {
        if let Some(url) = &self.admin_public_url
            && (!endpoint_url_allowed(url, false)
                || url.path() != "/"
                || (url.scheme() == "http" && !self.admin_bind.ip().is_loopback()))
        {
            return Err("admin_public_url must be an HTTPS origin or a loopback HTTP origin");
        }
        if !model_identifier(&self.model) {
            return Err("Invalid model name");
        }
        let limits = &self.limits;
        if !(5..=180).contains(&limits.timeout_seconds)
            || limits.max_tool_calls > 12
            || !(256..=131_072).contains(&limits.max_tool_result_bytes)
            || !(128..=32_768).contains(&limits.max_output_tokens)
            || !(64..=2000).contains(&limits.max_reply_chars)
            || !(1..=16).contains(&limits.max_concurrent)
        {
            return Err("Request limits are outside their supported ranges");
        }
        let mut aliased_guilds = HashSet::new();
        for (alias, guild) in &self.dm_server_aliases {
            if !identifier(alias, 32)
                || !alias.as_bytes()[0].is_ascii_lowercase()
                || alias.bytes().any(|b| b.is_ascii_uppercase())
                || *guild == 0
                || !aliased_guilds.insert(guild)
            {
                return Err(
                    "Use one distinct lowercase DM alias per server, starting with a letter",
                );
            }
        }
        let mut channels = HashSet::new();
        for channel in &self.channels {
            let ids = (
                channel.guild_id.parse::<u64>(),
                channel.channel_id.parse::<u64>(),
            );
            match ids {
                (Ok(guild), Ok(id)) if guild > 0 && id > 0 && channels.insert((guild, id)) => {}
                _ => return Err("Invalid or duplicate Discord channel allowlist entry"),
            }
        }
        channels.clear();
        for channel in &self.research_capture_channels {
            let ids = (
                channel.guild_id.parse::<u64>(),
                channel.channel_id.parse::<u64>(),
            );
            match ids {
                (Ok(guild), Ok(id)) if guild > 0 && id > 0 && channels.insert((guild, id)) => {}
                _ => return Err("Invalid or duplicate Discord research capture channel"),
            }
        }
        if self.mcp.len() > 8 {
            return Err("At most eight MCP endpoints may be approved");
        }
        let mut credentials = HashSet::new();
        let mut urls = HashSet::new();
        for (name, endpoint) in &self.mcp {
            if !endpoint_url_allowed(&endpoint.url, production) || !identifier(name, 24) {
                return Err(
                    "Invalid MCP URL. Use HTTPS and omit embedded credentials, query parameters, and fragments",
                );
            }
            if !urls.insert(&endpoint.url) {
                return Err("Each MCP URL can have only one deployment policy");
            }
            if let Some(credential) = &endpoint.credential
                && (!credential.strip_prefix("MCP_").is_some_and(|suffix| {
                    !suffix.is_empty()
                        && suffix.len() <= 64
                        && suffix
                            .bytes()
                            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                }) || !credentials.insert(credential))
            {
                return Err("Each MCP endpoint requires its own MCP_ credential name");
            }
            if endpoint.tools.is_empty() {
                return Err("Specify at least one reviewed tool per MCP endpoint");
            }
            for (name, policy) in &endpoint.tools {
                if name.is_empty()
                    || name.len() > 128
                    || name.chars().any(char::is_control)
                    || policy
                        .result_fields
                        .values()
                        .any(|pointer| !pointer.starts_with('/'))
                {
                    return Err("Invalid MCP tool policy");
                }
            }
        }
        if self.prices.values().any(|price| {
            [
                price.input_per_million,
                price.cached_input_per_million.unwrap_or(0.0),
                price.output_per_million,
            ]
            .iter()
            .any(|value| !value.is_finite() || !(0.0..=100_000.0).contains(value))
        }) {
            return Err("Invalid model pricing");
        }
        Ok(())
    }
}

pub fn redact_json(value: &mut Value, redact: &impl Fn(&str) -> String) {
    match value {
        Value::String(text) => *text = redact(text),
        Value::Array(items) => items.iter_mut().for_each(|item| redact_json(item, redact)),
        Value::Object(object) => {
            *object = std::mem::take(object)
                .into_iter()
                .map(|(key, mut item)| {
                    redact_json(&mut item, redact);
                    (redact(&key), item)
                })
                .collect();
        }
        _ => {}
    }
}

pub struct Secrets(BTreeMap<String, String>);

impl Secrets {
    pub fn load(config: &Config) -> Result<Self> {
        let names = ["OPENAI_API_KEY", "DISCORD_BOT_TOKEN", "ADMIN_PASSWORD"]
            .into_iter()
            .chain((config.database_backend == DatabaseBackend::Postgres).then_some("DATABASE_URL"))
            .chain(std::iter::once("OAUTH_ENCRYPTION_KEY"))
            .chain(
                config
                    .mcp
                    .values()
                    .filter_map(|endpoint| endpoint.credential.as_deref()),
            );
        let mut local = BTreeMap::new();
        let credential_dir = if production() {
            Some(PathBuf::from(
                env::var_os("CREDENTIALS_DIRECTORY")
                    .ok_or("Systemd credentials are required in production")?,
            ))
        } else {
            if env::var("DISCORD_AI_LOAD_DOTENV").as_deref() == Ok("1")
                && Path::new(".env").exists()
            {
                let items = dotenvy::from_path_iter(".env").map_err(|_| "Could not open .env")?;
                for item in items {
                    let (key, value) = item.map_err(|_| "Invalid .env syntax")?;
                    local.entry(key).or_insert(value);
                }
            }
            None
        };
        let mut secrets = BTreeMap::new();
        for name in names {
            let value = match &credential_dir {
                Some(dir) => fs::read_to_string(dir.join(name)).ok(),
                None => env::var(name).ok().or_else(|| local.remove(name)),
            };
            if name == "OAUTH_ENCRYPTION_KEY"
                && value.as_ref().is_none_or(|value| value.trim().is_empty())
            {
                continue;
            }
            let value = value.ok_or("A required runtime credential is missing or unreadable")?;
            let value = value.trim_end_matches(['\r', '\n']);
            if value.is_empty() || !value.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
                return Err("A runtime credential is empty or contains unsupported characters");
            }
            secrets.insert(name.to_owned(), value.to_owned());
        }
        Ok(Self(secrets))
    }

    pub fn get(&self, name: &str) -> &str {
        &self.0[name]
    }

    pub fn optional(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    pub fn redact(&self, text: &str) -> String {
        let mut values: Vec<&str> = self.0.values().map(String::as_str).collect();
        values.sort_unstable_by_key(|value| std::cmp::Reverse(value.len()));
        values.into_iter().fold(text.to_owned(), |text, value| {
            text.replace(value, "[redacted]")
        })
    }

    pub fn redact_json(&self, value: &mut Value) {
        redact_json(value, &|text| self.redact(text));
    }

    #[cfg(test)]
    pub fn fixture(values: &[(&str, &str)]) -> Self {
        Self(
            values
                .iter()
                .map(|(key, value)| ((*key).into(), (*value).into()))
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_dotted_and_fine_tuned_model_ids() {
        for model in ["gpt-6.2-astra", "gpt-4.1", "ft:gpt-4.1:project::example"] {
            let config = Config {
                model: model.into(),
                ..Config::default()
            };
            assert!(config.validate(false).is_ok());
        }
        assert!(!model_identifier("not a model"));
    }

    #[test]
    fn accepts_large_mcp_report_budget_within_transport_bounds() {
        let report_budget = |bytes| {
            toml::from_str::<Config>(&format!("[limits]\nmax_tool_result_bytes = {bytes}"))
                .unwrap()
                .validate(false)
        };
        assert!(report_budget(98_304).is_ok());
        assert!(report_budget(131_072).is_ok());
        assert!(report_budget(131_073).is_err());
    }
}
