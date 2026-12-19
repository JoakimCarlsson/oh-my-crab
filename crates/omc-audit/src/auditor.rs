//! Keeping one folder audited: an [`Auditor`] audits it when started and again whenever its lockfiles change, on a thread of its own, until it is dropped.

use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::cache::{kept, remember};
use crate::report::{Report, audit_blocking, fingerprint};

/// Whether the auditor was dropped, and what wakes its thread when it is.
type Stop = Arc<(Mutex<bool>, Condvar)>;

/// Keeps one folder's dependencies audited until dropped.
pub struct Auditor {
    /// Tells the thread to end.
    stop: Stop,
}

impl Auditor {
    /// Starts auditing the folder `root`: it is audited at once, unless a report kept from an earlier audit of the same lockfiles is told instead, then its lockfiles are looked at every `every`, and audited again when one was added, removed or rewritten. Each report is kept on disk for whoever asks next. `tell` gets each report, or why an audit failed; a failed audit is tried again at the next look, and the same failure is told once. The package names and versions leave the machine for the OSV database and the package registries.
    pub fn start(
        root: PathBuf,
        every: Duration,
        mut tell: impl FnMut(Result<Report, String>) + Send + 'static,
    ) -> Self {
        let stop: Stop = Arc::new((Mutex::new(false), Condvar::new()));
        let held = stop.clone();
        std::thread::spawn(move || {
            let mut known: Option<u64> = None;
            let mut failure: Option<String> = None;
            loop {
                let current = fingerprint(&root);
                if known != Some(current) {
                    let outcome = match kept(&root, current) {
                        Some(report) => Ok(report),
                        None => audit_blocking(&root),
                    };
                    if stopped(&held) {
                        return;
                    }
                    match outcome {
                        Ok(report) => {
                            known = Some(current);
                            remember(&root, current, &report);
                            failure = None;
                            tell(Ok(report));
                        }
                        Err(reason) if failure.as_ref() != Some(&reason) => {
                            failure = Some(reason.clone());
                            tell(Err(reason));
                        }
                        Err(_) => {}
                    }
                }
                if wait(&held, every) {
                    return;
                }
            }
        });
        Self { stop }
    }
}

/// Whether the auditor holding `stop` was dropped.
fn stopped(stop: &Stop) -> bool {
    *stop.0.lock().unwrap_or_else(|held| held.into_inner())
}

/// Waits `every`, or until the auditor holding `stop` is dropped; whether it was.
fn wait(stop: &Stop, every: Duration) -> bool {
    let (flag, wake) = &**stop;
    let held = flag.lock().unwrap_or_else(|held| held.into_inner());
    let (held, _) = wake
        .wait_timeout_while(held, every, |dropped| !*dropped)
        .unwrap_or_else(|held| held.into_inner());
    *held
}

impl Drop for Auditor {
    /// Ends the thread: at once while it waits, or when the audit under way ends, whose report is then not told.
    fn drop(&mut self) {
        let (flag, wake) = &*self.stop;
        *flag.lock().unwrap_or_else(|held| held.into_inner()) = true;
        wake.notify_all();
    }
}

#[cfg(test)]
/// Tests for keeping a folder audited.
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    /// The folder is audited at once and again when a lockfile appears, unchanged lockfiles are not audited again, and nothing is told once the auditor is dropped.
    #[test]
    fn audits_follow_the_lockfiles() {
        let root =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../build/tests/omc-audit/auditor");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let (sender, told) = channel();
        let auditor = Auditor::start(root.clone(), Duration::from_millis(20), move |outcome| {
            let _ = sender.send(outcome);
        });
        let patience = Duration::from_secs(10);
        let first = told.recv_timeout(patience).unwrap().unwrap();
        assert!(first.files.is_empty());
        assert!(told.recv_timeout(Duration::from_millis(200)).is_err());
        std::fs::write(root.join("go.mod"), "module x\n").unwrap();
        let second = told.recv_timeout(patience).unwrap().unwrap();
        assert_eq!(second.files, ["go.mod"]);
        drop(auditor);
        std::fs::write(root.join("bun.lockb"), [0u8]).unwrap();
        assert!(told.recv_timeout(Duration::from_millis(300)).is_err());
    }
}
