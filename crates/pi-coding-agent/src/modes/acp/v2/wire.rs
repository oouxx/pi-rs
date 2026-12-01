//! ACP protocol **v2** wire helpers (preview).
//!
//! The v2 front-end speaks JSON-RPC directly (the pinned `agent-client-protocol`
//! 0.10 SDK only knows protocol v1), so the shapes it emits are built here from
//! the official v2 schema (<https://agentclientprotocol.com/protocol/v2/schema>).
//!
//! Most v1 payloads are structurally identical to their v2 counterparts
//! (content blocks, tool kinds/statuses, session info, plan entries), so those
//! are produced by serializing the v1 value and patching the renamed fields
//! (`id` → `configId`, `group` → `groupId`, tagged-union discriminators) instead
//! of duplicating the schema.

use agent_client_protocol as acp;
use serde_json::{json, Value};

/// The protocol version this front-end implements.
pub const PROTOCOL_VERSION: u16 = 2;

/// A JSON-RPC error produced while handling a request.
#[derive(Debug, Clone)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// `-32602` (Invalid params).
    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(-32602, message)
    }

    /// `-32601` (Method not found).
    pub fn method_not_found(method: &str) -> Self {
        Self::new(-32601, format!("Method not found: {method}"))
    }

    /// `-32002` (Resource not found) carrying the v2 `data.sessionId`.
    pub fn session_not_found(session_id: &str) -> Self {
        let mut error = Self::new(-32002, format!("Session not found: {session_id}"));
        error.data = Some(json!({ "sessionId": session_id }));
        error
    }

    /// `-32022` (Unsupported protocol version) with the v2 structured data.
    pub fn unsupported_protocol_version(requested: u16) -> Self {
        let mut error = Self::new(-32022, "Unsupported protocol version");
        error.data = Some(json!({ "requested": requested, "supported": [PROTOCOL_VERSION] }));
        error
    }
}

/// Build a JSON-RPC success response.
pub fn response(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

/// Build a JSON-RPC error response.
pub fn error_response(id: &Value, error: &RpcError) -> Value {
    let mut body = json!({ "code": error.code, "message": error.message });
    if let Some(data) = &error.data {
        if let Some(obj) = body.as_object_mut() {
            obj.insert("data".to_string(), data.clone());
        }
    }
    json!({ "jsonrpc": "2.0", "id": id, "error": body })
}

/// Build a `session/update` notification frame.
pub fn session_update(session_id: &str, update: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": { "sessionId": session_id, "update": update },
    })
}

/// A v2 `state_update` update object.
pub fn state_update(state: &str, stop_reason: Option<&str>, error: Option<Value>) -> Value {
    let mut update = json!({ "sessionUpdate": "state_update", "state": state });
    let Some(obj) = update.as_object_mut() else {
        return update;
    };
    if let Some(reason) = stop_reason {
        obj.insert("stopReason".to_string(), json!(reason));
    }
    if let Some(error) = error {
        obj.insert("error".to_string(), error);
    }
    update
}

/// A v2 `user_message` whole-message upsert.
pub fn user_message(message_id: &str, content: Value) -> Value {
    json!({
        "sessionUpdate": "user_message",
        "messageId": message_id,
        "content": content,
    })
}

/// Map a v1 stop reason onto its v2 wire name.
pub fn stop_reason_name(reason: &acp::StopReason) -> &'static str {
    match reason {
        acp::StopReason::MaxTokens => "max_tokens",
        acp::StopReason::MaxTurnRequests => "max_turn_requests",
        acp::StopReason::Refusal => "refusal",
        acp::StopReason::Cancelled => "cancelled",
        _ => "end_turn",
    }
}

/// A JSON-RPC error object as carried on an `error` stop reason.
pub fn error_object(error: &RpcError) -> Value {
    let mut body = json!({ "code": error.code, "message": error.message });
    if let Some(data) = &error.data {
        if let Some(obj) = body.as_object_mut() {
            obj.insert("data".to_string(), data.clone());
        }
    }
    body
}

