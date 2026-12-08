use reqwest::{
    Client, Response, StatusCode,
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use url::Url;

use crate::{
    config::{Endpoint, Result, Secrets, ToolPolicy, identifier, redact_json},
    telemetry::{CallDetails, ToolLog},
};

const MAX_CONTROL_WIRE_BYTES: usize = 256 * 1024;
const MAX_TOOL_WIRE_BYTES: usize = 4 * 1024 * 1024;
const PROTOCOLS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];

pub struct Catalog {
    session: Session,
    pub tools: Vec<Tool>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ToolOutput {
    Data(String),
    ReadError(String),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub input_schema: Value,
    #[serde(skip)]
    pub read_only: bool,
    #[serde(default)]
    annotations: Annotations,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Annotations {
    read_only_hint: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    tools: Vec<Tool>,
    next_cursor: Option<String>,
}

struct Session {
    http: Client,
    url: Url,
    auth: Option<HeaderValue>,
    protocol: Option<String>,
    session_id: Option<HeaderValue>,
    next_id: u64,
}

impl Session {
    async fn start(http: &Client, url: &Url, secret: Option<&str>) -> Result<Self> {
        let auth = secret
            .map(|secret| {
                let mut auth = HeaderValue::from_str(&format!("Bearer {secret}"))
                    .map_err(|_| "Invalid MCP credential")?;
                auth.set_sensitive(true);
                Ok::<_, &'static str>(auth)
            })
            .transpose()?;
        let mut session = Self {
            http: http.clone(),
            url: url.clone(),
            auth,
            protocol: None,
            session_id: None,
            next_id: 1,
        };
        let response = session
            .send(json!({
                "jsonrpc": "2.0", "id": 0, "method": "initialize",
                "params": {
                    "protocolVersion": PROTOCOLS[0],
                    "capabilities": {},
                    "clientInfo": {"name": "discord-ai-bot", "version": env!("CARGO_PKG_VERSION")}
                }
            }), None)
            .await?;
        session.session_id = response.headers().get("mcp-session-id").cloned();
        let init = rpc_result(read_rpc(response, 0, MAX_CONTROL_WIRE_BYTES).await?)?;
        let version = init["protocolVersion"]
            .as_str()
            .ok_or("Missing MCP protocol version")?;
        if !PROTOCOLS.contains(&version) || !init["capabilities"]["tools"].is_object() {
            return Err("MCP server did not negotiate a supported tools protocol");
        }
        session.protocol = Some(version.to_owned());
        let reply = session
            .send(
                json!({
                    "jsonrpc": "2.0", "method": "notifications/initialized"
                }),
                None,
            )
            .await?;
        if reply.status() != StatusCode::ACCEPTED && reply.status() != StatusCode::NO_CONTENT {
            return Err("MCP server rejected the initialization notification");
        }
        Ok(session)
    }

    fn redact_token(&self, text: &str) -> String {
        match self
            .auth
            .as_ref()
            .and_then(|header| header.to_str().ok())
            .and_then(|header| header.strip_prefix("Bearer "))
        {
            Some(token) if !token.is_empty() => text.replace(token, "[redacted]"),
            _ => text.to_owned(),
        }
    }

    async fn send(&self, body: Value, status: Option<&mut Option<i64>>) -> Result<Response> {
        let mut request = self
            .http
            .post(self.url.clone())
            .header(ACCEPT, "application/json, text/event-stream");
        if let Some(auth) = &self.auth {
            request = request.header(AUTHORIZATION, auth.clone());
        }
        if let Some(protocol) = &self.protocol {
            request = request.header("mcp-protocol-version", protocol);
        }
        if let Some(id) = &self.session_id {
            request = request.header("mcp-session-id", id.clone());
        }
        let response = request
            .json(&body)
            .send()
            .await
            .map_err(|_| "MCP endpoint could not be reached")?;
        if let Some(status) = status {
            *status = Some(i64::from(response.status().as_u16()));
        }
        match response.status() {
            status if status.is_success() => Ok(response),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                Err("MCP endpoint denied authorization")
            }
            StatusCode::GATEWAY_TIMEOUT => {
                Err("MCP gateway timed out waiting for the endpoint (HTTP 504)")
            }
            _ => Err("MCP endpoint returned an HTTP error"),
        }
    }

    async fn rpc(
        &mut self,
        method: &str,
        params: Value,
        mut details: Option<&mut CallDetails>,
    ) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let response = self
            .send(
                json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
                details
                    .as_deref_mut()
                    .map(|details| &mut details.http_status),
            )
            .await?;
        let limit = if matches!(method, "tools/list" | "tools/call") {
            MAX_TOOL_WIRE_BYTES
        } else {
            MAX_CONTROL_WIRE_BYTES
        };
        let reply = read_rpc(response, id, limit).await?;
        if let Some(details) = details {
            details.rpc_error_code = reply.pointer("/error/code").and_then(Value::as_i64);
        }
        rpc_result(reply)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let (Some(id), Some(protocol), Ok(runtime)) = (
            self.session_id.take(),
            self.protocol.take(),
            tokio::runtime::Handle::try_current(),
        ) {
            let mut request = self
                .http
                .delete(self.url.clone())
                .header("mcp-session-id", id)
                .header("mcp-protocol-version", protocol)
                .timeout(std::time::Duration::from_secs(3));
            if let Some(auth) = &self.auth {
                request = request.header(AUTHORIZATION, auth.clone());
            }
            runtime.spawn(async move {
                let _ = request.send().await;
            });
        }
    }
}

