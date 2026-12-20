//! What a client sends in `session/new`, `session/load` and `session/prompt`, turned into what crab's harness takes: a prompt with its files, and tool servers.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;

use omc_wire::{Reach, ToolServer};
use serde_json::Value;

use super::rpc::RpcError;

/// The image types crab shows to a model, with the extension a file of each is saved under.
const IMAGE_TYPES: [(&str, &str); 4] = [
    ("image/png", "png"),
    ("image/jpeg", "jpg"),
    ("image/gif", "gif"),
    ("image/webp", "webp"),
];

/// The MIME types clients name audio formats by besides the ones `omc_tools::AUDIO_FORMATS` lists, each with the one it stands for.
const AUDIO_ALIASES: [(&str, &str); 3] = [
    ("audio/x-wav", "audio/wav"),
    ("audio/wave", "audio/wav"),
    ("audio/mp3", "audio/mpeg"),
];

/// Makes the names of the files images and audio are saved under differ from one another.
static ATTACHMENTS: AtomicU64 = AtomicU64::new(0);

/// The words and attached files of a prompt.
#[derive(Debug, Default, PartialEq)]
pub(super) struct PromptText {
    /// What the model is asked: the text blocks, and the contents of embedded resources, one block after another.
    pub(super) text: String,
    /// The files the prompt links to by `file://` address, and the images and audio it carries, by path.
    pub(super) files: Vec<PathBuf>,
}

/// Turns the content blocks of a prompt into the words and files of a [`omc_wire::Command::Prompt`]: text blocks are kept as written, a link to a `file://` address becomes an attached file, any other link becomes a line naming it, an embedded text resource becomes its address followed by its contents in a fence, and an image or audio block becomes an attached file, saved in `attachments` when it comes as data. Blocks are separated by a blank line.
///
/// # Errors
///
/// Fails when a block is not an object with a known `type`, lacks the fields its type needs, or is an image or audio block that [`attachment`] refuses.
pub(super) fn prompt_text(
    blocks: &[Value],
    attachments: Option<&Path>,
) -> Result<PromptText, RpcError> {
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
            Some("image") => prompt
                .files
                .push(attachment(block, attachments, Media::Image)?),
            Some("audio") => prompt
                .files
                .push(attachment(block, attachments, Media::Audio)?),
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

/// The file a block of `media` stands for: for an image that carries no data, the local file its `uri` names; otherwise what its data holds, saved in `attachments` after crab's own check that it is something a model can be given, which is the one `omc_tools::attached_image` or `omc_tools::attached_audio` makes of a file. There is no `attachments` folder when the user has no cache folder.
///
/// # Errors
///
/// Fails when the block has neither data nor, for an image, the address of a local file, its `mimeType` is not one crab takes, the data is not base64, is not such an image or audio or is too large, there is no folder to save it in, or the file cannot be written.
fn attachment(
    block: &Value,
    attachments: Option<&Path>,
    media: Media,
) -> Result<PathBuf, RpcError> {
    let data = block
        .get("data")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if data.is_empty() {
        let local = field(block, "uri").ok().and_then(file_path);
        return match (media, local) {
            (Media::Image, Some(path)) => Ok(path),
            (Media::Image, None) => Err(RpcError::invalid_params(
                "an image block needs data or the uri of a local file",
            )),
            (Media::Audio, _) => Err(RpcError::invalid_params("an audio block needs data")),
        };
    }
    let mime = field(block, "mimeType")?;
    let extension = media.extension(mime)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.trim())
        .map_err(|error| {
            RpcError::invalid_params(format!("the {} data is not base64: {error}", media.name()))
        })?;
    let attachments = attachments.ok_or_else(|| {
        RpcError::internal(format!(
            "crab has no cache folder to keep the {} in",
            media.name()
        ))
    })?;
    std::fs::create_dir_all(attachments).map_err(|error| media.not_kept(&error))?;
    let number = ATTACHMENTS.fetch_add(1, Ordering::Relaxed);
    let path = attachments.join(format!("{}-{number}.{extension}", media.name()));
    std::fs::write(&path, &bytes).map_err(|error| media.not_kept(&error))?;
    match media.check(&path) {
        Some(Ok(())) => Ok(path),
        refused => {
            let _ = std::fs::remove_file(&path);
            Err(RpcError::invalid_params(match refused {
                Some(Err(reason)) => reason,
                _ => format!("the data is not {mime} {}", media.name()),
            }))
        }
    }
}

