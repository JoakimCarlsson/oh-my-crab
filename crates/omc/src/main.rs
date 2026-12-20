//! The `crab` binary: the harness, served to another program over standard input and output.

mod diagnostics;
mod exec;
mod login;

/// Usage text printed for `--help` and after a bad argument.
const USAGE: &str = "usage: crab <serve|exec|acp|lsp-daemon|tools|providers|account|login|logout|history|conversations|delete|rename|import|fork|limits|memory|hooks|trust|permissions|bug-report>\n\n  serve                    hold a conversation: read commands from standard input, write events to standard output\n  exec [--provider <id>] [--model <id>] [--folder <folder>] [--trust] [--json] [--timeout <seconds>] [prompt]  run one prompt, given as words or on standard input, with every tool allowed and nobody asked, and print the answer, or the outcome as JSON; exits 1 when the turn fails\n  acp [--provider <id>] [--model <id>] [--yolo]  act as an Agent Client Protocol agent: read JSON-RPC messages from standard input, write them to standard output; sessions ask before tools that change things unless --yolo\n  lsp-daemon               run the language server daemon conversations of this user share, which serve and exec start themselves; ends after ten minutes with no conversation connected\n  tools                    print the tools the agent can have, as a JSON list of name and description\n  providers                print the providers a conversation can be opened with, as a JSON list of id, name and sign-in\n  account <provider> [folder]  print who <provider> is signed in as with the logins in [folder], or in crab's own folder, or nothing\n  login <provider> [--folder <home>]  sign in to <provider>: print the page to open (and open it) or the page and code to enter, or read the API key from standard input (not echoed on a terminal), wait until the login is kept, and print who is signed in; exits non-zero with the reason when it fails\n  logout <provider> [--folder <home>]  forget what is kept for <provider>: its login or its saved API key\n  limits [provider] [--json] [--folder <folder>]  print how much of its subscription allowance (the 5 hour and weekly windows and the like) each signed-in provider that meters one has used, or only <provider>'s, as text or as a JSON list of what each reported\n  history <id> [folder]    print the saved conversation <id> as JSON: its title, saved settings and turns, which works while it is open elsewhere\n  conversations [folder] [--directory <directory>]  print the saved conversations in [folder], or in crab's own folder, newest first, as a JSON list of id, title, working folder, when each last changed (milliseconds since the epoch), turns and whether it is open now, or only those opened in <directory>\n  delete <id> [folder]     delete the saved conversation <id> with everything saved for it, which fails while it is open elsewhere\n  rename <id> <folder> <title>  name the saved conversation <id>, which fails while it is open elsewhere\n  import <id> <folder>          save the conversation a client kept, read as JSON from standard input, as the conversation <id>\n  fork <id> <copy> <folder> [turn]  copy the branch the saved conversation <id> is on, up to before [turn] or whole, to the new conversation <copy>\n  memory [folder]          print the memories a conversation in [folder], or in the current folder, starts with, as JSON: its project's, which every worktree of the repository shares, and the user's\n  hooks [folder]           print the hooks a conversation in [folder], or in the current folder, would find, whether each runs, and its project's trust, as JSON\n  trust <folder> [on|off]  print whether the project <folder> belongs to is trusted, as JSON, or record that it is (on) or is not (off), for every worktree of its repository\n  permissions [folder]     print the permission rules a conversation in [folder], or in the current folder, would use, with where each comes from and whether it is used, as JSON\n  permissions add <allow|ask|deny> <user|project> <rule> [folder]  add a rule to crab's permissions file, for every project (user) or for the project of [folder] (project)\n  permissions remove <rule> [folder]  take a rule out of crab's permissions file, the user's and the project's of [folder]\n  bug-report [--note <text>] [folder]  write a zip to send with a bug report, holding this build's version, the operating system and crab's last crashes, into [folder] or the current folder, and print its path\n\nWith the otlp feature built in, serve and exec send traces and metrics to the OpenTelemetry collector the OTEL_EXPORTER_OTLP_ENDPOINT variables name.";

