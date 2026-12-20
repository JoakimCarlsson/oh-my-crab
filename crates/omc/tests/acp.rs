//! `crab acp` speaks the Agent Client Protocol on standard input and output and ends with its input.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// How long the process may take to answer or to end.
const DEADLINE: Duration = Duration::from_secs(20);

/// Starts `crab acp` with `arguments` after it and its standard streams piped, with its data, configuration and cache folders of its own under the workspace's `build/tests`, so that it reads and writes nothing of the user's.
fn start_with(arguments: &[&str]) -> std::process::Child {
    let folder = |name: &str| {
        format!(
            "{}/../../build/tests/omc/acp-{name}",
            env!("CARGO_MANIFEST_DIR")
        )
    };
    Command::new(env!("CARGO_BIN_EXE_crab"))
        .arg("acp")
        .args(arguments)
        .env("OMC_MODELS_REFRESH", "0")
        .env("XDG_DATA_HOME", folder("data"))
        .env("XDG_CONFIG_HOME", folder("config"))
        .env("XDG_CACHE_HOME", folder("cache"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// Starts `crab acp` with no arguments.
fn start() -> std::process::Child {
    start_with(&[])
}
/// Reads the next line `reader` gives as JSON.
fn next(reader: &mut impl BufRead) -> Value {
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap_or_else(|error| panic!("not JSON: {line:?}: {error}"))
}

/// Initializing is answered with crab's capabilities, an unknown method, a line that is not JSON and a message that is not a request are refused with the right codes, and closing standard input ends the process with status 0.
#[test]
fn initialize_errors_and_end_of_input() {
    let mut child = start();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());

    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}})
    )
    .unwrap();
    let initialized = next(&mut output);
    assert_eq!(initialized["id"], 1);
    assert_eq!(initialized["result"]["protocolVersion"], 1);
    assert_eq!(initialized["result"]["agentInfo"]["name"], "crab");
    assert_eq!(initialized["result"]["authMethods"], json!([]));
    assert_eq!(
        initialized["result"]["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
        true
    );
    let capabilities = &initialized["result"]["agentCapabilities"];
    assert_eq!(capabilities["loadSession"], true);
    assert_eq!(capabilities["promptCapabilities"]["image"], true);
    assert_eq!(capabilities["promptCapabilities"]["audio"], true);
    assert_eq!(capabilities["mcpCapabilities"]["http"], true);
    assert_eq!(capabilities["mcpCapabilities"]["sse"], true);
    assert_eq!(
        capabilities["sessionCapabilities"],
        json!({"list": {}, "resume": {}, "close": {}, "delete": {},
            "options": {}, "title": {}, "additionalDirectories": {}, "systemPrompt": {}})
    );

    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":"x","method":"nope/nothing"})
    )
    .unwrap();
    let unknown = next(&mut output);
    assert_eq!(unknown["id"], "x");
    assert_eq!(unknown["error"]["code"], -32601);

    writeln!(input, "{{not json").unwrap();
    let malformed = next(&mut output);
    assert_eq!(malformed["id"], Value::Null);
    assert_eq!(malformed["error"]["code"], -32700);

    writeln!(input, "[1]").unwrap();
    assert_eq!(next(&mut output)["error"]["code"], -32600);

    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"relative"}})
    )
    .unwrap();
    let relative = next(&mut output);
    assert_eq!(relative["id"], 2);
    assert_eq!(relative["error"]["code"], -32602);

    let scratch = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../build/tests/omc/acp-no-sessions");
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":3,"method":"session/list","params":{"cwd":scratch}})
    )
    .unwrap();
    let listed = next(&mut output);
    assert_eq!(listed["id"], 3);
    assert_eq!(listed["result"], json!({"sessions": []}));

    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":4,"method":"session/list","params":{"cwd":"relative"}})
    )
    .unwrap();
    assert_eq!(next(&mut output)["error"]["code"], -32602);

    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":5,"method":"session/close","params":{"sessionId":"none"}})
    )
    .unwrap();
    assert_eq!(next(&mut output)["error"]["code"], -32602);

    drop(input);
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > DEADLINE {
            child.kill().unwrap();
            panic!("crab acp was still running {DEADLINE:?} after its input ended");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success());
}

