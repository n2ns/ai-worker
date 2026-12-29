//! Reading and writing `mcp.json`, shared with the JSON import in the tools page.

use crate::{ToolServer, is_address, without_mark};
use nexus_language::tr;
use serde_json::{Map, Value};
use std::{collections::BTreeMap, fs, io::ErrorKind, path::Path};

/// How `mcp.json` is laid out on disk so unknown top-level fields and wrapper key survive saves.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct McpLayout {
    /// One of [`WRAPPERS`], or `None` when servers sit directly at the top level.
    pub(crate) wrapper: Option<String>,
    /// Unknown top-level fields (such as `$schema` or `inputs`), preserved on save.
    pub(crate) extra: Map<String, Value>,
}

impl Default for McpLayout {
    fn default() -> Self {
        Self {
            wrapper: Some("mcpServers".into()),
            extra: Map::new(),
        }
    }
}

/// The keys that can hold all servers.
const WRAPPERS: [&str; 2] = ["mcpServers", "servers"];

#[derive(Default)]
pub(crate) struct McpDoc {
    pub(crate) servers: BTreeMap<String, ToolServer>,
    pub(crate) layout: McpLayout,
}

impl McpDoc {
    pub(crate) fn to_value(&self) -> Result<Value, serde_json::Error> {
        let mut root = self.layout.extra.clone();
        match &self.layout.wrapper {
            Some(key) => {
                root.insert(key.clone(), serde_json::to_value(&self.servers)?);
            }
            // The parser rejects a bare `{}`, and takes a server with the name of a wrapper for one.
            None if self.servers.is_empty()
                || WRAPPERS.iter().any(|key| self.servers.contains_key(*key)) =>
            {
                root.insert(WRAPPERS[0].into(), serde_json::to_value(&self.servers)?);
            }
            None => {
                for (name, server) in &self.servers {
                    root.insert(name.clone(), serde_json::to_value(server)?);
                }
            }
        }
        Ok(Value::Object(root))
    }
}

/// An error from reading or parsing `mcp.json`. `log` never quotes file content (which can hold
/// secrets); `user` is for the window only.
#[derive(Debug)]
pub(crate) struct ParseError {
    pub(crate) user: String,
    pub(crate) log: String,
}

/// Read `mcp.json`. Returns `Ok(None)` when the file does not exist yet.
pub(crate) fn read(path: &Path) -> Result<Option<McpDoc>, ParseError> {
    let text = match fs::read_to_string(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            let kind = error.kind();
            return Err(ParseError {
                user: error.to_string(),
                log: format!("I/O error ({kind:?})"),
            });
        }
        Ok(text) => text,
    };
    parse(&text, true).map(Some)
}

/// Parse MCP servers from pasted JSON text (shared with `mcp.json`).
pub fn parse_mcp_servers(text: &str) -> Result<BTreeMap<String, ToolServer>, String> {
    parse(text, false)
        .map(|doc| doc.servers)
        .map_err(|err| err.user)
}

fn parse(text: &str, in_file: bool) -> Result<McpDoc, ParseError> {
    let wrong = || ParseError {
        user: tr!(
            "无法读取 MCP 服务配置，请检查服务名称和配置格式。",
            "Couldn’t read the MCP servers. Check the server names and settings."
        ),
        log: "not a valid MCP configuration object".into(),
    };
    let all: Value = serde_json::from_str(without_mark(text)).map_err(|error| {
        let (line, column) = (error.line(), error.column());
        ParseError {
            user: tr!(
                "JSON 格式有误（第 {line} 行第 {column} 列），请检查括号、引号和逗号。",
                "Invalid JSON (line {line}, column {column}). Check brackets, quotes and commas."
            ),
            log: format!("JSON syntax error at line {line}, column {column}"),
        }
    })?;
    let Value::Object(mut root) = all else {
        return Err(wrong());
    };
    let wrapper = WRAPPERS.into_iter().find(|key| root.contains_key(*key));
    let (servers_val, layout) = match wrapper {
        Some(key) => {
            let val = root.remove(key).unwrap();
            (
                val,
                McpLayout {
                    wrapper: Some(key.into()),
                    extra: root,
                },
            )
        }
        None => (
            Value::Object(root),
            McpLayout {
                wrapper: None,
                extra: Map::new(),
            },
        ),
    };
    let Value::Object(entries) = servers_val else {
        return Err(wrong());
    };
    if entries.is_empty() && !(in_file && layout.wrapper.is_some()) {
        return Err(wrong());
    }
    let mut servers = BTreeMap::new();
    for (raw_name, value) in entries {
        if !value.is_object() {
            return Err(ParseError {
                user: wrong().user,
                log: format!("server entry {raw_name:?} is not a JSON object"),
            });
        }
        let mut server: ToolServer = serde_json::from_value(value).map_err(|_| ParseError {
            user: wrong().user,
            log: format!("server entry {raw_name:?} has invalid field types"),
        })?;
        // Normalize compatibility aliases and drop them from `extra` so saves stay consistent.
        for alias in ["serverUrl", "httpUrl"] {
            if let Some(val) = server.extra.remove(alias)
                && server.url.is_empty()
                && let Some(addr) = val.as_str()
            {
                server.url = addr.into();
            }
        }
        if let Some(Value::Bool(disabled)) = server.extra.remove("disabled")
            && disabled
        {
            server.enabled = false;
        }
        server.tidy();
        validate_server(&raw_name, &server)?;
        // In the file, one wrong address must not take the other servers along.
        if !in_file && server.command.is_empty() && !is_address(&server.url) {
            return Err(without_address(&raw_name));
        }
        let name = raw_name.trim();
        if name.is_empty() || servers.insert(name.into(), server).is_some() {
            return Err(ParseError {
                user: tr!(
                    "请为每个服务填写不重复的服务名称。",
                    "Enter a unique name for each server."
                ),
                log: "empty or duplicate server name".into(),
            });
        }
    }
    Ok(McpDoc { servers, layout })
}

fn validate_server(raw_name: &str, server: &ToolServer) -> Result<(), ParseError> {
    if !server.command.is_empty() && !server.url.is_empty() {
        return Err(ParseError {
            user: tr!(
                "请为 {raw_name} 只填写启动命令或服务地址中的一项。",
                "Enter only a command or a server URL for {raw_name}."
            ),
            log: format!("server {raw_name:?} has both command and url"),
        });
    }
    let web = ["http://", "https://"];
    if server.command.is_empty() && !web.iter().any(|scheme| server.url.starts_with(scheme)) {
        return Err(without_address(raw_name));
    }
    Ok(())
}

fn without_address(raw_name: &str) -> ParseError {
    ParseError {
        user: tr!(
            "请为 {raw_name} 填写启动命令或有效的 HTTP(S) 地址。",
            "Enter a command or a valid HTTP(S) URL for {raw_name}."
        ),
        log: format!("server {raw_name:?} has neither command nor valid url"),
    }
}
