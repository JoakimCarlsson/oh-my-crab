//! What Fusion keeps for a conversation between prompts: the table it plans with, the plan the last prompt was answered with, and how each model's recent requests went.
//!
//! The last plan is saved with the conversation, so a resumed conversation keeps it; each model's recent outcomes are saved to a file every conversation shares, so they outlive the harness.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::Level;
use super::policy::{self, HELD_RULE, Policy, Rule, Scores};
use super::replies::Rating;

/// How many of a model's latest outcomes its error rate is taken over.
const WINDOW: usize = 10;

/// How few outcomes a model needs before its error rate counts.
const MIN_OUTCOMES: usize = 2;

/// The error rate at and above which a model is not given a role.
pub(crate) const SICK_RATE: f64 = 0.5;

/// The least a need's score must rise above the kept plan's for a new plan to replace it without a shift of task.
const ROSE: u8 = 2;

/// How long, in seconds, after a leg's last request the provider still holds the conversation in its cache.
const CACHE_WARM: u64 = 5 * 60;

/// The variable that sets, in seconds, how long a leg of a model weaker than the conversation's may run before the conversation's model goes on with it; unset or `0`, no leg is handed over.
pub const HANDOVER_VARIABLE: &str = "OMC_FUSION_HANDOVER";

/// The name of the file that replaces the shipped table, in the user's config folder and in a project's `.oh-my-crab` folder.
const POLICY_FILE: &str = "fusion-policy.json";

/// The key the last plan is saved under with the conversation.
pub(crate) const PLAN_FACT: &str = "fusion_plan";

/// The name of the file each model's recent outcomes are saved to, in the user's cache folder under `oh-my-crab`.
const HEALTH_FILE: &str = "fusion-health.json";

/// How old, in seconds, a saved outcome may be and still be read back.
pub(crate) const HEALTH_TTL: u64 = 60 * 60;

/// One outcome of a request to a model.
#[derive(Clone, Copy, Debug, PartialEq, serde::Deserialize, serde::Serialize)]
struct Outcome {
    /// Whether the request went through.
    ok: bool,
    /// When it ended, in seconds since the Unix epoch.
    at: u64,
}

/// The last plan as it is saved with the conversation.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct SavedPlan {
    /// The id of the rule the plan came from.
    rule: String,
    /// The value of the level it was planned at.
    level: String,
    /// The conversation's model it was planned for.
    root: String,
    /// The scores it was chosen for.
    scores: Scores,
}

/// The plan the last prompt was answered with, and what it was made for.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Last {
    /// The rule the plan came from.
    pub(crate) rule: Rule,
    /// The scores it was chosen for.
    pub(crate) scores: Scores,
    /// The level it was planned at.
    pub(crate) level: Level,
    /// The conversation's model it was planned for.
    pub(crate) root: String,
}

/// Fusion's memory of one conversation.
#[derive(Debug, Default)]
pub(crate) struct Memory {
    /// The table read when the conversation opened; nothing uses the shipped one.
    policy: Mutex<Option<Arc<Policy>>>,
    /// The plan the last prompt was answered with.
    last: Mutex<Option<Last>>,
    /// The latest outcomes of each model, newest last, by name.
    outcomes: Mutex<HashMap<String, VecDeque<Outcome>>>,
    /// The file the outcomes are saved to after each new one; nothing keeps them in memory only.
    health: Mutex<Option<PathBuf>>,
    /// When the last leg that ran a turn ended, in seconds since the Unix epoch; nothing before the first.
    touched: Mutex<Option<u64>>,
    /// How long a leg of a weaker model may run before it is handed over, when a test set it; nothing takes the variable's or the default.
    handover: Mutex<Option<Duration>>,
}

/// The time now, in seconds since the Unix epoch.
pub(crate) fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Where each model's recent outcomes are saved: `fusion-health.json` under `oh-my-crab` in the user's cache folder; nothing when there is no cache folder.
pub(crate) fn health_file() -> Option<PathBuf> {
    Some(dirs::cache_dir()?.join("oh-my-crab").join(HEALTH_FILE))
}