/// The kinds of media a prompt can carry as a file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Media {
    /// A picture.
    Image,
    /// A sound.
    Audio,
}

impl Media {
    /// What blocks of this kind are called, in messages and in the names of the files they are saved under.
    fn name(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Audio => "audio",
        }
    }

    /// The extension a file of the MIME type `mime` is saved under.
    ///
    /// # Errors
    ///
    /// Fails with invalid parameters when crab cannot give a model media of that type: images of the types of [`IMAGE_TYPES`], and audio of the formats `omc_tools::AUDIO_FORMATS` lists, which a client may also name by the aliases of [`AUDIO_ALIASES`].
    fn extension(self, mime: &str) -> Result<&'static str, RpcError> {
        let found = match self {
            Self::Image => IMAGE_TYPES
                .iter()
                .find(|(known, _)| *known == mime)
                .map(|(_, extension)| *extension),
            Self::Audio => {
                let mime = mime
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_lowercase();
                let canonical = AUDIO_ALIASES
                    .iter()
                    .find(|(alias, _)| *alias == mime)
                    .map_or(mime.as_str(), |(_, canonical)| *canonical);
                omc_tools::AUDIO_FORMATS
                    .iter()
                    .find(|format| format.media_type == canonical)
                    .map(|format| format.extension)
            }
        };
        found.ok_or_else(|| RpcError::invalid_params(self.refusal(mime)))
    }

    /// What is said of a MIME type `mime` that crab cannot give a model.
    fn refusal(self, mime: &str) -> String {
        match self {
            Self::Image => format!("crab shows png, jpeg, gif and webp images, not {mime}"),
            Self::Audio => {
                let formats: Vec<&str> = omc_tools::AUDIO_FORMATS
                    .iter()
                    .map(|format| format.extension)
                    .collect();
                format!("crab takes {} audio, not {mime}", formats.join(" and "))
            }
        }
    }

    /// Checks the file at `path` as crab checks what a prompt attaches: nothing when it is not a file of this kind, otherwise whether it can be given to a model.
    fn check(self, path: &Path) -> Option<Result<(), String>> {
        match self {
            Self::Image => omc_tools::attached_image(path).map(|loaded| loaded.map(|_| ())),
            Self::Audio => omc_tools::attached_audio(path).map(|loaded| loaded.map(|_| ())),
        }
    }

    /// The error for a file of this kind that could not be saved, because of `error`.
    fn not_kept(self, error: &std::io::Error) -> RpcError {
        RpcError::internal(format!("cannot keep the {}: {error}", self.name()))
    }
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