/// Sends the request `method` as request `id` and reads the answer to it.
fn ask(
    input: &mut impl Write,
    output: &mut impl BufRead,
    id: u64,
    method: &str,
    params: Value,
) -> Value {
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
    )
    .unwrap();
    let answer = next(output);
    assert_eq!(answer["id"], id);
    answer
}

/// A client that runs terminals and takes URL elicitations is offered the sign-in methods of the provider `crab acp` was started with, as the protocol shapes them; `session/options` answers what a session would offer without any existing, a title and a session that does not exist are refused as the protocol says, setups that cannot be used are refused before anything opens, and no sign-in is attempted.
#[test]
fn options_and_authentication_methods_are_offered() {
    let mut child = start_with(&["--provider", "claude"]);
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());

    let capable = json!({"protocolVersion":1,"clientCapabilities":{
        "auth":{"terminal":true},"elicitation":{"url":{}}}});
    let initialized = ask(&mut input, &mut output, 1, "initialize", capable);
    let methods = initialized["result"]["authMethods"].as_array().unwrap();
    assert_eq!(methods.len(), 2);
    assert_eq!(
        methods[0],
        json!({"id":"login-claude","name":"Sign in to Claude in a terminal",
            "description":"Runs `crab login claude` in the terminal.",
            "type":"terminal","args":["login","claude"]})
    );
    assert_eq!(methods[1]["id"], "signin-claude");
    assert!(methods[1].get("type").is_none());

    let cwd = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../build/tests/omc/acp-no-sessions"
    );
    let options = ask(
        &mut input,
        &mut output,
        2,
        "session/options",
        json!({"cwd": cwd}),
    );
    let configured = options["result"]["configOptions"].as_array().unwrap();
    assert!(configured.iter().any(|option| option["id"] == "model"));
    assert!(configured.iter().any(|option| option["id"] == "mode"));
    assert_eq!(options["result"]["modes"]["currentModeId"], "default");
    assert!(options["result"].get("models").is_none());
    let listed = ask(
        &mut input,
        &mut output,
        3,
        "session/list",
        json!({"cwd": cwd}),
    );
    assert_eq!(listed["result"], json!({"sessions": []}));

    let refused = |code: i64, answer: &Value| assert_eq!(answer["error"]["code"], code);
    let missing = ask(
        &mut input,
        &mut output,
        4,
        "session/options",
        json!({"cwd": cwd, "sessionId": "never-saved"}),
    );
    refused(-32002, &missing);
    let titled = ask(
        &mut input,
        &mut output,
        5,
        "session/set_title",
        json!({"sessionId": "never-saved", "title": "x"}),
    );
    refused(-32002, &titled);
    let blank = ask(
        &mut input,
        &mut output,
        6,
        "session/set_title",
        json!({"sessionId": "never-saved", "title": "  "}),
    );
    refused(-32602, &blank);
    let terminal = ask(
        &mut input,
        &mut output,
        7,
        "authenticate",
        json!({"methodId": "login-claude"}),
    );
    refused(-32602, &terminal);
    let relative = ask(
        &mut input,
        &mut output,
        8,
        "session/new",
        json!({"cwd": cwd, "mcpServers": [], "additionalDirectories": ["relative"]}),
    );
    refused(-32602, &relative);
    let prompt = ask(
        &mut input,
        &mut output,
        9,
        "session/new",
        json!({"cwd": cwd, "mcpServers": [],
            "systemPrompt": {"mode": "override", "content": [{"type":"text","text":"x"}]}}),
    );
    refused(-32602, &prompt);
    drop(input);
    assert!(child.wait().unwrap().success());
}

/// A client that can run neither terminals nor URL elicitations is offered no authentication methods.
#[test]
fn a_client_that_cannot_sign_in_is_offered_nothing() {
    let mut child = start_with(&["--provider", "claude"]);
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let plain = json!({"protocolVersion":1,"clientCapabilities":{}});
    let initialized = ask(&mut input, &mut output, 1, "initialize", plain);
    assert_eq!(initialized["result"]["authMethods"], json!([]));
    drop(input);
    assert!(child.wait().unwrap().success());
}
