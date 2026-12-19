//! The `dependency_audit` tool: the agent reads what the last audit of a folder's dependencies found, and has the folder audited when there is no report of its current lockfiles.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::sandbox::Sandbox;
use crate::tool::parse_args;
use crate::{Subject, Tool, ToolError, ToolOutput};

/// The most advisories listed under one package; the rest are counted.
const MOST_ADVISORIES: usize = 5;

/// Arguments of a `dependency_audit` call.
#[derive(Deserialize)]
struct Args {
    /// The folder to audit, below the working directory; the working directory when absent.
    #[serde(default)]
    path: Option<String>,
    /// Whether to audit again even when a report of the current lockfiles is kept.
    #[serde(default)]
    refresh: bool,
}

/// Reads or makes the audit of a folder's dependencies.
pub struct DependencyAudit {
    /// The folders the tool may read.
    sandbox: Sandbox,
}

impl DependencyAudit {
    /// The tool, reading within `sandbox`.
    pub fn new(sandbox: Sandbox) -> Self {
        Self { sandbox }
    }

    /// The folder a call with `args` audits, as it is on disk.
    fn folder(&self, args: &Value) -> std::path::PathBuf {
        self.sandbox.locate(args["path"].as_str().unwrap_or("."))
    }
}

#[async_trait]
impl Tool for DependencyAudit {
    /// Returns `dependency_audit`.
    fn name(&self) -> &'static str {
        "dependency_audit"
    }

    /// Describes the tool to the model.
    fn description(&self) -> &'static str {
        include_str!("../prompts/dependency_audit.md")
    }

    /// Returns the argument schema.
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Folder to audit, relative to the working directory. Defaults to the working directory." },
                "refresh": { "type": "boolean", "description": "Audit again even when a report of the current lockfiles is kept. Defaults to false." }
            }
        })
    }

    /// Reads files and asks services, changing nothing.
    fn read_only(&self) -> bool {
        true
    }

    /// An audit sends the package names and versions off the machine, so the user approves those calls.
    fn needs_approval(&self) -> bool {
        true
    }

    /// Asks only for calls that audit: none when the kept report of the folder's current lockfiles answers it.
    fn approval_scope(&self, args: &Value) -> Option<String> {
        let refresh = args["refresh"].as_bool().unwrap_or(false);
        let kept = !refresh && omc_audit::last(&self.folder(args)).is_some();
        (!kept).then(|| self.name().to_owned())
    }

    /// Rules about files see the folder audited.
    fn subject(&self, args: &Value) -> Subject {
        Subject::Tree(self.folder(args))
    }

    /// Describes a call by the folder it audits.
    fn describe(&self, args: &Value) -> String {
        self.sandbox.describe(args["path"].as_str().unwrap_or("."))
    }

    /// Gives the kept report of the folder's current lockfiles, or audits the folder when there is none or `refresh` asks.
    async fn call(&self, args: Value) -> Result<ToolOutput, ToolError> {
        let args: Args = parse_args(args)?;
        let root = self
            .sandbox
            .resolve_readable(args.path.as_deref().unwrap_or("."))?;
        if !root.is_dir() {
            return Err(ToolError::InvalidArguments(format!(
                "{} is not a folder",
                self.sandbox.display(&root)
            )));
        }
        let kept = (!args.refresh).then(|| omc_audit::last(&root)).flatten();
        let (report, fresh) = match kept {
            Some(report) => (report, false),
            None => (
                omc_audit::refresh(&root).await.map_err(ToolError::Failed)?,
                true,
            ),
        };
        let data = serde_json::to_value(&report).unwrap_or(Value::Null);
        Ok(ToolOutput::new(render(&report, fresh)).with_data(data))
    }
}

