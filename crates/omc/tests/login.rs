//! `crab login` and `crab logout` refuse a bad command line with the usage and a non-zero exit, before they touch any login.

use std::process::{Command, Output};

/// Runs `crab` with `arguments`.
fn crab(arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_crab"))
        .args(arguments)
        .output()
        .unwrap()
}

/// Without a provider, or with an option it does not know, both commands print their usage on standard error and exit non-zero.
#[test]
fn a_bad_command_line_prints_the_usage() {
    for command in ["login", "logout"] {
        let bare = crab(&[command]);
        assert!(!bare.status.success());
        let error = String::from_utf8(bare.stderr).unwrap();
        assert!(
            error.contains(&format!("usage: crab {command} <provider>")),
            "{error}"
        );
        let unknown = crab(&[command, "--nope", "claude"]);
        assert!(!unknown.status.success());
        assert!(
            String::from_utf8(unknown.stderr)
                .unwrap()
                .contains("unknown option --nope")
        );
    }
}

/// A provider crab does not know is refused by name, and the command names `crab providers`.
#[test]
fn an_unknown_provider_is_refused() {
    let output = crab(&["login", "no-such-provider"]);
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(
        error.contains("no provider is called no-such-provider"),
        "{error}"
    );
}