/// The outcomes saved at `path` that ended no more than [`HEALTH_TTL`] seconds before `now`, the latest [`WINDOW`] of each model; none for a file that is missing or cannot be read.
fn read_health(path: &Path, now: u64) -> HashMap<String, VecDeque<Outcome>> {
    let saved: HashMap<String, Vec<Outcome>> = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    saved
        .into_iter()
        .filter_map(|(name, outcomes)| {
            let mut kept: VecDeque<Outcome> = outcomes
                .into_iter()
                .filter(|outcome| outcome.at.saturating_add(HEALTH_TTL) >= now)
                .collect();
            while kept.len() > WINDOW {
                kept.pop_front();
            }
            (!kept.is_empty()).then_some((name, kept))
        })
        .collect()
}

/// Writes `text` to `path` whole or not at all: to a file beside it first, then moved over it.
///
/// # Errors
///
/// The error of creating the folder, writing the file beside it or moving it over `path`.
fn write_atomically(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let mut beside = path.as_os_str().to_owned();
    beside.push(format!(".{}.tmp", std::process::id()));
    let beside = PathBuf::from(beside);
    std::fs::write(&beside, text)?;
    std::fs::rename(&beside, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&beside);
    })
}

impl Memory {
    /// The table to plan with: the one read when the conversation opened, else the shipped one.
    ///
    /// # Errors
    ///
    /// Says why the shipped table is not valid, which a test rules out.
    pub(crate) fn policy(&self) -> Result<Arc<Policy>, String> {
        let held = self.policy.lock().unwrap_or_else(|held| held.into_inner());
        match held.as_ref() {
            Some(policy) => Ok(policy.clone()),
            None => policy::shipped(),
        }
    }

    /// Reads the table to plan with from the project's file under `project`, when a trusted project is given, else from the user's file in `config`, else the shipped table, and forgets the last plan; returns a warning for each file that exists and was ignored.
    pub(crate) fn load_policy(&self, config: Option<&Path>, project: Option<&Path>) -> Vec<String> {
        let files: Vec<PathBuf> = project
            .map(|folder| folder.join(".oh-my-crab").join(POLICY_FILE))
            .into_iter()
            .chain(config.map(|folder| folder.join("oh-my-crab").join(POLICY_FILE)))
            .collect();
        let paths: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
        let (chosen, warnings) = policy::chosen(&paths);
        *self.policy.lock().unwrap_or_else(|held| held.into_inner()) = chosen.ok();
        self.forget();
        warnings
    }

    /// Forgets the plan the last prompt was answered with.
    pub(crate) fn forget(&self) {
        *self.last.lock().unwrap_or_else(|held| held.into_inner()) = None;
    }

    /// The plan the last prompt was answered with.
    pub(crate) fn last(&self) -> Option<Last> {
        self.last
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .clone()
    }

    /// The last plan as it is saved with the conversation: its rule's id, level, root model and scores; null when there is none.
    pub(crate) fn saved(&self) -> serde_json::Value {
        self.last().map_or(serde_json::Value::Null, |last| {
            serde_json::to_value(SavedPlan {
                rule: last.rule.id,
                level: last.level.value().to_owned(),
                root: last.root,
                scores: last.scores,
            })
            .unwrap_or_default()
        })
    }

    /// Takes the last plan back from `saved`, as [`Memory::saved`] wrote it, when its rule is still in the table at its level; forgets the last plan otherwise.
    pub(crate) fn restore(&self, saved: Option<serde_json::Value>) {
        let restored = saved
            .and_then(|value| serde_json::from_value::<SavedPlan>(value).ok())
            .and_then(|saved| {
                let level = Level::parse(&saved.level)?;
                let policy = self.policy().ok()?;
                let rule = policy.rule(level, &saved.rule)?.clone();
                Some(Last {
                    rule,
                    scores: saved.scores,
                    level,
                    root: saved.root,
                })
            });
        *self.last.lock().unwrap_or_else(|held| held.into_inner()) = restored;
    }

    /// Reads each model's recent outcomes from `path`, dropping those that ended more than [`HEALTH_TTL`] seconds ago, and saves them there after each new one; a file that is missing or cannot be read starts them empty.
    pub(crate) fn load_health(&self, path: PathBuf) {
        let read = read_health(&path, now());
        *self
            .outcomes
            .lock()
            .unwrap_or_else(|held| held.into_inner()) = read;
        *self.health.lock().unwrap_or_else(|held| held.into_inner()) = Some(path);
    }

    /// Notes that a leg running a turn of the conversation ended now, which is when the provider's cache of it was last written.
    pub(crate) fn touch(&self) {
        *self.touched.lock().unwrap_or_else(|held| held.into_inner()) = Some(now());
    }

