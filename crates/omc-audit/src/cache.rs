//! Keeping the last report of each folder on disk, beside the fingerprint of the lockfiles it was made from, so that whoever asks next, a window or an agent, gets it without asking the services again while the lockfiles are unchanged.

use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use crate::report::{Report, audit, fingerprint};
use serde::{Deserialize, Serialize};

/// A report as it is kept, with the fingerprint of the lockfiles it was made from.
#[derive(Serialize, Deserialize)]
struct Kept {
    /// The fingerprint of the lockfiles when the audit ran.
    fingerprint: u64,
    /// What the audit found.
    report: Report,
}

/// The folder reports are kept in: `oh-my-crab/audits` under the user's cache folder.
fn folder() -> Option<PathBuf> {
    dirs::cache_dir().map(|cache| cache.join("oh-my-crab").join("audits"))
}

/// The file the report of the folder `root` is kept in, under `folder`.
fn file(folder: &Path, root: &Path) -> PathBuf {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    root.hash(&mut hasher);
    folder.join(format!("{:016x}.json", hasher.finish()))
}

/// The last report of the folder `root`, when one is kept and its lockfiles have not changed since; nothing is asked of any service.
pub fn last(root: &Path) -> Option<Report> {
    kept(root, fingerprint(root))
}

/// Audits the folder `root` again, as [`audit`] does, and keeps the report for whoever asks next.
///
/// # Errors
///
/// What [`audit`] fails with.
pub async fn refresh(root: &Path) -> Result<Report, String> {
    let current = fingerprint(root);
    let report = audit(root).await?;
    remember(root, current, &report);
    Ok(report)
}

/// The report of `root` kept in the user's cache folder, when it was made from lockfiles with `current` as their fingerprint.
pub(crate) fn kept(root: &Path, current: u64) -> Option<Report> {
    last_in(&folder()?, root, current)
}

/// The report of `root` kept under `folder`, when it was made from lockfiles with `current` as their fingerprint.
pub(crate) fn last_in(folder: &Path, root: &Path, current: u64) -> Option<Report> {
    let text = std::fs::read_to_string(file(folder, root)).ok()?;
    let kept: Kept = serde_json::from_str(&text).ok()?;
    (kept.fingerprint == current).then_some(kept.report)
}

/// Keeps `report` as the last of `root`, made from lockfiles with the fingerprint `current`; a report that cannot be written is only not kept.
pub(crate) fn remember(root: &Path, current: u64, report: &Report) {
    if let Some(folder) = folder() {
        remember_in(&folder, root, current, report);
    }
}

/// Keeps `report` as the last of `root` under `folder`, made from lockfiles with the fingerprint `current`.
pub(crate) fn remember_in(folder: &Path, root: &Path, current: u64, report: &Report) {
    let kept = Kept {
        fingerprint: current,
        report: report.clone(),
    };
    let Ok(text) = serde_json::to_string(&kept) else {
        return;
    };
    if std::fs::create_dir_all(folder).is_ok() {
        let _ = std::fs::write(file(folder, root), text);
    }
}

#[cfg(test)]
/// Tests for keeping reports.
mod tests {
    use super::*;

    /// A kept report is given back only while the fingerprint matches.
    #[test]
    fn reports_are_kept_while_the_lockfiles_stay() {
        let base =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../build/tests/omc-audit/cache");
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("project");
        std::fs::create_dir_all(&root).unwrap();
        let kept = base.join("kept");
        assert!(last_in(&kept, &root, 1).is_none());
        let report = Report {
            packages: 3,
            ..Report::default()
        };
        remember_in(&kept, &root, 1, &report);
        assert_eq!(last_in(&kept, &root, 1), Some(report));
        assert!(last_in(&kept, &root, 2).is_none());
    }
}