/// Rewrite a serialized v1 `SessionConfigOption` into the v2 shape.
pub fn config_option_value(option: Value) -> Value {
    let mut option = option;
    let Some(obj) = option.as_object_mut() else {
        return Value::Null;
    };
    if let Some(id) = obj.remove("id") {
        obj.insert("configId".to_string(), id);
    }
    // The `type` discriminator comes from the v1 flattened `SessionConfigKind`
    // (`select` / `boolean`), which v2 keeps.
    if let Some(Value::Array(options)) = obj.get_mut("options") {
        let grouped = options.iter().any(|entry| {
            entry
                .as_object()
                .is_some_and(|entry| entry.contains_key("group"))
        });
        if grouped {
            for entry in options.iter_mut() {
                if let Some(entry) = entry.as_object_mut() {
                    if let Some(group) = entry.remove("group") {
                        entry.insert("groupId".to_string(), group);
                    }
                }
            }
        }
    }
    option
}

/// The v2 `configOptions` array for a session.
pub fn config_options_value(options: &[acp::SessionConfigOption]) -> Value {
    Value::Array(
        options
            .iter()
            .map(|option| config_option_value(serde_json::to_value(option).unwrap_or(Value::Null)))
            .collect(),
    )
}

/// Rewrite a serialized v1 `AvailableCommand` into the v2 tagged unions.
pub fn command_value(command: Value) -> Value {
    let mut command = command;
    let Some(obj) = command.as_object_mut() else {
        return Value::Null;
    };
    obj.entry("type".to_string())
        .or_insert_with(|| json!("command"));
    if let Some(Value::Object(input)) = obj.get_mut("input") {
        input
            .entry("type".to_string())
            .or_insert_with(|| json!("text"));
    }
    command
}

/// The v2 `availableCommands` array for a session.
pub fn commands_value(commands: &[acp::AvailableCommand]) -> Value {
    Value::Array(
        commands
            .iter()
            .map(|command| command_value(serde_json::to_value(command).unwrap_or(Value::Null)))
            .collect(),
    )
}

/// A v2 `SessionInfo` object.
pub fn session_info(
    session_id: &str,
    cwd: &str,
    title: Option<&str>,
    updated_at: Option<&str>,
) -> Value {
    let mut info = json!({ "sessionId": session_id, "cwd": cwd });
    let Some(obj) = info.as_object_mut() else {
        return info;
    };
    if let Some(title) = title {
        obj.insert("title".to_string(), json!(title));
    }
    if let Some(updated_at) = updated_at {
        obj.insert("updatedAt".to_string(), json!(updated_at));
    }
    info
}

/// Read a required absolute path parameter, rejecting relative ones with
/// `-32602` (v2 requires absolute paths for `cwd` and `additionalDirectories`).
pub fn absolute_path(value: &Value, field: &str) -> Result<String, RpcError> {
    let raw = value
        .as_str()
        .ok_or_else(|| RpcError::invalid_params(format!("{field} must be a string")))?;
    let path = std::path::Path::new(raw);
    if !path.is_absolute() {
        return Err(RpcError::invalid_params(format!(
            "{field} must be an absolute path: {raw}"
        )));
    }
    Ok(raw.to_string())
}

