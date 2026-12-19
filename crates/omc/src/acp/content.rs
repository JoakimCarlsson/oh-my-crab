//! What a client sends in `session/new`, `session/load` and `session/prompt`, turned into what crab's harness takes: a prompt with its files, and tool servers.

use std::path::PathBuf;

use omc_wire::{Reach, ToolServer};
use serde_json::Value;

use super::rpc::RpcError;

/// The words and attached files of a prompt.
#[derive(Debug, Default, PartialEq)]
pub(super) struct PromptText {
    /// What the model is asked: the text blocks, and the contents of embedded resources, one block after another.
    pub(super) text: String,
    /// The files the prompt links to by `file://` address, by path.
    pub(super) files: Vec<PathBuf>,
}

/// Turns the content blocks of a prompt into the words and files of a [`omc_wire::Command::Prompt`]: text blocks are kept as written, a link to a `file://` address becomes an attached file, any other link becomes a line naming it, and an embedded text resource becomes its address followed by its contents in a fence. Blocks are separated by a blank line.
///
/// # Errors
///
/// Fails when a block is not an object with a known `type`, lacks the fields its type needs, or is an image or audio block, which crab's prompts cannot hold.
pub(super) fn prompt_text(blocks: &[Value]) -> Result<PromptText, RpcError> {
    let mut parts = Vec::new();
    let mut prompt = PromptText::default();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => parts.push(field(block, "text")?.to_owned()),
            Some("resource_link") => {
                let uri = field(block, "uri")?;
                match file_path(uri) {
                    Some(path) => prompt.files.push(path),
                    None => {
                        let name = block.get("name").and_then(Value::as_str).unwrap_or(uri);
                        parts.push(format!("{name}: {uri}"));
                    }
                }
            }
            Some("resource") => {
                let resource = block
                    .get("resource")
                    .ok_or_else(|| RpcError::invalid_params("a resource block needs a resource"))?;
                let uri = field(resource, "uri")?;
                parts.push(match resource.get("text").and_then(Value::as_str) {
                    Some(text) => format!("{uri}:\n```\n{text}\n```"),
                    None => format!("{uri}: binary contents left out"),
                });
            }
            Some("image" | "audio") => {
                return Err(RpcError::invalid_params(
                    "crab takes no image or audio in a prompt",
                ));
            }
            _ => {
                return Err(RpcError::invalid_params(
                    "a content block needs a known type",
                ));
            }
        }
    }
    prompt.text = parts.join("\n\n");
    Ok(prompt)
}

/// The string member `name` of `object`.
///
/// # Errors
///
/// Fails when `object` has no string member of that name.
fn field<'a>(object: &'a Value, name: &str) -> Result<&'a str, RpcError> {
    object
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params(format!("{name} is missing or not a string")))
}

/// The path a `file://` address names, or nothing for any other address, a host other than `localhost`, or a path that is not absolute.
fn file_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path = if rest.starts_with('/') {
        rest
    } else {
        rest.strip_prefix("localhost")?
    };
    let path = percent_decode(path)?;
    path.starts_with('/').then(|| PathBuf::from(path))
}

/// `text` with each `%XX` replaced by the byte it stands for, or nothing when that is not UTF-8 or a `%` is not followed by two hexadecimal digits.
fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let digits = text.get(at + 1..at + 3)?;
            decoded.push(u8::from_str_radix(digits, 16).ok()?);
            at += 3;
        } else {
            decoded.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

/// Maps the `mcpServers` of a session request to the tool servers of an [`omc_wire::Opening`]: a server without a `type` is a program crab starts, one of type `http` is an address it connects to.
///
/// # Errors
///
/// Fails when a server lacks its name, its command or its address, has a list of variables or headers that is not made of name and value pairs, or is of a type crab does not speak, such as `sse`.
pub(super) fn tool_servers(servers: &[Value]) -> Result<Vec<ToolServer>, RpcError> {
    servers
        .iter()
        .map(|server| {
            let name = field(server, "name")?.to_owned();
            let reach = match server.get("type").and_then(Value::as_str) {
                None | Some("stdio") => Reach::Command {
                    program: field(server, "command")?.to_owned(),
                    args: strings(server.get("args"))?,
                    env: pairs(server.get("env"))?,
                },
                Some("http") => Reach::Http {
                    url: field(server, "url")?.to_owned(),
                    headers: pairs(server.get("headers"))?,
                },
                Some(other) => {
                    return Err(RpcError::invalid_params(format!(
                        "crab does not connect to MCP servers of type {other}"
                    )));
                }
            };
            Ok(ToolServer { name, reach })
        })
        .collect()
}

/// The strings of the array `value`, none when it is missing.
///
/// # Errors
///
/// Fails when `value` is present but is not an array of strings.
fn strings(value: Option<&Value>) -> Result<Vec<String>, RpcError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    value
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .ok_or_else(|| RpcError::invalid_params("args is an array of strings"))
}