impl Catalog {
    pub async fn discover(
        http: &Client,
        url: &Url,
        credential: Option<&str>,
        endpoint: Option<&Endpoint>,
    ) -> Result<Self> {
        let mut session = Session::start(http, url, credential).await?;
        let mut tools = Vec::new();
        let mut cursor = None::<String>;
        for _ in 0..8 {
            let params = cursor
                .as_ref()
                .map_or_else(|| json!({}), |cursor| json!({"cursor": cursor}));
            let page: Page = serde_json::from_value(session.rpc("tools/list", params, None).await?)
                .map_err(|_| "Invalid MCP tool catalog")?;
            for mut tool in page.tools {
                tool.read_only = !crate::confirmation::requires_review(&tool.name)
                    && !endpoint
                        .and_then(|policy| policy.tools.get(&tool.name))
                        .is_some_and(|policy| policy.write)
                    && tool.annotations.read_only_hint.unwrap_or_else(|| {
                        endpoint.is_some_and(|policy| !policy.require_read_only_hint)
                    });
                if tool.name.is_empty()
                    || tool.name.len() > 128
                    || tool.name.chars().any(char::is_control)
                    || session.redact_token(&tool.name) != tool.name
                    || !tool_schema_is_bounded(&tool.input_schema)
                {
                    continue;
                }
                if let Some(endpoint) = endpoint
                    && !endpoint.tools.get(&tool.name).is_some_and(|policy| {
                        policy
                            .fixed_arguments
                            .keys()
                            .all(|key| tool.input_schema["properties"].get(key).is_some())
                    })
                {
                    continue;
                }
                if tools.iter().any(|entry: &Tool| entry.name == tool.name) {
                    return Err("MCP catalog contains a duplicate approved tool");
                }
                tool.description = session.redact_token(&tool.description);
                redact_json(&mut tool.input_schema, &|text| session.redact_token(text));
                tools.push(tool);
            }
            if page.next_cursor.as_deref().is_none_or(str::is_empty) {
                tools.sort_by(|left, right| left.name.cmp(&right.name));
                return Ok(Self { session, tools });
            }
            cursor = page.next_cursor;
        }
        Err("MCP tool catalog exceeded the page limit")
    }

