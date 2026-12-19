//! Asking each package registry for the newest release of a package, to tell which dependencies are behind.

use std::cmp::Ordering;

use serde_json::Value;

use crate::lockfiles::{Ecosystem, Package};
use crate::osv::get_json;

/// What a registry says of a package's newest release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Latest {
    /// The newest stable version.
    pub(crate) version: String,
    /// Why the package is deprecated, when its registry says it is.
    pub(crate) deprecated: Option<String>,
}

/// `text` with the characters a URL path segment cannot hold percent-encoded.
fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// A Go module path as the module proxy spells it: each capital letter as `!` and the letter in lower case.
fn go_escape(module: &str) -> String {
    let mut out = String::with_capacity(module.len());
    for c in module.chars() {
        if c.is_ascii_uppercase() {
            out.push('!');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// The address of the registry document that names `package`'s newest release.
fn url(package: &Package) -> String {
    let name = &package.name;
    match package.ecosystem {
        Ecosystem::Crates => format!("https://crates.io/api/v1/crates/{}", encode(name)),
        Ecosystem::Npm => format!("https://registry.npmjs.org/{}/latest", encode(name)),
        Ecosystem::PyPi => format!("https://pypi.org/pypi/{}/json", encode(name)),
        Ecosystem::Go => format!("https://proxy.golang.org/{}/@latest", go_escape(name)),
        Ecosystem::RubyGems => format!(
            "https://rubygems.org/api/v1/versions/{}/latest.json",
            encode(name)
        ),
        Ecosystem::Packagist => format!("https://repo.packagist.org/p2/{name}.json"),
        Ecosystem::NuGet => format!(
            "https://api.nuget.org/v3-flatcontainer/{}/index.json",
            encode(&name.to_lowercase())
        ),
        Ecosystem::Maven => {
            let (group, artifact) = name.split_once(':').unwrap_or((name, name));
            format!(
                "https://search.maven.org/solrsearch/select?q=g:%22{}%22+AND+a:%22{}%22&rows=1&wt=json",
                encode(group),
                encode(artifact)
            )
        }
        Ecosystem::Pub => format!("https://pub.dev/api/packages/{}", encode(name)),
        Ecosystem::Hex => format!("https://hex.pm/api/packages/{}", encode(name)),
    }
}

/// Whether `version` is a prerelease, which is never offered as the newest.
fn prerelease(version: &str) -> bool {
    version.contains('-')
        || version
            .chars()
            .any(|c| c.is_ascii_alphabetic() && !matches!(c, 'v' | 'V'))
}

/// The newest release of a Packagist package named `name` in `document`, the registry's answer, with why it is abandoned when it is.
fn packagist_latest(name: &str, document: &Value) -> Option<Latest> {
    let pointer = format!("/packages/{}", name.replace('~', "~0").replace('/', "~1"));
    let newest = document
        .pointer(&pointer)?
        .as_array()?
        .iter()
        .find(|release| {
            release
                .get("version")
                .and_then(Value::as_str)
                .is_some_and(|v| !prerelease(v.trim_start_matches('v')))
        })?;
    let deprecated = match newest.get("abandoned") {
        Some(Value::String(instead)) => Some(format!("abandoned; use {instead}")),
        Some(Value::Bool(true)) => Some("abandoned".to_owned()),
        _ => None,
    };
    Some(Latest {
        version: newest
            .get("version")?
            .as_str()?
            .trim_start_matches('v')
            .to_owned(),
        deprecated,
    })
}

/// The newest release `document`, the registry's answer for `package`, names.
fn latest_in(package: &Package, document: &Value) -> Option<Latest> {
    let text = |pointer: &str| {
        document
            .pointer(pointer)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let flag = |pointer: &str, reason: &str| {
        document
            .pointer(pointer)
            .and_then(Value::as_bool)
            .filter(|set| *set)
            .map(|_| reason.to_owned())
    };
    let (version, deprecated) = match package.ecosystem {
        Ecosystem::Crates => (
            text("/crate/max_stable_version").or_else(|| text("/crate/max_version")),
            None,
        ),
        Ecosystem::Npm => (
            text("/version"),
            match document.get("deprecated") {
                Some(Value::String(reason)) => Some(reason.clone()),
                Some(Value::Bool(true)) => Some("deprecated".to_owned()),
                _ => None,
            },
        ),
        Ecosystem::PyPi => (
            text("/info/version"),
            flag("/info/yanked", "the newest release is yanked"),
        ),
        Ecosystem::Go => (text("/Version"), None),
        Ecosystem::RubyGems => (text("/version").filter(|v| v != "unknown"), None),
        Ecosystem::Packagist => return packagist_latest(&package.name, document),
        Ecosystem::NuGet => (
            document
                .get("versions")?
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .rfind(|v| !prerelease(v))
                .map(str::to_owned),
            None,
        ),
        Ecosystem::Maven => (text("/response/docs/0/latestVersion"), None),
        Ecosystem::Pub => (
            text("/latest/version"),
            flag("/isDiscontinued", "discontinued"),
        ),
        Ecosystem::Hex => (
            text("/latest_stable_version").or_else(|| text("/latest_version")),
            None,
        ),
    };
    version.map(|version| Latest {
        version,
        deprecated,
    })
}

/// What `package`'s registry says of its newest release.
///
/// # Errors
///
/// Returns the reason when the registry cannot be reached, does not know the package, or answers with something unreadable.
pub(crate) async fn latest(client: &reqwest::Client, package: &Package) -> Result<Latest, String> {
    let address = url(package);
    let document = get_json(client, &address).await?;
    latest_in(package, &document).ok_or_else(|| format!("{address} gave no version"))
}

/// The numeric parts of `version`, such as `[1, 2, 3]` for `v1.2.3-beta`.
fn parts(version: &str) -> Vec<u64> {
    version
        .trim_start_matches(['v', 'V'])
        .split(['-', '+'])
        .next()
        .unwrap_or("")
        .split('.')
        .map(|part| {
            part.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse()
                .unwrap_or(0)
        })
        .collect()
}

/// How `current` compares with `latest`, part by part, with missing parts counted as zero.
pub(crate) fn compare(current: &str, latest: &str) -> Ordering {
    let (a, b) = (parts(current), parts(latest));
    (0..a.len().max(b.len()))
        .map(|at| a.get(at).unwrap_or(&0).cmp(b.get(at).unwrap_or(&0)))
        .find(|order| order.is_ne())
        .unwrap_or(Ordering::Equal)
}

/// Whether going from `current` to `latest` crosses a breaking release: the first part differs, or for `0.x` the second.
pub(crate) fn major_behind(current: &str, latest: &str) -> bool {
    let (a, b) = (parts(current), parts(latest));
    let part = |v: &[u64], at: usize| v.get(at).copied().unwrap_or(0);
    part(&a, 0) != part(&b, 0) || (part(&a, 0) == 0 && part(&a, 1) != part(&b, 1))
}

#[cfg(test)]
/// Tests for reading registry answers and comparing versions.
mod tests {
    use super::*;
    use serde_json::json;

    /// A package of `ecosystem` called `name` at `version`.
    fn package(ecosystem: Ecosystem, name: &str, version: &str) -> Package {
        Package {
            ecosystem,
            name: name.into(),
            version: version.into(),
            direct: true,
        }
    }

    /// Versions compare by their numbers, and breaking distance follows the first part, or the second below 1.0.
    #[test]
    fn versions_compare() {
        assert_eq!(compare("1.2.3", "1.10.0"), Ordering::Less);
        assert_eq!(compare("v1.2", "1.2.0"), Ordering::Equal);
        assert!(major_behind("1.9.0", "2.0.0"));
        assert!(!major_behind("1.2.0", "1.9.0"));
        assert!(major_behind("0.3.1", "0.4.0"));
        assert!(!major_behind("0.3.1", "0.3.9"));
    }

    /// Each registry's answer gives its newest version and any deprecation.
    #[test]
    fn registry_answers_are_read() {
        let npm = json!({ "version": "2.0.0", "deprecated": "use other" });
        assert_eq!(
            latest_in(&package(Ecosystem::Npm, "a", "1.0.0"), &npm),
            Some(Latest {
                version: "2.0.0".into(),
                deprecated: Some("use other".into())
            })
        );
        let nuget = json!({ "versions": ["1.0.0", "2.0.0", "3.0.0-beta"] });
        assert_eq!(
            latest_in(&package(Ecosystem::NuGet, "A", "1.0.0"), &nuget)
                .unwrap()
                .version,
            "2.0.0"
        );
        let packagist = json!({ "packages": { "a/b": [{ "version": "v3.0.0-RC1" }, { "version": "v2.1.0", "abandoned": "c/d" }] } });
        assert_eq!(
            latest_in(&package(Ecosystem::Packagist, "a/b", "1.0.0"), &packagist),
            Some(Latest {
                version: "2.1.0".into(),
                deprecated: Some("abandoned; use c/d".into())
            })
        );
        assert_eq!(
            go_escape("github.com/BurntSushi/toml"),
            "github.com/!burnt!sushi/toml"
        );
        assert_eq!(
            url(&package(Ecosystem::Npm, "@babel/core", "1")),
            "https://registry.npmjs.org/%40babel%2Fcore/latest"
        );
    }
}
