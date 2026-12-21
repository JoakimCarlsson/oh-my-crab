//! Prints the tool-call and cost statistics of one or more span files: `trace_stats [--json]
//! [--compare] [--simulate-ceiling <tokens|sweep>] <file.jsonl>...`. With `--compare` and two or
//! more files the headline figures are shown side by side, the first file as the baseline. With
//! `--simulate-ceiling` every conversation is also replayed under a context ceiling of that many
//! tokens (`150k` and `1m` are read), or under each of 100k, 150k, 200k, 300k and 400k for
//! `sweep`: a model of what the cost would have been, not a measurement.

use std::process::ExitCode;

use omc_trace::simulate::parse_ceilings;
use omc_trace::stats::{Stats, from_paths, render, render_compare, simulate_paths};

/// Reads the statistics of `paths`, replaying them under `ceilings` when there are any.
fn read_stats(paths: &[&str], ceilings: &[u64]) -> std::io::Result<Stats> {
    if ceilings.is_empty() {
        from_paths(paths)
    } else {
        simulate_paths(paths, ceilings)
    }
}

/// Runs the tool; returns a failure code with a message on standard error when an argument or a
/// file is wrong.
fn main() -> ExitCode {
    let mut json = false;
    let mut compare = false;
    let mut ceilings: Vec<u64> = Vec::new();
    let mut paths: Vec<String> = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => json = true,
            "--compare" => compare = true,
            "--simulate-ceiling" => {
                let Some(value) = args.next() else {
                    eprintln!("--simulate-ceiling needs a number of tokens or `sweep`");
                    return ExitCode::FAILURE;
                };
                match parse_ceilings(&value) {
                    Some(parsed) => ceilings = parsed,
                    None => {
                        eprintln!("--simulate-ceiling {value}: not a number of tokens or `sweep`");
                        return ExitCode::FAILURE;
                    }
                }
            }
            _ => paths.push(arg),
        }
    }
    if paths.is_empty() {
        eprintln!(
            "usage: trace_stats [--json] [--compare] [--simulate-ceiling <tokens|sweep>] <file.jsonl>..."
        );
        return ExitCode::FAILURE;
    }
    if compare {
        let mut all: Vec<Stats> = Vec::new();
        for path in &paths {
            match read_stats(&[path.as_str()], &ceilings) {
                Ok(stats) => all.push(stats),
                Err(error) => {
                    eprintln!("{path}: {error}");
                    return ExitCode::FAILURE;
                }
            }
        }
        if json {
            println!("{}", serde_json::to_string_pretty(&all).unwrap_or_default());
        } else {
            let named: Vec<(&str, &Stats)> = paths.iter().map(String::as_str).zip(&all).collect();
            print!("{}", render_compare(&named));
        }
        return ExitCode::SUCCESS;
    }
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    match read_stats(&refs, &ceilings) {
        Ok(stats) if json => println!(
            "{}",
            serde_json::to_string_pretty(&stats).unwrap_or_default()
        ),
        Ok(stats) => print!("{}", render(&stats)),
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}