/// Parse the v2 `mcpServers` array into the v1 MCP server list the session
/// layer consumes.
///
/// v2 requires an explicit `type` discriminator, drops the legacy SSE
/// transport, requires absolute stdio `command` paths and unique names.
pub fn mcp_servers(params: &Value) -> Result<Vec<acp::McpServer>, RpcError> {
    let Some(servers) = params.get("mcpServers") else {
        return Ok(Vec::new());
    };
    if servers.is_null() {
        return Ok(Vec::new());
    }
    let servers = servers
        .as_array()
        .ok_or_else(|| RpcError::invalid_params("mcpServers must be an array"))?;
    let mut parsed = Vec::with_capacity(servers.len());
    let mut names = std::collections::HashSet::new();
    for server in servers {
        let obj = server
            .as_object()
            .ok_or_else(|| RpcError::invalid_params("mcpServers entries must be objects"))?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_params("mcpServers entry is missing `name`"))?
            .to_string();
        if !names.insert(name.clone()) {
            return Err(RpcError::invalid_params(format!(
                "duplicate MCP server name: {name}"
            )));
        }
        match obj.get("type").and_then(Value::as_str) {
            Some("stdio") => {
                let command = obj
                    .get("command")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("stdio MCP server needs `command`"))?;
                if !std::path::Path::new(command).is_absolute() {
                    return Err(RpcError::invalid_params(format!(
                        "stdio MCP server `command` must be an absolute path: {command}"
                    )));
                }
                let args = obj
                    .get("args")
                    .and_then(Value::as_array)
                    .map(|args| {
                        args.iter()
                            .filter_map(|arg| arg.as_str().map(str::to_string))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let env = obj
                    .get("env")
                    .and_then(Value::as_array)
                    .map(|env| {
                        env.iter()
                            .filter_map(|entry| {
                                let entry = entry.as_object()?;
                                let name = entry.get("name")?.as_str()?;
                                let value = entry.get("value")?.as_str()?;
                                Some(acp::EnvVariable::new(name.to_string(), value.to_string()))
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                parsed.push(acp::McpServer::Stdio(
                    acp::McpServerStdio::new(name, command).args(args).env(env),
                ));
            }
            Some("http") => {
                let url = obj
                    .get("url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("http MCP server needs `url`"))?;
                let headers = obj
                    .get("headers")
                    .and_then(Value::as_array)
                    .map(|headers| {
                        headers
                            .iter()
                            .filter_map(|header| {
                                let header = header.as_object()?;
                                let name = header.get("name")?.as_str()?;
                                let value = header.get("value")?.as_str()?;
                                Some(acp::HttpHeader::new(name.to_string(), value.to_string()))
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                parsed.push(acp::McpServer::Http(
                    acp::McpServerHttp::new(name, url).headers(headers),
                ));
            }
            Some(other) => {
                return Err(RpcError::invalid_params(format!(
                    "unsupported MCP transport: {other}"
                )));
            }
            None => {
                return Err(RpcError::invalid_params(
                    "mcpServers entries require a `type` discriminator",
                ));
            }
        }
    }
    Ok(parsed)
}

/// Parse a v2 `prompt` content-block array.
///
/// Returns the blocks as received (for the `user_message` upsert) plus the
/// equivalent v1 blocks the pi session layer consumes. Audio is rejected with
/// `-32602` because the agent does not advertise `session.prompt.audio`.
pub fn prompt_blocks(params: &Value) -> Result<(Vec<Value>, Vec<acp::ContentBlock>), RpcError> {
    let blocks = params
        .get("prompt")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::invalid_params("prompt must be an array of content blocks"))?;
    if blocks.is_empty() {
        return Err(RpcError::invalid_params("prompt must not be empty"));
    }
    let mut raw = Vec::with_capacity(blocks.len());
    let mut parsed = Vec::with_capacity(blocks.len());
    for block in blocks {
        let obj = block
            .as_object()
            .ok_or_else(|| RpcError::invalid_params("content blocks must be objects"))?;
        let kind = obj
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_params("content blocks need a `type`"))?;
        let converted = match kind {
            "text" => {
                let text = obj
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("text block needs `text`"))?;
                acp::ContentBlock::Text(acp::TextContent::new(text))
            }
            "image" => {
                let data = obj
                    .get("data")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("image block needs `data`"))?;
                let mime = obj
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("image block needs `mimeType`"))?;
                acp::ContentBlock::Image(acp::ImageContent::new(data, mime))
            }
            "resource_link" => {
                let uri = obj
                    .get("uri")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("resource_link needs `uri`"))?;
                let name = obj.get("name").and_then(Value::as_str).unwrap_or(uri);
                acp::ContentBlock::ResourceLink(acp::ResourceLink::new(name, uri))
            }
            "resource" => {
                let resource = obj
                    .get("resource")
                    .and_then(Value::as_object)
                    .ok_or_else(|| RpcError::invalid_params("resource needs `resource`"))?;
                let uri = resource
                    .get("uri")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("resource needs `uri`"))?;
                let mime = resource.get("mimeType").and_then(Value::as_str);
                let embedded = if let Some(text) = resource.get("text").and_then(Value::as_str) {
                    let text = acp::TextResourceContents::new(text, uri);
                    acp::EmbeddedResourceResource::TextResourceContents(match mime {
                        Some(mime) => text.mime_type(mime),
                        None => text,
                    })
                } else if let Some(blob) = resource.get("blob").and_then(Value::as_str) {
                    let blob = acp::BlobResourceContents::new(blob, uri);
                    acp::EmbeddedResourceResource::BlobResourceContents(match mime {
                        Some(mime) => blob.mime_type(mime),
                        None => blob,
                    })
                } else {
                    return Err(RpcError::invalid_params(
                        "resource needs `text` or `blob` contents",
                    ));
                };
                acp::ContentBlock::Resource(acp::EmbeddedResource::new(embedded))
            }
            "audio" => {
                return Err(RpcError::invalid_params(
                    "audio content is not supported by this agent",
                ));
            }
            other => {
                return Err(RpcError::invalid_params(format!(
                    "unsupported content block type: {other}"
                )));
            }
        };
        raw.push(block.clone());
        parsed.push(converted);
    }
    Ok((raw, parsed))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn config_option_renames_id_to_config_id() {
        let option = acp::SessionConfigOption::new(
            "model",
            "Model",
            acp::SessionConfigKind::Select(acp::SessionConfigSelect::new(
                "gpt-5",
                vec![acp::SessionConfigSelectOption::new("gpt-5", "gpt-5")],
            )),
        );
        let value = config_options_value(&[option]);
        let entry = &value[0];
        assert_eq!(entry["configId"], json!("model"));
        assert_eq!(entry["type"], json!("select"));
        assert_eq!(entry["currentValue"], json!("gpt-5"));
        assert!(entry.get("id").is_none());
    }

    #[test]
    fn command_gains_tagged_union_discriminators() {
        let command = acp::AvailableCommand::new("compact", "Compact the conversation").input(
            acp::AvailableCommandInput::Unstructured(acp::UnstructuredCommandInput::new(
                "optional hint",
            )),
        );
        let value = commands_value(&[command]);
        assert_eq!(value[0]["type"], json!("command"));
        assert_eq!(value[0]["input"]["type"], json!("text"));
        assert_eq!(value[0]["input"]["hint"], json!("optional hint"));
    }

    #[test]
    fn prompt_rejects_audio_and_unknown_blocks() {
        let audio = json!({"prompt":[{"type":"audio","data":"AAAA","mimeType":"audio/mp3"}]});
        let err = prompt_blocks(&audio).expect_err("audio must be rejected");
        assert_eq!(err.code, -32602);

        let unknown = json!({"prompt":[{"type":"video","data":"x"}]});
        let err = prompt_blocks(&unknown).expect_err("unknown block must be rejected");
        assert_eq!(err.code, -32602);
    }

    #[test]
    fn mcp_servers_require_type_and_absolute_command() {
        let relative = json!({"mcpServers":[{"type":"stdio","name":"fs","command":"mcp-fs"}]});
        let err = mcp_servers(&relative).expect_err("relative command must be rejected");
        assert_eq!(err.code, -32602);

        let sse = json!({"mcpServers":[{"type":"sse","name":"fs","url":"https://x"}]});
        let err = mcp_servers(&sse).expect_err("sse transport is removed in v2");
        assert_eq!(err.code, -32602);

        let no_type = json!({"mcpServers":[{"name":"fs","command":"/bin/mcp-fs"}]});
        let err = mcp_servers(&no_type).expect_err("missing type must be rejected");
        assert_eq!(err.code, -32602);

        let duplicate = json!({"mcpServers":[
            {"type":"stdio","name":"fs","command":"/bin/mcp-fs"},
            {"type":"stdio","name":"fs","command":"/bin/mcp-fs"}
        ]});
        let err = mcp_servers(&duplicate).expect_err("duplicate names must be rejected");
        assert_eq!(err.code, -32602);
    }
}
