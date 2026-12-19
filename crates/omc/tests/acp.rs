//! `crab acp` speaks the Agent Client Protocol on standard input and output and ends with its input.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// How long the process may take to answer or to end.
const DEADLINE: Duration = Duration::from_secs(20);

/// Starts `crab acp` with its standard streams piped.
fn start() -> std::process::Child {
    Command::new(env!("CARGO_BIN_EXE_crab"))
        .arg("acp")
        .env("OMC_MODELS_REFRESH", "0")
        .env(
            "XDG_DATA_HOME",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../build/tests/omc/acp-data"
            ),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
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
        json!({"list": {}, "resume": {}, "close": {}, "delete": {}})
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