    /// Whether the provider still holds the conversation in its cache: a leg ended no more than [`CACHE_WARM`] seconds ago.
    pub(crate) fn warm(&self) -> bool {
        self.touched
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .is_some_and(|at| now().saturating_sub(at) <= CACHE_WARM)
    }

    /// How long a leg of a model weaker than the conversation's may run before the conversation's model goes on with it: what [`Memory::set_handover`] set, else the seconds [`HANDOVER_VARIABLE`] gives; nothing when the variable is unset, `0` or no number, which never hands a leg over.
    pub(crate) fn handover_after(&self) -> Option<Duration> {
        let set = *self
            .handover
            .lock()
            .unwrap_or_else(|held| held.into_inner());
        if set.is_some() {
            return set;
        }
        std::env::var(HANDOVER_VARIABLE)
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok())
            .filter(|seconds| *seconds > 0)
            .map(Duration::from_secs)
    }

    /// Sets how long a leg of a weaker model may run before it is handed over, for a test.
    #[cfg(test)]
    pub(crate) fn set_handover(&self, after: Duration) {
        *self
            .handover
            .lock()
            .unwrap_or_else(|held| held.into_inner()) = Some(after);
    }

    /// The plan to answer with when the table chose `chosen` for `rating` at `level` for the conversation's model `root`, and whether the last plan or its drafter is kept.
    ///
    /// The last plan is kept when it was made at the same level for the same model, `chosen` differs from it, the task did not shift and no need's score rose by [`ROSE`] or more, so a request of the same task rated lower never replaces the plan. Otherwise, when `hold` says that moving a long conversation with a warm cache to the weaker drafter of `chosen` would cost more than staying, the last plan's drafter answers alone, labelled [`HELD_RULE`], and that is remembered. Otherwise `chosen` is taken and remembered.
    pub(crate) fn settle(
        &self,
        chosen: &Rule,
        rating: &Rating,
        level: Level,
        root: &str,
        hold: bool,
    ) -> (Rule, bool) {
        let mut last = self.last.lock().unwrap_or_else(|held| held.into_inner());
        let kept = last
            .as_ref()
            .filter(|kept| kept.level == level && kept.root == root);
        let sticks = kept.is_some_and(|kept| {
            kept.rule.id != chosen.id && !rating.shift && rating.scores.rose(&kept.scores) < ROSE
        });
        let (rule, sticky) = match kept {
            Some(kept) if sticks => return (kept.rule.clone(), true),
            Some(kept) if hold => (Rule::single(HELD_RULE, kept.rule.drafter.clone()), true),
            _ => (chosen.clone(), false),
        };
        *last = Some(Last {
            rule: rule.clone(),
            scores: rating.scores,
            level,
            root: root.to_owned(),
        });
        (rule, sticky)
    }

    /// Records that a request to the model named `name` went through, or failed when `ok` is false, keeping only the latest [`WINDOW`], and saves the outcomes to the health file when there is one.
    pub(crate) fn record(&self, name: &str, ok: bool) {
        self.record_at(name, ok, now());
    }

    /// Records, as [`Memory::record`] does, an outcome that ended at `at`, in seconds since the Unix epoch.
    pub(crate) fn record_at(&self, name: &str, ok: bool, at: u64) {
        let mut outcomes = self
            .outcomes
            .lock()
            .unwrap_or_else(|held| held.into_inner());
        let kept = outcomes.entry(name.to_owned()).or_default();
        kept.push_back(Outcome { ok, at });
        while kept.len() > WINDOW {
            kept.pop_front();
        }
        let health = self
            .health
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .clone();
        let Some(path) = health else {
            return;
        };
        let text = serde_json::to_string(&*outcomes).unwrap_or_default();
        drop(outcomes);
        if let Err(error) = write_atomically(&path, &text) {
            eprintln!(
                "cannot save the fusion health to {}: {error}",
                path.display()
            );
        }
    }

    /// The share of the latest requests to the model named `name` that failed; nothing until it has [`MIN_OUTCOMES`] of them.
    pub(crate) fn error_rate(&self, name: &str) -> Option<f64> {
        let outcomes = self
            .outcomes
            .lock()
            .unwrap_or_else(|held| held.into_inner());
        let kept = outcomes
            .get(name)
            .filter(|kept| kept.len() >= MIN_OUTCOMES)?;
        let failed = kept.iter().filter(|outcome| !outcome.ok).count();
        Some(failed as f64 / kept.len() as f64)
    }
}