/// Has the conversations of this process share their language servers through the user's language server daemon, which this program runs as `crab lsp-daemon`; they keep servers of their own when the program's path cannot be told.
fn share_language_servers() {
    if let Ok(program) = std::env::current_exe() {
        omc_session::share_language_servers(program);
    }
}

/// Runs the conversation the command line asks for.
///
/// `serve`, `exec` and `acp` share their language servers with the user's other conversations through the daemon `lsp-daemon` runs, which they start when it is not running. `serve` refreshes the cached model catalog in the background, and ends the process as soon as the conversation is over, on [`omc_wire::Command::Close`] as on the end of standard input, without waiting for the thread that reads standard input to see its end.
///
/// Every panic is recorded in crab's crash log. `serve`, `exec` and `acp` say on standard error when crab crashed since the user was last told, and send telemetry while they run when it is asked for, flushing it before the process ends.
///
/// # Errors
///
/// Fails when the streams cannot be read or written.
#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    diagnostics::record_crashes();
    match std::env::args().nth(1).as_deref() {
        Some("serve") => {
            diagnostics::tell_of_crash();
            let telemetry = diagnostics::start_telemetry();
            share_language_servers();
            tokio::spawn(omc_providers::refresh_catalog());
            let served = omc_session::serve(tokio::io::stdin(), tokio::io::stdout()).await;
            if let Some(telemetry) = telemetry {
                telemetry.shutdown();
            }
            served?;
            std::process::exit(0)
        }
        Some("acp") => {
            diagnostics::tell_of_crash();
            let telemetry = diagnostics::start_telemetry();
            share_language_servers();
            tokio::spawn(omc_providers::refresh_catalog());
            let acp = omc_acp::parse(std::env::args().skip(2))?;
            let ran = omc_acp::run(acp).await;
            if let Some(telemetry) = telemetry {
                telemetry.shutdown();
            }
            ran?;
            std::process::exit(0)
        }
        Some("exec") => {
            diagnostics::tell_of_crash();
            let telemetry = diagnostics::start_telemetry();
            share_language_servers();
            tokio::spawn(omc_providers::refresh_catalog());
            let exec = exec::parse(std::env::args().skip(2))?;
            let succeeded = exec::run(exec).await;
            if let Some(telemetry) = telemetry {
                telemetry.shutdown();
            }
            let succeeded = succeeded?;
            std::process::exit(if succeeded { 0 } else { 1 })
        }
        Some("lsp-daemon") => {
            omc_session::lsp_daemon().await?;
            std::process::exit(0)
        }
        Some("tools") => {
            let tools = omc_session::tools().map_err(|reason| anyhow::anyhow!(reason))?;
            println!("{}", serde_json::to_string(&tools)?);
            Ok(())
        }
        Some("providers") => {
            println!("{}", serde_json::to_string(&omc_session::providers())?);
            Ok(())
        }
        Some("account") => {
            let mut arguments = std::env::args().skip(2);
            let provider = arguments
                .next()
                .ok_or_else(|| anyhow::anyhow!("account needs a provider id"))?;
            let folder = arguments.next().map(std::path::PathBuf::from);
            if let Some(account) = omc_session::account(&provider, folder) {
                println!("{account}");
            }
            Ok(())
        }
        Some("login") => {
            let request = login::parse(std::env::args().skip(2), login::LOGIN_USAGE)
                .map_err(|reason| anyhow::anyhow!(reason))?;
            login::login(&request, &login::Harness, &login::Shell)
                .await
                .map_err(|reason| anyhow::anyhow!(reason))
        }
        Some("logout") => {
            let request = login::parse(std::env::args().skip(2), login::LOGOUT_USAGE)
                .map_err(|reason| anyhow::anyhow!(reason))?;
            login::logout(&request, &login::Harness, &login::Shell)
                .map_err(|reason| anyhow::anyhow!(reason))
        }

        Some("limits") => {
            let mut provider = None;
            let mut json = false;
            let mut folder = None;
            let mut arguments = std::env::args().skip(2);
            while let Some(argument) = arguments.next() {
                match argument.as_str() {
                    "--json" => json = true,
                    "--folder" => {
                        folder = Some(std::path::PathBuf::from(
                            arguments
                                .next()
                                .ok_or_else(|| anyhow::anyhow!("--folder needs a folder"))?,
                        ));
                    }
                    id => provider = Some(id.to_owned()),
                }
            }
            let ids = match provider {
                Some(id) => vec![id],
                None => omc_session::limits_providers()
                    .into_iter()
                    .filter(|id| omc_session::signed_in(id, folder.clone()))
                    .collect(),
            };
            let mut reports = Vec::new();
            for id in ids {
                match omc_session::limits(&id, folder.clone()).await {
                    Ok(Some(limits)) => reports.push(limits),
                    Ok(None) => eprintln!("{id}: no allowance to show"),
                    Err(reason) => eprintln!("{id}: {reason}"),
                }
            }
            if json {
                println!("{}", serde_json::to_string(&reports)?);
            }
            for limits in &reports {
                if json {
                    break;
                }
                let name = omc_providers::Provider::from_id(&limits.provider)
                    .map_or(limits.provider.as_str(), |provider| provider.label());
                print!(
                    "{}",
                    omc_session::render_limits(name, limits, limits.fetched_at_ms)
                );
            }
            Ok(())
        }
        Some("history") => {
            let mut arguments = std::env::args().skip(2);
            let id = arguments
                .next()
                .ok_or_else(|| anyhow::anyhow!("history needs a conversation id"))?;
            let folder = arguments.next().map(std::path::PathBuf::from);
            let saved =
                omc_session::history(&id, folder).map_err(|reason| anyhow::anyhow!(reason))?;
            println!("{}", serde_json::to_string(&saved)?);
            Ok(())
        }
        Some("conversations") => {
            let mut folder = None;
            let mut directory = None;
            let mut arguments = std::env::args().skip(2);
            while let Some(argument) = arguments.next() {
                match argument.as_str() {
                    "--directory" => {
                        directory =
                            Some(std::path::PathBuf::from(arguments.next().ok_or_else(
                                || anyhow::anyhow!("--directory needs a folder"),
                            )?));
                    }
                    other if other.starts_with("--") => {
                        return Err(anyhow::anyhow!("conversations does not know {other}"));
                    }
                    other => folder = Some(std::path::PathBuf::from(other)),
                }
            }
            let listed = omc_session::conversations(folder, directory.as_deref())
                .map_err(|reason| anyhow::anyhow!(reason))?;
            println!("{}", serde_json::to_string(&listed)?);
            Ok(())
        }
        Some("delete") => {
            let mut arguments = std::env::args().skip(2);
            let id = arguments
                .next()
                .ok_or_else(|| anyhow::anyhow!("delete needs a conversation id"))?;
            let folder = arguments.next().map(std::path::PathBuf::from);
            omc_session::delete(&id, folder).map_err(|reason| anyhow::anyhow!(reason))
        }
        Some("rename") => {
            let mut arguments = std::env::args().skip(2);
            let (Some(id), Some(folder), Some(title)) =
                (arguments.next(), arguments.next(), arguments.next())
            else {
                return Err(anyhow::anyhow!(
                    "rename needs a conversation id, a folder and a title"
                ));
            };
            omc_session::rename(&id, Some(std::path::PathBuf::from(folder)), &title)
                .map_err(|reason| anyhow::anyhow!(reason))
        }
        Some("import") => {
            let mut arguments = std::env::args().skip(2);
            let (Some(id), Some(folder)) = (arguments.next(), arguments.next()) else {
                return Err(anyhow::anyhow!(
                    "import needs a conversation id and a folder"
                ));
            };
            let imported: omc_wire::Imported = serde_json::from_reader(std::io::stdin().lock())?;
            omc_session::import(&id, Some(std::path::PathBuf::from(folder)), &imported)
                .map_err(|reason| anyhow::anyhow!(reason))
        }
        Some("fork") => {
            let mut arguments = std::env::args().skip(2);
            let (Some(id), Some(copy), Some(folder)) =
                (arguments.next(), arguments.next(), arguments.next())
            else {
                return Err(anyhow::anyhow!(
                    "fork needs a conversation id, the id of the copy and a folder"
                ));
            };
            let before = arguments.next();
            omc_session::fork(
                &id,
                &copy,
                Some(std::path::PathBuf::from(folder)),
                before.as_deref(),
            )
            .map_err(|reason| anyhow::anyhow!(reason))
        }
        Some("memory") => {
            let folder = std::env::args().nth(2).map(std::path::PathBuf::from);
            let listed = omc_session::memory(folder).map_err(|reason| anyhow::anyhow!(reason))?;
            println!("{}", serde_json::to_string(&listed)?);
            Ok(())
        }
        Some("hooks") => {
            let folder = std::env::args().nth(2).map(std::path::PathBuf::from);
            let listed = omc_session::hooks(folder).map_err(|reason| anyhow::anyhow!(reason))?;
            println!("{}", serde_json::to_string(&listed)?);
            Ok(())
        }
        Some("trust") => {
            let mut arguments = std::env::args().skip(2);
            let folder = arguments
                .next()
                .map(std::path::PathBuf::from)
                .ok_or_else(|| anyhow::anyhow!("trust needs a folder"))?;
            let trusted = match arguments.next().as_deref() {
                None => None,
                Some("on") => Some(true),
                Some("off") => Some(false),
                Some(other) => {
                    return Err(anyhow::anyhow!("trust takes on or off, not {other}"));
                }
            };
            let standing = omc_session::trust(Some(folder), trusted)
                .map_err(|reason| anyhow::anyhow!(reason))?;
            println!("{}", serde_json::to_string(&standing)?);
            Ok(())
        }
        Some("permissions") => {
            let arguments: Vec<String> = std::env::args().skip(2).collect();
            let listed = match arguments.first().map(String::as_str) {
                Some("add") => {
                    let [_, effect, place, rule, rest @ ..] = arguments.as_slice() else {
                        return Err(anyhow::anyhow!(
                            "permissions add needs allow, ask or deny, user or project, and a rule"
                        ));
                    };
                    let project = match place.as_str() {
                        "user" => false,
                        "project" => true,
                        other => {
                            return Err(anyhow::anyhow!(
                                "a rule is kept for the user or the project, not {other}"
                            ));
                        }
                    };
                    let folder = rest.first().map(std::path::PathBuf::from);
                    omc_session::add_permission(effect, rule, project, folder)
                }
                Some("remove") => {
                    let [_, rule, rest @ ..] = arguments.as_slice() else {
                        return Err(anyhow::anyhow!("permissions remove needs a rule"));
                    };
                    omc_session::remove_permission(rule, rest.first().map(std::path::PathBuf::from))
                }
                folder => omc_session::permissions(folder.map(std::path::PathBuf::from)),
            }
            .map_err(|reason| anyhow::anyhow!(reason))?;
            println!("{}", serde_json::to_string(&listed)?);
            Ok(())
        }
        Some("bug-report") => {
            let path = diagnostics::bug_report(std::env::args().skip(2))?;
            println!("{}", path.display());
            Ok(())
        }
        Some("-h" | "--help") => {
            println!("{USAGE}");
            Ok(())
        }
        _ => Err(anyhow::anyhow!(USAGE)),
    }
}