/// Maps the `mcpServers` of a session request to the tool servers of an [`omc_wire::Opening`]: a server without a `type` is a program crab starts, one of type `http` is an address it connects to, and one of type `sse` an address it connects to over the older event stream transport.
///
/// # Errors
///
/// Fails when a server lacks its name, its command or its address, has a list of variables or headers that is not made of name and value pairs, or is of a type crab does not speak.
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
                Some("sse") => Reach::Sse {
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

/// The additional workspace roots of a session setup request: the absolute paths in its `additionalDirectories`, none when it has none.
///
/// # Errors
///
/// Fails with invalid parameters when the value is not an array of strings, a path is not absolute, or names a folder that does not exist, which crab cannot give the agent.
pub(super) fn additional_directories(value: Option<&Value>) -> Result<Vec<PathBuf>, RpcError> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let paths = value
        .as_array()
        .and_then(|items| items.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
        .ok_or_else(|| RpcError::invalid_params("additionalDirectories is an array of paths"))?;
    paths
        .into_iter()
        .map(|path| {
            let path = PathBuf::from(path);
            if !path.is_absolute() {
                return Err(RpcError::invalid_params(format!(
                    "{} is not an absolute path",
                    path.display()
                )));
            }
            if !path.is_dir() {
                return Err(RpcError::invalid_params(format!(
                    "{} is not a folder that exists",
                    path.display()
                )));
            }
            Ok(path)
        })
        .collect()
}

/// The system prompt of a session setup request as the text to append to crab's own: the text blocks of its `content` joined by a blank line.
///
/// # Errors
///
/// Fails with invalid parameters when the value is not an object with a `mode` and a non-empty `content`, the mode is not `append`, which is the only one crab supports (`override` would replace crab's own instructions, which the agent's tools and rules depend on), a block is not text, or the text is blank.
pub(super) fn system_prompt(value: Option<&Value>) -> Result<Option<String>, RpcError> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    match value.get("mode").and_then(Value::as_str) {
        Some("append") => {}
        Some(other) => {
            return Err(RpcError::invalid_params(format!(
                "crab supports the system prompt mode append, not {other}"
            )));
        }
        None => return Err(RpcError::invalid_params("a system prompt needs a mode")),
    }
    let blocks = value
        .get("content")
        .and_then(Value::as_array)
        .filter(|blocks| !blocks.is_empty())
        .ok_or_else(|| RpcError::invalid_params("a system prompt needs content blocks"))?;
    let mut parts = Vec::new();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) != Some("text") {
            return Err(RpcError::invalid_params(
                "a system prompt takes text blocks only",
            ));
        }
        parts.push(field(block, "text")?);
    }
    let text = parts.join("\n\n");
    if text.trim().is_empty() {
        return Err(RpcError::invalid_params("the system prompt is blank"));
    }
    Ok(Some(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A one pixel png.
    const ONE_PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

    /// A folder for a test's files under the workspace's `build/tests`, named `name`.
    fn scratch(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../build/tests/omc-acp")
            .join(name)
    }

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
        let prompt = prompt_text(&blocks, Some(&scratch("words"))).unwrap();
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
            json!({"type":"image","data":"AAAA","mimeType":"image/bmp"}),
            json!({"type":"image","data":"***","mimeType":"image/png"}),
            json!({"type":"image","data":"AAAA","mimeType":"image/png"}),
            json!({"type":"image","data":"","mimeType":"image/png","uri":"https://e.com/a.png"}),
            json!({"type":"nope"}),
            json!({"type":"text"}),
            json!("text"),
        ] {
            let error = prompt_text(&[block], Some(&scratch("refused"))).unwrap_err();
            assert_eq!(error.code, super::super::rpc::INVALID_PARAMS);
        }
        let slash = prompt_text(
            &[json!({"type":"text","text":"/compact"})],
            Some(&scratch("refused")),
        )
        .unwrap();
        assert_eq!(slash.text, "/compact");
        let _ = std::fs::remove_dir_all(scratch("refused"));
    }

    /// An image that comes as data is saved in the folder given and attached as a file there, one that names a local file is attached as it is, and a refused one leaves nothing behind.
    #[test]
    fn images_become_attached_files() {
        let folder = scratch("images");
        let _ = std::fs::remove_dir_all(&folder);
        let blocks = [
            json!({"type":"text","text":"What colour?"}),
            json!({"type":"image","data":ONE_PIXEL,"mimeType":"image/png"}),
            json!({"type":"image","data":"","mimeType":"image/png","uri":"file:///work/a.png"}),
        ];
        let prompt = prompt_text(&blocks, Some(&folder)).unwrap();
        assert_eq!(prompt.text, "What colour?");
        assert_eq!(prompt.files.len(), 2);
        assert!(prompt.files[0].starts_with(&folder));
        assert_eq!(prompt.files[0].extension().unwrap(), "png");
        assert!(prompt.files[0].is_file());
        assert_eq!(prompt.files[1], PathBuf::from("/work/a.png"));
        let refused = json!({"type":"image","data":"AAAA","mimeType":"image/png"});
        assert!(prompt_text(&[refused], Some(&folder)).is_err());
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// Audio that comes as data is saved with the extension of its format, whatever alias the client names the format by, and attached; formats crab does not take, data that is not that audio and block without data are refused, leaving nothing behind.
    #[test]
    fn audio_becomes_attached_files() {
        let folder = scratch("audio");
        let _ = std::fs::remove_dir_all(&folder);
        let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let wav = encode(b"RIFF\x24\x00\x00\x00WAVEfmt ");
        let mp3 = encode(b"ID3\x03\x00\x00\x00\x00\x00\x00");
        let block = |data: &str, mime: &str| json!({"type":"audio","data":data,"mimeType":mime});
        for (mime, data, extension) in [
            ("audio/wav", &wav, "wav"),
            ("audio/x-wav", &wav, "wav"),
            ("audio/wave", &wav, "wav"),
            ("audio/mpeg", &mp3, "mp3"),
            ("audio/mp3", &mp3, "mp3"),
            ("Audio/MPEG; codecs=mp3", &mp3, "mp3"),
        ] {
            let prompt = prompt_text(&[block(data, mime)], Some(&folder)).unwrap();
            assert_eq!(prompt.files.len(), 1, "{mime}");
            assert!(prompt.files[0].starts_with(&folder));
            assert_eq!(prompt.files[0].extension().unwrap(), extension, "{mime}");
            assert!(prompt.files[0].is_file());
        }
        let saved = std::fs::read_dir(&folder).unwrap().count();
        assert_eq!(saved, 6);
        for refused in [
            block(&wav, "audio/ogg"),
            block(&mp3, "audio/wav"),
            block("***", "audio/wav"),
            block("", "audio/wav"),
            json!({"type":"audio","data":wav}),
        ] {
            let error = prompt_text(&[refused], Some(&folder)).unwrap_err();
            assert_eq!(error.code, super::super::rpc::INVALID_PARAMS);
        }
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), saved);
        let error = prompt_text(&[block(&wav, "audio/ogg")], Some(&folder)).unwrap_err();
        assert_eq!(error.message, "crab takes wav and mp3 audio, not audio/ogg");
        let _ = std::fs::remove_dir_all(&folder);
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

    /// Program, HTTP and SSE servers map to tool servers, and anything else is refused.
    #[test]
    fn servers_map_to_tool_servers() {
        let servers = tool_servers(&[
            json!({"name":"fs","command":"mcp-fs","args":["--root","."],"env":[{"name":"LOG","value":"warn"}]}),
            json!({"type":"http","name":"web","url":"https://e.com/mcp","headers":[{"name":"Authorization","value":"Bearer x"}]}),
            json!({"type":"sse","name":"old","url":"https://e.com/sse","headers":[]}),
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
                },
                ToolServer {
                    name: "old".to_owned(),
                    reach: Reach::Sse {
                        url: "https://e.com/sse".to_owned(),
                        headers: Vec::new()
                    }
                }
            ]
        );
        assert!(tool_servers(&[json!({"type":"nope","name":"o","url":"https://e.com"})]).is_err());
        assert!(tool_servers(&[json!({"name":"fs"})]).is_err());
        assert!(tool_servers(&[json!({"name":"fs","command":"x","env":[1]})]).is_err());
    }

    /// Additional directories are absolute paths of folders that exist; anything else is refused as bad parameters, and none is none.
    #[test]
    fn additional_directories_are_checked() {
        let folder = scratch("directories");
        std::fs::create_dir_all(&folder).unwrap();
        let given = json!([folder]);
        assert_eq!(
            additional_directories(Some(&given)).unwrap(),
            vec![folder.clone()]
        );
        assert!(additional_directories(None).unwrap().is_empty());
        assert!(
            additional_directories(Some(&Value::Null))
                .unwrap()
                .is_empty()
        );
        for bad in [
            json!("/tmp"),
            json!([3]),
            json!(["relative/path"]),
            json!([folder.join("missing")]),
        ] {
            let error = additional_directories(Some(&bad)).unwrap_err();
            assert_eq!(error.code, super::super::rpc::INVALID_PARAMS, "{bad}");
        }
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// A system prompt is its text blocks joined, in append mode only, and is refused when it has another mode, no mode, no blocks, a block that is not text or only blank text.
    #[test]
    fn system_prompts_are_appended_text() {
        let text = |text: &str| json!({"type":"text","text":text});
        let given = json!({"mode":"append","content":[text("Be brief."), text("Say hi.")]});
        assert_eq!(
            system_prompt(Some(&given)).unwrap().as_deref(),
            Some("Be brief.\n\nSay hi.")
        );
        assert_eq!(system_prompt(None).unwrap(), None);
        assert_eq!(system_prompt(Some(&Value::Null)).unwrap(), None);
        for bad in [
            json!({"mode":"override","content":[text("x")]}),
            json!({"mode":"_mine","content":[text("x")]}),
            json!({"content":[text("x")]}),
            json!({"mode":"append","content":[]}),
            json!({"mode":"append"}),
            json!({"mode":"append","content":[{"type":"image","data":"","mimeType":"image/png"}]}),
            json!({"mode":"append","content":[text("  ")]}),
            json!("Be brief."),
        ] {
            let error = system_prompt(Some(&bad)).unwrap_err();
            assert_eq!(error.code, super::super::rpc::INVALID_PARAMS, "{bad}");
        }
    }
}
