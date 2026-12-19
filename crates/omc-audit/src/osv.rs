//! Asking the OSV vulnerability database which packages have known advisories, and reading those advisories.

use std::collections::{BTreeMap, BTreeSet};

use futures_util::{StreamExt, stream};
use serde_json::{Value, json};

use crate::lockfiles::Package;
use crate::report::Advisory;

/// Where OSV answers.
const URL: &str = "https://api.osv.dev";

/// The most packages asked about in one batch request, OSV's own limit.
const BATCH: usize = 1000;

/// How many advisories are fetched at once.
const PARALLEL: usize = 16;

/// The longest summary kept, in characters.
const SUMMARY_LIMIT: usize = 200;

/// The advisories that affect each of `packages`, most severe first, by its index in `packages`; packages with none are absent.
///
/// # Errors
///
/// Returns the reason when OSV cannot be reached or answers with something unreadable; advisories whose details cannot be fetched are kept with their id alone.
pub(crate) async fn advisories(
    client: &reqwest::Client,
    packages: &[Package],
) -> Result<BTreeMap<usize, Vec<Advisory>>, String> {
    let mut ids_of: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for (chunk_index, chunk) in packages.chunks(BATCH).enumerate() {
        let queries: Vec<Value> = chunk
            .iter()
            .map(|package| {
                json!({
                    "package": { "name": package.name, "ecosystem": package.ecosystem.name() },
                    "version": package.version,
                })
            })
            .collect();
        let answer = post_json(
            client,
            &format!("{URL}/v1/querybatch"),
            &json!({ "queries": queries }),
        )
        .await?;
        let results = answer
            .get("results")
            .and_then(Value::as_array)
            .ok_or("OSV answered without results")?;
        for (offset, result) in results.iter().enumerate() {
            let ids: Vec<String> = result
                .get("vulns")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|vuln| vuln.get("id")?.as_str().map(str::to_owned))
                .collect();
            if !ids.is_empty() {
                ids_of.insert(chunk_index * BATCH + offset, ids);
            }
        }
    }
    let unique: BTreeSet<String> = ids_of.values().flatten().cloned().collect();
    let details: BTreeMap<String, Option<Value>> = stream::iter(unique)
        .map(|id: String| {
            let url = format!("{URL}/v1/vulns/{id}");
            let client = client.clone();
            async move {
                let detail = get_json(&client, &url).await.ok();
                (id, detail)
            }
        })
        .buffer_unordered(PARALLEL)
        .collect()
        .await;
    Ok(ids_of
        .into_iter()
        .map(|(index, ids)| {
            let package = &packages[index];
            let found = ids
                .iter()
                .filter_map(|id| match details.get(id).and_then(Option::as_ref) {
                    Some(detail) => advisory(id, detail, package),
                    None => Some(Advisory {
                        id: id.clone(),
                        cves: Vec::new(),
                        summary: String::new(),
                        severity: String::new(),
                        fixed: Vec::new(),
                    }),
                })
                .collect();
            (index, merged(found))
        })
        .filter(|(_, found)| !found.is_empty())
        .collect())
}

/// `found` most severe first, without the advisories that only repeat the CVEs of one kept before them, as when an ecosystem database republishes a GitHub advisory.
fn merged(mut found: Vec<Advisory>) -> Vec<Advisory> {
    found.sort_by(|a, b| (a.rank(), &a.id).cmp(&(b.rank(), &b.id)));
    let mut seen: BTreeSet<String> = BTreeSet::new();
    found.retain(|advisory| {
        let repeat =
            !advisory.cves.is_empty() && advisory.cves.iter().all(|cve| seen.contains(cve));
        seen.extend(advisory.cves.iter().cloned());
        !repeat
    });
    found
}

/// The first sentence of `text`, on one line, cut to [`SUMMARY_LIMIT`] characters.
fn short(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let sentence = line.find(". ").map_or(line.as_str(), |end| &line[..=end]);
    if sentence.chars().count() <= SUMMARY_LIMIT {
        return sentence.to_owned();
    }
    let cut: String = sentence.chars().take(SUMMARY_LIMIT - 1).collect();
    format!("{cut}…")
}