    pub fn checked_arguments(
        &self,
        tool: &Tool,
        policy: &ToolPolicy,
        mut args: Map<String, Value>,
        secrets: &Secrets,
    ) -> Result<Map<String, Value>> {
        // Only accept declared arguments. Server policy always wins over a model-supplied value.
        args.retain(|key, _| tool.input_schema["properties"].get(key).is_some());
        args.extend(policy.fixed_arguments.clone());
        let mut sanitized = Value::Object(args.clone());
        // Reject credentials if a model attempts to transfer one to this endpoint.
        secrets.redact_json(&mut sanitized);
        redact_json(&mut sanitized, &|text| self.session.redact_token(text));
        if sanitized.as_object() != Some(&args) {
            return Err("MCP arguments contained credential material");
        }
        Ok(args)
    }

    pub async fn call(
        &mut self,
        name: &str,
        policy: &ToolPolicy,
        args: Map<String, Value>,
        secrets: &Secrets,
        max_bytes: usize,
        log: Option<ToolLog<'_>>,
    ) -> Result<ToolOutput> {
        let tool = self
            .tools
            .iter()
            .find(|tool| tool.name == name)
            .ok_or("MCP tool was not approved")?;
        let args = Value::Object(self.checked_arguments(tool, policy, args, secrets)?);
        let recording = if let Some(log) = log {
            log.start(name, &args, secrets).await
        } else {
            None
        };
        let mut details = CallDetails::default();
        let result = async {
            let reply = self
                .session
                .rpc(
                    "tools/call",
                    json!({"name": name, "arguments": args}),
                    Some(&mut details),
                )
                .await?;
            if reply["isError"] == true {
                details.record_tool_error(
                    reply
                        .pointer("/structuredContent/code")
                        .and_then(Value::as_str),
                );
                if !tool.read_only {
                    return Err("MCP tool reported a failure");
                }
                let mut error = tool_read_error(&reply, tool);
                secrets.redact_json(&mut error);
                redact_json(&mut error, &|text| self.session.redact_token(text));
                let error = error.to_string();
                details.result_trimmed = error.len() > max_bytes;
                return Ok(ToolOutput::ReadError(trim_bytes(&error, max_bytes)));
            }
            let mut data = result_data(&reply, policy)?;
            secrets.redact_json(&mut data);
            redact_json(&mut data, &|text| self.session.redact_token(text));
            let data = data.to_string();
            details.result_trimmed = data.len() > max_bytes;
            Ok(ToolOutput::Data(trim_bytes(&data, max_bytes)))
        }
        .await;
        if let Some(recording) = recording {
            recording
                .finish(details, result.as_ref().err().copied())
                .await;
        }
        result
    }
}

fn tool_read_error(reply: &Value, tool: &Tool) -> Value {
    // Error details from the endpoint may echo private data or request arguments.
    let structured = &reply["structuredContent"];
    let mut result =
        json!({"isError": true, "message": "The MCP lookup failed. Check the tool parameters."});
    for (key, pointer) in [("code", "/code"), ("recovery", "/recovery/kind")] {
        if let Some(value) = structured
            .pointer(pointer)
            .and_then(Value::as_str)
            .filter(|value| identifier(value, 64))
        {
            result[key] = value.into();
        }
    }
    let fields: Vec<&str> = structured
        .pointer("/details/fields")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|field| field["path"].as_str())
        .map(|path| {
            path.trim_start_matches('/')
                .trim_start_matches("arguments.")
                .trim_start_matches("arguments/")
        })
        .filter(|path| tool.input_schema["properties"].get(*path).is_some())
        .take(4)
        .collect();
    if !fields.is_empty() {
        result["fields"] = json!(fields);
    }
    result
}

fn tool_schema_is_bounded(schema: &Value) -> bool {
    schema["type"] == "object" && schema.to_string().len() <= 8192
}

