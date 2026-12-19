//! Running an audit and what it found.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::time::Duration;

use futures_util::{StreamExt, stream};

use crate::lockfiles::{self, Ecosystem, Found, Package};
use crate::{osv, registries};

/// How long one request may take.
const TIMEOUT: Duration = Duration::from_secs(30);

/// How many registry lookups run at once.
const PARALLEL: usize = 16;

/// The most direct dependencies whose newest release is looked up in one audit.
const MAX_LOOKUPS: usize = 400;

/// The user agent requests are sent with; crates.io turns away requests without one.
const USER_AGENT: &str = concat!("omc-audit/", env!("CARGO_PKG_VERSION"));

/// One advisory that affects a package version.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Advisory {
    /// Its OSV id, such as `GHSA-xxxx-xxxx-xxxx` or `RUSTSEC-2024-0001`.
    pub id: String,
    /// Its CVE ids, when it has any.
    pub cves: Vec<String>,
    /// Its one-line summary; empty when its details could not be fetched.
    pub summary: String,
    /// How severe it is, as the database rates it (`LOW`, `MODERATE`, `HIGH`, `CRITICAL`) or as a CVSS vector; empty when unrated.
    pub severity: String,
    /// The versions that fix it for this package.
    pub fixed: Vec<String>,
}

impl Advisory {
    /// The rank of the advisory's severity for sorting, most severe first: 0 for critical to 3 for low, 4 for a CVSS vector or no rating.
    pub fn rank(&self) -> u8 {
        match self.severity.as_str() {
            "CRITICAL" => 0,
            "HIGH" => 1,
            "MODERATE" | "MEDIUM" => 2,
            "LOW" => 3,
            _ => 4,
        }
    }
}

/// A package version with known advisories.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Vulnerable {
    /// Its registry.
    pub ecosystem: Ecosystem,
    /// Its name.
    pub name: String,
    /// The version pinned.
    pub version: String,
    /// Whether the project names it itself, rather than getting it through another package.
    pub direct: bool,
    /// The lockfiles pinning it, relative to the folder audited.
    pub files: Vec<String>,
    /// The advisories affecting it, most severe first.
    pub advisories: Vec<Advisory>,
}

/// A direct dependency behind its newest release, or deprecated.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Outdated {
    /// Its registry.
    pub ecosystem: Ecosystem,
    /// Its name.
    pub name: String,
    /// The version pinned.
    pub current: String,
    /// The newest stable version; the pinned one when the package is only deprecated.
    pub latest: String,
    /// Whether reaching the newest crosses a breaking release.
    pub major: bool,
    /// Why it is deprecated, when its registry says it is.
    pub deprecated: Option<String>,
}

/// What an audit found.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Report {
    /// The lockfiles read, relative to the folder audited.
    pub files: Vec<String>,
    /// How many distinct package versions they pin.
    pub packages: usize,
    /// The package versions with known advisories, most severe first.
    pub vulnerable: Vec<Vulnerable>,
    /// The direct dependencies behind or deprecated, breaking releases first.
    pub outdated: Vec<Outdated>,
    /// What could not be read or asked, such as a binary lockfile or a registry that did not answer.
    pub notes: Vec<String>,
}

/// One package at one version, with every lockfile that pins it.
struct Pinned {
    /// The package.
    package: Package,
    /// The lockfiles pinning it, relative to the folder audited.
    files: Vec<String>,
}

/// A number that changes whenever a lockfile under `root` is added, removed or rewritten.
pub(crate) fn fingerprint(root: &Path) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for path in lockfiles::locate(root) {
        path.hash(&mut hasher);
        if let Ok(meta) = std::fs::metadata(&path) {
            meta.len().hash(&mut hasher);
            meta.modified().ok().hash(&mut hasher);
        }
    }
    hasher.finish()
}

/// Runs [`audit`] on a runtime of its own, blocking the calling thread until it ends.
///
/// # Errors
///
/// Returns the reason when no runtime can be started, or what [`audit`] fails with.
pub(crate) fn audit_blocking(root: &Path) -> Result<Report, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?
        .block_on(audit(root))
}

/// Audits the dependencies pinned by the lockfiles under `root`: checks every pinned version against the OSV vulnerability database, and asks the registry of each direct dependency for its newest release. The package names and versions are sent to those services.
///
/// # Errors
///
/// Returns the reason when the vulnerability database cannot be asked; registries that cannot be asked are only noted in the report.
pub async fn audit(root: &Path) -> Result<Report, String> {
    let scan_root = root.to_path_buf();
    let found = tokio::task::spawn_blocking(move || lockfiles::scan(&scan_root))
        .await
        .map_err(|error| error.to_string())?;
    let shown = |path: &Path| {
        path.strip_prefix(root)
            .unwrap_or(path)
            .display()
            .to_string()
    };
    let files: Vec<String> = found.iter().map(|file| shown(&file.path)).collect();
    let pinned = pinned(&found, &shown);
    let mut notes: Vec<String> = found
        .iter()
        .flat_map(|file| {
            file.read
                .notes
                .iter()
                .map(|note| format!("{}: {note}", shown(&file.path)))
        })
        .collect();
    if pinned.is_empty() {
        return Ok(Report {
            files,
            notes,
            ..Report::default()
        });
    }
    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(TIMEOUT)
        .build()
        .map_err(|error| error.to_string())?;
    let packages: Vec<Package> = pinned.iter().map(|p| p.package.clone()).collect();
    let advisories = osv::advisories(&client, &packages).await?;
    let outdated = outdated(&client, &pinned, &mut notes).await;
    let mut vulnerable: Vec<Vulnerable> = advisories
        .into_iter()
        .map(|(index, advisories)| {
            let pin = &pinned[index];
            Vulnerable {
                ecosystem: pin.package.ecosystem,
                name: pin.package.name.clone(),
                version: pin.package.version.clone(),
                direct: pin.package.direct,
                files: pin.files.clone(),
                advisories,
            }
        })
        .collect();
    vulnerable.sort_by_key(|found| {
        (
            found
                .advisories
                .iter()
                .map(Advisory::rank)
                .min()
                .unwrap_or(4),
            !found.direct,
            found.name.clone(),
        )
    });
    Ok(Report {
        files,
        packages: pinned.len(),
        vulnerable,
        outdated,
        notes,
    })
}