/// The report the model reads: where it came from, the vulnerable packages most severe first, the dependencies behind, and the notes.
fn render(report: &omc_audit::Report, fresh: bool) -> String {
    let source = if fresh {
        "Audited just now"
    } else {
        "From the last audit; the lockfiles have not changed since"
    };
    if report.files.is_empty() {
        return format!("{source}: no lockfile that pins package versions was found.");
    }
    let mut out = format!(
        "{source}: {} package versions in {}; {} with known vulnerabilities, {} direct dependencies outdated or deprecated.\n",
        report.packages,
        report.files.join(", "),
        report.vulnerable.len(),
        report.outdated.len()
    );
    if !report.vulnerable.is_empty() {
        out.push_str("\nVulnerable:\n");
    }
    for found in &report.vulnerable {
        let reach = if found.direct { "direct" } else { "transitive" };
        out.push_str(&format!(
            "{} {} ({}, {reach}, {})\n",
            found.name,
            found.version,
            found.ecosystem.name(),
            found.files.join(", ")
        ));
        for advisory in found.advisories.iter().take(MOST_ADVISORIES) {
            let mut line = format!("  {}", advisory.id);
            if !advisory.cves.is_empty() {
                line.push_str(&format!(" [{}]", advisory.cves.join(", ")));
            }
            if !advisory.severity.is_empty() {
                line.push_str(&format!(" {}", advisory.severity));
            }
            if !advisory.summary.is_empty() {
                line.push_str(&format!(": {}", advisory.summary));
            }
            if !advisory.fixed.is_empty() {
                line.push_str(&format!("; fixed in {}", advisory.fixed.join(", ")));
            }
            out.push_str(&line);
            out.push('\n');
        }
        if found.advisories.len() > MOST_ADVISORIES {
            out.push_str(&format!(
                "  and {} more\n",
                found.advisories.len() - MOST_ADVISORIES
            ));
        }
    }
    if !report.outdated.is_empty() {
        out.push_str("\nOutdated or deprecated direct dependencies:\n");
    }
    for behind in &report.outdated {
        let mut line = format!("{} {}", behind.name, behind.current);
        if behind.latest != behind.current {
            line.push_str(&format!(" -> {}", behind.latest));
            if behind.major {
                line.push_str(" (major)");
            }
        }
        line.push_str(&format!(" ({})", behind.ecosystem.name()));
        if let Some(reason) = &behind.deprecated {
            line.push_str(&format!(" deprecated: {reason}"));
        }
        out.push_str(&line);
        out.push('\n');
    }
    if !report.notes.is_empty() {
        out.push_str("\nNotes:\n");
        for note in &report.notes {
            out.push_str(&format!("- {note}\n"));
        }
    }
    out
}

#[cfg(test)]
/// Tests for the `dependency_audit` tool.
mod tests {
    use super::*;

    /// A folder without lockfiles is audited without asking any service, and the kept report then answers without approval until `refresh` asks for another.
    #[tokio::test]
    async fn kept_reports_answer_without_auditing_again() {
        let root = crate::testutil::scratch("dependency-audit");
        let tool = DependencyAudit::new(Sandbox::new(&root).unwrap());
        let first = tool.call(json!({})).await.unwrap();
        assert!(first.text.contains("no lockfile"), "{}", first.text);
        assert_eq!(tool.approval_scope(&json!({})), None);
        assert!(tool.approval_scope(&json!({"refresh": true})).is_some());
        let again = tool.call(json!({})).await.unwrap();
        assert!(
            again.text.starts_with("From the last audit"),
            "{}",
            again.text
        );
        std::fs::write(root.join("go.mod"), "module x\n").unwrap();
        assert!(tool.approval_scope(&json!({})).is_some());
    }

    /// The report lists vulnerable packages with their advisories and the outdated dependencies.
    #[test]
    fn the_report_reads() {
        let report = omc_audit::Report {
            files: vec!["Cargo.lock".into()],
            packages: 2,
            vulnerable: vec![omc_audit::Vulnerable {
                ecosystem: omc_audit::Ecosystem::Crates,
                name: "smallvec".into(),
                version: "1.6.0".into(),
                direct: true,
                files: vec!["Cargo.lock".into()],
                advisories: vec![omc_audit::Advisory {
                    id: "GHSA-1".into(),
                    cves: vec!["CVE-2021-25900".into()],
                    summary: "Buffer overflow".into(),
                    severity: "CRITICAL".into(),
                    fixed: vec!["1.6.1".into()],
                }],
            }],
            outdated: vec![omc_audit::Outdated {
                ecosystem: omc_audit::Ecosystem::Crates,
                name: "time".into(),
                current: "0.1.43".into(),
                latest: "0.3.41".into(),
                major: true,
                deprecated: None,
            }],
            notes: Vec::new(),
        };
        let text = render(&report, true);
        assert!(text.contains("smallvec 1.6.0 (crates.io, direct, Cargo.lock)"));
        assert!(
            text.contains("  GHSA-1 [CVE-2021-25900] CRITICAL: Buffer overflow; fixed in 1.6.1")
        );
        assert!(text.contains("time 0.1.43 -> 0.3.41 (major) (crates.io)"));
    }
}