/// The name and value pairs of the array `value` of `{ "name", "value" }` objects, none when it is missing.
///
/// # Errors
///
/// Fails when `value` is present but is not an array of such objects.
fn pairs(value: Option<&Value>) -> Result<Vec<(String, String)>, RpcError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    value
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .map(|item| {
                    Some((
                        item.get("name")?.as_str()?.to_owned(),
                        item.get("value")?.as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .ok_or_else(|| RpcError::invalid_params("env and headers are arrays of name and value"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Text blocks are joined, a `file://` link is attached, another link and an embedded text resource are put in the words.
    #[test]
    fn blocks_become_words_and_files() {
        let blocks = [
            json!({"type":"text","text":"Look at these."}),
            json!({"type":"resource_link","uri":"file:///work/a%20b.rs","name":"a b.rs"}),
            json!({"type":"resource_link","uri":"https://example.com/x","name":"x"}),
            json!({"type":"resource","resource":{"uri":"file:///work/c.rs","text":"fn c() {}"}}),
            json!({"type":"resource","resource":{"uri":"file:///work/d.bin","blob":"AAAA"}}),
        ];
        let prompt = prompt_text(&blocks).unwrap();
        assert_eq!(prompt.files, vec![PathBuf::from("/work/a b.rs")]);
        assert_eq!(
            prompt.text,
            "Look at these.\n\nx: https://example.com/x\n\nfile:///work/c.rs:\n```\nfn c() {}\n```\n\nfile:///work/d.bin: binary contents left out"
        );
    }

    /// Blocks crab cannot hold are refused as bad parameters, and a slash command passes through as written.
    #[test]
    fn unusable_blocks_are_refused() {
        for block in [
            json!({"type":"image","data":"","mimeType":"image/png"}),
            json!({"type":"audio","data":"","mimeType":"audio/wav"}),
            json!({"type":"nope"}),
            json!({"type":"text"}),
            json!("text"),
        ] {
            let error = prompt_text(&[block]).unwrap_err();
            assert_eq!(error.code, super::super::rpc::INVALID_PARAMS);
        }
        let slash = prompt_text(&[json!({"type":"text","text":"/compact"})]).unwrap();
        assert_eq!(slash.text, "/compact");
    }

    /// Addresses that are not local absolute files stay words.
    #[test]
    fn only_local_absolute_addresses_are_paths() {
        assert_eq!(file_path("file:///a/b"), Some(PathBuf::from("/a/b")));
        assert_eq!(file_path("file://localhost/a"), Some(PathBuf::from("/a")));
        assert_eq!(file_path("file://host/a"), None);
        assert_eq!(file_path("file:///a%zz"), None);
        assert_eq!(file_path("http://x/a"), None);
    }

    /// Program and HTTP servers map to tool servers, and anything else is refused.
    #[test]
    fn servers_map_to_tool_servers() {
        let servers = tool_servers(&[
            json!({"name":"fs","command":"mcp-fs","args":["--root","."],"env":[{"name":"LOG","value":"warn"}]}),
            json!({"type":"http","name":"web","url":"https://e.com/mcp","headers":[{"name":"Authorization","value":"Bearer x"}]}),
        ])
        .unwrap();
        assert_eq!(
            servers,
            vec![
                ToolServer {
                    name: "fs".to_owned(),
                    reach: Reach::Command {
                        program: "mcp-fs".to_owned(),
                        args: vec!["--root".to_owned(), ".".to_owned()],
                        env: vec![("LOG".to_owned(), "warn".to_owned())]
                    }
                },
                ToolServer {
                    name: "web".to_owned(),
                    reach: Reach::Http {
                        url: "https://e.com/mcp".to_owned(),
                        headers: vec![("Authorization".to_owned(), "Bearer x".to_owned())]
                    }
                }
            ]
        );
        assert!(tool_servers(&[json!({"type":"sse","name":"o","url":"https://e.com"})]).is_err());
        assert!(tool_servers(&[json!({"name":"fs"})]).is_err());
        assert!(tool_servers(&[json!({"name":"fs","command":"x","env":[1]})]).is_err());
    }
}