impl Tool {
    pub fn model_spec(
        &self,
        alias: &str,
        connection: &str,
        policy: &ToolPolicy,
        secrets: &Secrets,
    ) -> Value {
        let mut schema = self.input_schema.clone();
        if let Some(properties) = schema["properties"].as_object_mut() {
            properties.retain(|key, _| !policy.fixed_arguments.contains_key(key));
        }
        if let Some(required) = schema["required"].as_array_mut() {
            required.retain(|key| {
                key.as_str()
                    .is_some_and(|key| !policy.fixed_arguments.contains_key(key))
            });
        }
        schema["additionalProperties"] = false.into();
        secrets.redact_json(&mut schema);
        let guidance = if self.read_only {
            ""
        } else {
            "Changes data. Use only for a change explicitly requested by the Discord user. "
        };
        let description = secrets.redact(&format!(
            "{guidance}MCP tool `{}` on connection `{connection}`. {}",
            self.name, self.description
        ));
        json!({
            "type": "function",
            "name": alias,
            "description": trim_bytes(&description, 1024),
            "parameters": schema,
            "strict": false,
        })
    }
}

fn result_data(reply: &Value, policy: &ToolPolicy) -> Result<Value> {
    let structured = reply
        .get("structuredContent")
        .filter(|value| value.is_object());
    if !policy.result_fields.is_empty() {
        let structured =
            structured.ok_or("MCP tool did not return the required structured data")?;
        return Ok(Value::Object(
            policy
                .result_fields
                .iter()
                .filter_map(|(name, pointer)| {
                    structured
                        .pointer(pointer)
                        .map(|value| (name.clone(), value.clone()))
                })
                .collect(),
        ));
    }
    if let Some(data) = structured {
        return Ok(data.clone());
    }
    let blocks = reply["content"]
        .as_array()
        .ok_or("MCP tool returned no data")?;
    let texts: Vec<_> = blocks
        .iter()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .collect();
    if texts.is_empty() {
        return Err("MCP tool returned no text or structured data");
    }
    Ok(json!(texts))
}

fn rpc_result(mut value: Value) -> Result<Value> {
    if value.get("error").is_some() || value["jsonrpc"] != "2.0" {
        return Err("MCP endpoint rejected a protocol request");
    }
    value
        .as_object_mut()
        .and_then(|object| object.remove("result"))
        .ok_or("Missing MCP result")
}

async fn read_rpc(mut response: Response, id: u64, max_bytes: usize) -> Result<Value> {
    let sse = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|header| header.to_str().ok())
        .is_some_and(|kind| kind.split(';').next() == Some("text/event-stream"));
    let mut buffer = Vec::new();
    let mut event = Vec::new();
    let mut consumed = 0;
    let mut scanned = 0;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "Could not read the MCP response")?
    {
        consumed += chunk.len();
        if consumed > max_bytes {
            return Err("MCP response exceeded the transport size limit");
        }
        buffer.extend_from_slice(&chunk);
        if !sse {
            continue;
        }
        let mut start = 0;
        for (index, _) in buffer
            .iter()
            .enumerate()
            .skip(scanned)
            .filter(|(_, byte)| **byte == b'\n')
        {
            let line = &buffer[start..index];
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            start = index + 1;
            if line.is_empty() && !event.is_empty() {
                let value: Value =
                    serde_json::from_slice(&event).map_err(|_| "Invalid MCP event")?;
                if value["id"].as_u64() == Some(id)
                    && (value.get("result").is_some() || value.get("error").is_some())
                {
                    return Ok(value);
                }
                event.clear();
            } else if let Some(data) = line.strip_prefix(b"data:") {
                if !event.is_empty() {
                    event.push(b'\n');
                }
                event.extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
            }
        }
        buffer.drain(..start);
        scanned = buffer.len();
    }
    if sse {
        return Err("MCP stream ended without a response");
    }
    let value: Value = serde_json::from_slice(&buffer).map_err(|_| "Invalid MCP response")?;
    if value["id"].as_u64() != Some(id) {
        return Err("MCP response ID did not match");
    }
    Ok(value)
}

pub fn trim_bytes(text: &str, max: usize) -> String {
    const SUFFIX: &str = " … [truncated]";
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max.saturating_sub(SUFFIX.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &text[..end], SUFFIX)
}