/// Every distinct package version `found` pins, with the files pinning it as `shown` names them; a package is direct when any file says so.
fn pinned(found: &[Found], shown: &dyn Fn(&Path) -> String) -> Vec<Pinned> {
    let mut by_key: BTreeMap<(Ecosystem, String, String), Pinned> = BTreeMap::new();
    for file in found {
        let name = shown(&file.path);
        for package in &file.read.packages {
            let key = (
                package.ecosystem,
                package.name.clone(),
                package.version.clone(),
            );
            let entry = by_key.entry(key).or_insert_with(|| Pinned {
                package: package.clone(),
                files: Vec::new(),
            });
            entry.package.direct |= package.direct;
            if !entry.files.contains(&name) {
                entry.files.push(name.clone());
            }
        }
    }
    by_key.into_values().collect()
}

/// The direct dependencies of `pinned` that are behind their newest release or deprecated, asking at most [`MAX_LOOKUPS`] of them; lookups that fail are told in `notes`.
async fn outdated(
    client: &reqwest::Client,
    pinned: &[Pinned],
    notes: &mut Vec<String>,
) -> Vec<Outdated> {
    let mut newest_pin: BTreeMap<(Ecosystem, &str), &Package> = BTreeMap::new();
    for pin in pinned.iter().filter(|pin| pin.package.direct) {
        let key = (pin.package.ecosystem, pin.package.name.as_str());
        let keep = newest_pin
            .get(&key)
            .is_none_or(|kept| registries::compare(&kept.version, &pin.package.version).is_lt());
        if keep {
            newest_pin.insert(key, &pin.package);
        }
    }
    if newest_pin.len() > MAX_LOOKUPS {
        notes.push(format!(
            "{} direct dependencies; only the first {MAX_LOOKUPS} were checked for newer releases",
            newest_pin.len()
        ));
    }
    let wanted: Vec<Package> = newest_pin
        .into_values()
        .take(MAX_LOOKUPS)
        .cloned()
        .collect();
    let answers: Vec<(Package, Result<registries::Latest, String>)> = stream::iter(wanted)
        .map(|package: Package| {
            let client = client.clone();
            async move {
                let answer = registries::latest(&client, &package).await;
                (package, answer)
            }
        })
        .buffer_unordered(PARALLEL)
        .collect()
        .await;
    let mut failed: Vec<String> = Vec::new();
    let mut behind: Vec<Outdated> = Vec::new();
    for (package, answer) in answers {
        let Ok(latest) = answer else {
            failed.push(format!("{} ({})", package.name, package.ecosystem.name()));
            continue;
        };
        let older = registries::compare(&package.version, &latest.version).is_lt();
        if older || latest.deprecated.is_some() {
            behind.push(Outdated {
                ecosystem: package.ecosystem,
                major: older && registries::major_behind(&package.version, &latest.version),
                latest: if older {
                    latest.version
                } else {
                    package.version.clone()
                },
                name: package.name,
                current: package.version,
                deprecated: latest.deprecated,
            });
        }
    }
    if !failed.is_empty() {
        failed.sort();
        notes.push(format!(
            "the registry gave no newest release for {}",
            failed.join(", ")
        ));
    }
    behind.sort_by(|a, b| (!a.major, a.ecosystem, &a.name).cmp(&(!b.major, b.ecosystem, &b.name)));
    behind
}

#[cfg(test)]
/// Tests for running an audit.
mod tests {
    use super::*;

    /// A fresh scratch folder named `name` under the build folder.
    fn scratch(name: &str) -> std::path::PathBuf {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../build/tests/omc-audit")
            .join(name);
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// A folder without lockfiles gives an empty report without asking any service, and its fingerprint changes when a lockfile appears.
    #[tokio::test]
    async fn nothing_to_audit() {
        let root = scratch("empty");
        let report = audit(&root).await.unwrap();
        assert_eq!(report, Report::default());
        let before = fingerprint(&root);
        assert_eq!(before, fingerprint(&root));
        std::fs::write(root.join("go.mod"), "module x\n").unwrap();
        assert_ne!(before, fingerprint(&root));
        let report = audit(&root).await.unwrap();
        assert_eq!(report.files, ["go.mod"]);
        assert_eq!(report.packages, 0);
    }

    /// Advisories rank by severity.
    #[test]
    fn severities_rank() {
        let advisory = |severity: &str| Advisory {
            id: String::new(),
            cves: Vec::new(),
            summary: String::new(),
            severity: severity.into(),
            fixed: Vec::new(),
        };
        assert!(advisory("CRITICAL").rank() < advisory("HIGH").rank());
        assert!(advisory("LOW").rank() < advisory("CVSS:3.1/AV:N").rank());
    }
}