/// The advisory `detail`, OSV's record for `id`, as it bears on `package`; nothing when it was withdrawn.
fn advisory(id: &str, detail: &Value, package: &Package) -> Option<Advisory> {
    if detail.get("withdrawn").is_some_and(|w| !w.is_null()) {
        return None;
    }
    let mut cves: Vec<String> = detail
        .get("aliases")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|alias| alias.starts_with("CVE-"))
        .map(str::to_owned)
        .collect();
    if id.starts_with("CVE-") && !cves.iter().any(|cve| cve == id) {
        cves.insert(0, id.to_owned());
    }
    let summary = short(
        detail
            .get("summary")
            .and_then(Value::as_str)
            .or_else(|| detail.get("details").and_then(Value::as_str))
            .unwrap_or(""),
    );
    let severity = detail
        .pointer("/database_specific/severity")
        .and_then(Value::as_str)
        .map(str::to_uppercase)
        .or_else(|| {
            detail
                .get("severity")
                .and_then(Value::as_array)?
                .first()?
                .get("score")?
                .as_str()
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let mut fixed: Vec<String> = Vec::new();
    for version in detail
        .get("affected")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|affected| {
            affected
                .pointer("/package/name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.eq_ignore_ascii_case(&package.name))
        })
        .filter_map(|affected| affected.get("ranges")?.as_array())
        .flatten()
        .filter(|range| range.get("type").and_then(Value::as_str) != Some("GIT"))
        .filter_map(|range| range.get("events")?.as_array())
        .flatten()
        .filter_map(|event| event.get("fixed")?.as_str())
    {
        if !fixed.iter().any(|known| known == version) {
            fixed.push(version.to_owned());
        }
    }
    Some(Advisory {
        id: id.to_owned(),
        cves,
        summary,
        severity,
        fixed,
    })
}

/// Sends `body` to `url` as JSON and reads the JSON answer.
///
/// # Errors
///
/// Returns the reason when the request fails, the answer is not a success, or it is not JSON.
async fn post_json(client: &reqwest::Client, url: &str, body: &Value) -> Result<Value, String> {
    let response = client
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body.to_string())
        .send()
        .await
        .map_err(|error| format!("could not reach {url}: {error}"))?;
    read_json(response).await
}

/// Fetches `url` and reads its JSON answer.
///
/// # Errors
///
/// Returns the reason when the request fails, the answer is not a success, or it is not JSON.
pub(crate) async fn get_json(client: &reqwest::Client, url: &str) -> Result<Value, String> {
    let response = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|error| format!("could not reach {url}: {error}"))?;
    read_json(response).await
}

/// The JSON body of `response`.
///
/// # Errors
///
/// Returns the reason when the status is not a success or the body is not JSON.
async fn read_json(response: reqwest::Response) -> Result<Value, String> {
    let status = response.status();
    let url = response.url().to_string();
    let text = response
        .text()
        .await
        .map_err(|error| format!("could not read the answer of {url}: {error}"))?;
    if !status.is_success() {
        return Err(format!("{url} answered {status}"));
    }
    serde_json::from_str(&text)
        .map_err(|error| format!("{url} answered with unreadable JSON: {error}"))
}

#[cfg(test)]
/// Tests for reading advisories.
mod tests {
    use super::*;
    use crate::lockfiles::Ecosystem;

    /// An advisory's CVE aliases, rated severity and the fixes for this package alone are kept, and version-control fixes are not.
    #[test]
    fn advisories_are_read_for_their_package() {
        let detail = json!({
            "id": "GHSA-1",
            "aliases": ["CVE-2021-1", "OTHER-1"],
            "summary": "Prototype pollution. More words follow here.",
            "database_specific": { "severity": "high" },
            "affected": [
                { "package": { "name": "lodash", "ecosystem": "npm" },
                  "ranges": [
                      { "type": "SEMVER", "events": [{ "introduced": "0" }, { "fixed": "4.17.21" }] },
                      { "type": "GIT", "events": [{ "fixed": "abc123" }] }
                  ] },
                { "package": { "name": "lodash-es", "ecosystem": "npm" },
                  "ranges": [{ "events": [{ "fixed": "9" }] }] }
            ]
        });
        let package = Package {
            ecosystem: Ecosystem::Npm,
            name: "lodash".into(),
            version: "4.17.20".into(),
            direct: true,
        };
        let found = advisory("GHSA-1", &detail, &package).unwrap();
        assert_eq!(found.cves, ["CVE-2021-1"]);
        assert_eq!(found.severity, "HIGH");
        assert_eq!(found.fixed, ["4.17.21"]);
        assert_eq!(found.summary, "Prototype pollution.");
        let withdrawn = json!({ "withdrawn": "2024-01-01T00:00:00Z" });
        assert!(advisory("GHSA-1", &withdrawn, &package).is_none());
    }

    /// Advisories that repeat the CVEs of a more severe one are dropped; those without CVEs stay.
    #[test]
    fn repeats_are_merged() {
        let advisory = |id: &str, cve: Option<&str>, severity: &str| Advisory {
            id: id.into(),
            cves: cve.map(str::to_owned).into_iter().collect(),
            summary: String::new(),
            severity: severity.into(),
            fixed: Vec::new(),
        };
        let kept = merged(vec![
            advisory("PYSEC-1", Some("CVE-1"), "CVSS:3.1/AV:N"),
            advisory("GHSA-1", Some("CVE-1"), "HIGH"),
            advisory("RUSTSEC-1", None, ""),
        ]);
        let ids: Vec<&str> = kept.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["GHSA-1", "RUSTSEC-1"]);
    }
}
