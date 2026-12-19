//! Finding the lockfiles of a project and reading the exact package versions they pin.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use ignore::WalkBuilder;
use serde_json::Value;

/// How deep below the folder audited lockfiles are looked for.
const MAX_DEPTH: usize = 8;

/// Folders never searched for lockfiles: installed dependencies and build output hold copies of other projects' files.
const SKIPPED_DIRS: [&str; 7] = [
    "node_modules",
    "vendor",
    "target",
    ".venv",
    "venv",
    "site-packages",
    ".git",
];

/// A package registry.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum Ecosystem {
    /// Rust's crates.io.
    Crates,
    /// JavaScript's npm registry, also used by Yarn, pnpm and Bun.
    Npm,
    /// Python's package index.
    PyPi,
    /// Go modules.
    Go,
    /// Ruby gems.
    RubyGems,
    /// PHP's Composer packages.
    Packagist,
    /// .NET packages.
    NuGet,
    /// Java and Kotlin packages from Maven repositories.
    Maven,
    /// Dart and Flutter packages.
    Pub,
    /// Elixir and Erlang packages.
    Hex,
}

impl Ecosystem {
    /// The name the OSV database gives the ecosystem, such as `crates.io` or `PyPI`, which is also how it is shown.
    pub fn name(self) -> &'static str {
        match self {
            Ecosystem::Crates => "crates.io",
            Ecosystem::Npm => "npm",
            Ecosystem::PyPi => "PyPI",
            Ecosystem::Go => "Go",
            Ecosystem::RubyGems => "RubyGems",
            Ecosystem::Packagist => "Packagist",
            Ecosystem::NuGet => "NuGet",
            Ecosystem::Maven => "Maven",
            Ecosystem::Pub => "Pub",
            Ecosystem::Hex => "Hex",
        }
    }
}

/// One package at one version, as a lockfile pins it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Package {
    /// The registry it comes from.
    pub(crate) ecosystem: Ecosystem,
    /// Its name in that registry.
    pub(crate) name: String,
    /// The exact version in use.
    pub(crate) version: String,
    /// Whether the project names it itself, rather than getting it through another package.
    pub(crate) direct: bool,
}

/// What reading one lockfile gave.
#[derive(Debug, Default)]
pub(crate) struct Read {
    /// The packages it pins.
    pub(crate) packages: Vec<Package>,
    /// What could not be read and why.
    pub(crate) notes: Vec<String>,
}

/// A lockfile that was found, with what was read from it.
#[derive(Debug)]
pub(crate) struct Found {
    /// The file.
    pub(crate) path: PathBuf,
    /// What it pins.
    pub(crate) read: Read,
}

/// The kinds of file read, by file name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// `Cargo.lock`.
    Cargo,
    /// `package-lock.json` or `npm-shrinkwrap.json`.
    NpmLock,
    /// `yarn.lock`, classic or Berry.
    Yarn,
    /// `pnpm-lock.yaml`.
    Pnpm,
    /// `bun.lock`, Bun's text lockfile.
    Bun,
    /// `bun.lockb`, Bun's old binary lockfile, which cannot be read.
    BunBinary,
    /// `requirements.txt` and its variants.
    Requirements,
    /// `poetry.lock`, `uv.lock` or `pdm.lock`.
    PythonToml,
    /// `Pipfile.lock`.
    Pipfile,
    /// `go.mod`.
    GoMod,
    /// `Gemfile.lock`.
    Gemfile,
    /// `composer.lock`.
    Composer,
    /// NuGet's `packages.lock.json`.
    NuGet,
    /// `gradle.lockfile`.
    Gradle,
    /// `pubspec.lock`.
    Pubspec,
    /// `mix.lock`.
    Mix,
}

/// The kind of file `name` is, when it is one that is read.
fn kind(name: &str) -> Option<Kind> {
    Some(match name {
        "Cargo.lock" => Kind::Cargo,
        "package-lock.json" | "npm-shrinkwrap.json" => Kind::NpmLock,
        "yarn.lock" => Kind::Yarn,
        "pnpm-lock.yaml" => Kind::Pnpm,
        "bun.lock" => Kind::Bun,
        "bun.lockb" => Kind::BunBinary,
        "poetry.lock" | "uv.lock" | "pdm.lock" => Kind::PythonToml,
        "Pipfile.lock" => Kind::Pipfile,
        "go.mod" => Kind::GoMod,
        "Gemfile.lock" => Kind::Gemfile,
        "composer.lock" => Kind::Composer,
        "packages.lock.json" => Kind::NuGet,
        "gradle.lockfile" => Kind::Gradle,
        "pubspec.lock" => Kind::Pubspec,
        "mix.lock" => Kind::Mix,
        name if name.ends_with(".txt") && name.starts_with("requirements") => Kind::Requirements,
        _ => return None,
    })
}

/// Every lockfile under `root`, honouring ignore files and leaving out installed dependencies, sorted by path.
pub(crate) fn locate(root: &Path) -> Vec<PathBuf> {
    let mut walker = WalkBuilder::new(root);
    walker
        .max_depth(Some(MAX_DEPTH))
        .hidden(true)
        .filter_entry(|entry| {
            !(entry.file_type().is_some_and(|kind| kind.is_dir())
                && SKIPPED_DIRS.contains(&entry.file_name().to_string_lossy().as_ref()))
        });
    let mut paths: Vec<PathBuf> = walker
        .build()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
        .filter(|entry| kind(&entry.file_name().to_string_lossy()).is_some())
        .map(ignore::DirEntry::into_path)
        .collect();
    paths.sort();
    paths
}

/// Finds every lockfile under `root` and reads each.
pub(crate) fn scan(root: &Path) -> Vec<Found> {
    locate(root)
        .into_iter()
        .filter_map(|path| {
            let kind = kind(&path.file_name()?.to_string_lossy())?;
            Some(Found {
                read: read_file(&path, kind),
                path,
            })
        })
        .collect()
}

/// Reads the file at `path`, of kind `kind`.
fn read_file(path: &Path, kind: Kind) -> Read {
    if kind == Kind::BunBinary {
        return Read {
            packages: Vec::new(),
            notes: vec![
                "bun.lockb is binary and cannot be read; run `bun install --save-text-lockfile` to write bun.lock".to_owned(),
            ],
        };
    }
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            return Read {
                packages: Vec::new(),
                notes: vec![format!("could not read it: {error}")],
            };
        }
    };
    let folder = path.parent().unwrap_or(Path::new("."));
    let outcome = match kind {
        Kind::Cargo => cargo(&text),
        Kind::NpmLock => npm_lock(&text, &npm_direct(folder)),
        Kind::Yarn => Ok(yarn(&text, &npm_direct(folder))),
        Kind::Pnpm => Ok(pnpm(&text, &npm_direct(folder))),
        Kind::Bun => bun(&text, &npm_direct(folder)),
        Kind::Requirements => Ok(requirements(&text)),
        Kind::PythonToml => python_toml(&text, &python_direct(folder)),
        Kind::Pipfile => pipfile(&text, &python_direct(folder)),
        Kind::GoMod => Ok(go_mod(&text)),
        Kind::Gemfile => Ok(gemfile(&text)),
        Kind::Composer => composer(&text, &composer_direct(folder)),
        Kind::NuGet => nuget(&text),
        Kind::Gradle => Ok(gradle(&text)),
        Kind::Pubspec => Ok(pubspec(&text)),
        Kind::Mix => Ok(mix(&text)),
        Kind::BunBinary => Ok(Read::default()),
    };
    outcome.unwrap_or_else(|reason| Read {
        packages: Vec::new(),
        notes: vec![format!("could not parse it: {reason}")],
    })
}

/// What was read: `packages` and no notes.
fn read(packages: Vec<Package>) -> Read {
    Read {
        packages,
        notes: Vec::new(),
    }
}

/// A package of `ecosystem` named `name` at `version`, direct when `direct` holds.
fn package(ecosystem: Ecosystem, name: &str, version: &str, direct: bool) -> Package {
    Package {
        ecosystem,
        name: name.to_owned(),
        version: version.to_owned(),
        direct,
    }
}

/// The packages a `Cargo.lock` pins from a registry; those the workspace's own packages depend on are direct.
///
/// # Errors
///
/// Returns the reason when the text is not TOML.
fn cargo(text: &str) -> Result<Read, String> {
    let lock: toml::Table = toml::from_str(text).map_err(|error| error.to_string())?;
    let entries = lock
        .get("package")
        .and_then(toml::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let direct: BTreeSet<String> = entries
        .iter()
        .filter(|entry| entry.get("source").is_none())
        .flat_map(|entry| {
            entry
                .get("dependencies")
                .and_then(toml::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(toml::Value::as_str)
                .filter_map(|spec| spec.split_whitespace().next().map(str::to_owned))
        })
        .collect();
    Ok(read(
        entries
            .iter()
            .filter(|entry| {
                entry
                    .get("source")
                    .and_then(toml::Value::as_str)
                    .is_some_and(|source| {
                        source.starts_with("registry+") || source.starts_with("sparse+")
                    })
            })
            .filter_map(|entry| {
                let name = entry.get("name")?.as_str()?;
                let version = entry.get("version")?.as_str()?;
                Some(package(
                    Ecosystem::Crates,
                    name,
                    version,
                    direct.contains(name),
                ))
            })
            .collect(),
    ))
}

/// The keys of the objects under `sections` of the JSON file at `path`; empty when it cannot be read.
fn json_keys(path: &Path, sections: &[&str]) -> BTreeSet<String> {
    let Some(manifest) = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    else {
        return BTreeSet::new();
    };
    sections
        .iter()
        .filter_map(|key| manifest.get(key)?.as_object())
        .flat_map(|names| names.keys().cloned())
        .collect()
}

/// The names of the dependencies the `package.json` in `folder` declares, of every kind; empty when there is none.
fn npm_direct(folder: &Path) -> BTreeSet<String> {
    json_keys(
        &folder.join("package.json"),
        &[
            "dependencies",
            "devDependencies",
            "optionalDependencies",
            "peerDependencies",
        ],
    )
}

/// The packages an npm `package-lock.json` pins, in its current form or the first; `direct` names the project's own dependencies.
///
/// # Errors
///
/// Returns the reason when the text is not JSON.
fn npm_lock(text: &str, direct: &BTreeSet<String>) -> Result<Read, String> {
    let lock: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let mut packages = Vec::new();
    if let Some(entries) = lock.get("packages").and_then(Value::as_object) {
        for (key, entry) in entries {
            let Some((_, name)) = key.rsplit_once("node_modules/") else {
                continue;
            };
            if entry.get("link").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let name = entry.get("name").and_then(Value::as_str).unwrap_or(name);
            if let Some(version) = entry.get("version").and_then(Value::as_str) {
                let top = key == &format!("node_modules/{name}");
                packages.push(package(
                    Ecosystem::Npm,
                    name,
                    version,
                    top && direct.contains(name),
                ));
            }
        }
    } else if let Some(entries) = lock.get("dependencies").and_then(Value::as_object) {
        npm_lock_v1(entries, direct, true, &mut packages);
    }
    Ok(read(packages))
}

/// Adds to `packages` the packages of `entries`, the nested `dependencies` of a first-form npm lockfile, and those below them; `top` says whether `entries` is the outermost level, where `direct` names the project's own.
fn npm_lock_v1(
    entries: &serde_json::Map<String, Value>,
    direct: &BTreeSet<String>,
    top: bool,
    packages: &mut Vec<Package>,
) {
    for (name, entry) in entries {
        if let Some(version) = entry.get("version").and_then(Value::as_str)
            && !version.starts_with("file:")
        {
            packages.push(package(
                Ecosystem::Npm,
                name,
                version,
                top && direct.contains(name),
            ));
        }
        if let Some(nested) = entry.get("dependencies").and_then(Value::as_object) {
            npm_lock_v1(nested, direct, false, packages);
        }
    }
}

/// The name in an npm specifier such as `@scope/name@^1.0.0` or `name@npm:1.2.3`: everything before the `@` that is not its first character.
fn npm_spec_name(spec: &str) -> &str {
    let spec = spec.trim().trim_matches('"');
    match spec[1.min(spec.len())..].find('@') {
        Some(at) => &spec[..at + 1],
        None => spec,
    }
}

/// The packages a `yarn.lock` pins, classic or Berry; `direct` names the project's own dependencies.
fn yarn(text: &str, direct: &BTreeSet<String>) -> Read {
    let mut packages = Vec::new();
    let mut name: Option<String> = None;
    for line in text.lines() {
        if !line.starts_with(' ') && line.ends_with(':') && !line.starts_with('#') {
            let first = line.trim_end_matches(':').split(',').next().unwrap_or("");
            let first = first.trim().trim_matches('"');
            let local = first == "__metadata"
                || ["@workspace:", "@file:", "@link:", "@portal:", "@patch:"]
                    .iter()
                    .any(|protocol| first.contains(protocol));
            name = Some(npm_spec_name(first).to_owned()).filter(|n| !n.is_empty() && !local);
            continue;
        }
        let trimmed = line.trim();
        let version = trimmed
            .strip_prefix("version ")
            .or_else(|| trimmed.strip_prefix("version: "));
        if let (Some(version), Some(current)) = (version, name.take()) {
            let version = version.trim().trim_matches('"');
            let is_direct = direct.contains(&current);
            packages.push(package(Ecosystem::Npm, &current, version, is_direct));
        }
    }
    dedupe(&mut packages);
    read(packages)
}

/// The name and version a key of the `packages` section of a `pnpm-lock.yaml` names, in its fifth form (`/name/1.0.0_peer`) or a later one (`name@1.0.0(peer)`).
fn pnpm_key(line: &str) -> Option<(&str, &str)> {
    let key = line
        .trim()
        .trim_end_matches(':')
        .trim_matches(|c| c == '\'' || c == '"');
    let key = key.strip_prefix('/').unwrap_or(key);
    let key = key.split('(').next().unwrap_or(key);
    let slashed = key
        .rsplit_once('/')
        .map(|(name, rest)| (name, rest.split('_').next().unwrap_or(rest)))
        .filter(|(_, version)| version.starts_with(|c: char| c.is_ascii_digit()));
    let (name, version) = match slashed {
        Some(split) => split,
        None => {
            let name = npm_spec_name(key);
            (name, key.get(name.len() + 1..)?)
        }
    };
    version
        .starts_with(|c: char| c.is_ascii_digit())
        .then_some((name, version))
}

/// The packages a `pnpm-lock.yaml` pins, in any of its forms; `direct` names the project's own dependencies.
fn pnpm(text: &str, direct: &BTreeSet<String>) -> Read {
    let mut packages = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        if !line.starts_with(' ') && !line.is_empty() {
            inside = line.trim_end() == "packages:";
            continue;
        }
        if !inside || !line.starts_with("  ") || line.starts_with("   ") {
            continue;
        }
        if let Some((name, version)) = pnpm_key(line) {
            packages.push(package(
                Ecosystem::Npm,
                name,
                version,
                direct.contains(name),
            ));
        }
    }
    dedupe(&mut packages);
    read(packages)
}

/// `text`, JSON with trailing commas as Bun writes it, made plain JSON.
fn without_trailing_commas(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;
    let chars: Vec<char> = text.chars().collect();
    for (at, &c) in chars.iter().enumerate() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        if c == '"' {
            in_string = true;
        }
        let closes = chars[at + 1..]
            .iter()
            .find(|next| !next.is_whitespace())
            .is_some_and(|next| *next == '}' || *next == ']');
        if c == ',' && closes {
            continue;
        }
        out.push(c);
    }
    out
}

/// The packages Bun's text `bun.lock` pins; `direct` names the project's own dependencies.
///
/// # Errors
///
/// Returns the reason when the text is not JSON once its trailing commas are gone.
fn bun(text: &str, direct: &BTreeSet<String>) -> Result<Read, String> {
    let lock: Value =
        serde_json::from_str(&without_trailing_commas(text)).map_err(|error| error.to_string())?;
    let mut packages = Vec::new();
    for entry in lock
        .get("packages")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|entries| entries.values())
    {
        let Some(spec) = entry.get(0).and_then(Value::as_str) else {
            continue;
        };
        let name = npm_spec_name(spec);
        let Some(version) = spec.get(name.len() + 1..) else {
            continue;
        };
        if version.starts_with(|c: char| c.is_ascii_digit()) {
            packages.push(package(
                Ecosystem::Npm,
                name,
                version,
                direct.contains(name),
            ));
        }
    }
    dedupe(&mut packages);
    Ok(read(packages))
}

/// `name` as Python's packaging normalizes it: lower case, with runs of `-`, `_` and `.` made one `-`.
fn python_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.trim().chars() {
        if matches!(c, '-' | '_' | '.') {
            if !out.ends_with('-') {
                out.push('-');
            }
        } else {
            out.push(c.to_ascii_lowercase());
        }
    }
    out
}

/// The name a PEP 508 requirement such as `requests[socks]>=2; python_version>"3"` names.
fn requirement_name(spec: &str) -> &str {
    let end = spec
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        .unwrap_or(spec.len());
    &spec[..end]
}

/// The packages a pip requirements file pins with `==`; the rest are counted in a note, since they name no single version.
fn requirements(text: &str) -> Read {
    let mut packages = Vec::new();
    let mut loose = 0;
    for line in text.lines() {
        let line = line.split(" #").next().unwrap_or(line).trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('-') {
            continue;
        }
        let spec = line.split(';').next().unwrap_or(line).trim();
        let name = requirement_name(spec);
        let pinned = spec[name.len()..]
            .split_once("==")
            .map(|(_, version)| version.split([',', ' ']).next().unwrap_or("").trim());
        match pinned.filter(|version| !version.is_empty() && !name.is_empty()) {
            Some(version) => {
                packages.push(package(Ecosystem::PyPi, &python_name(name), version, true));
            }
            None => loose += 1,
        }
    }
    let mut found = read(packages);
    if loose > 0 {
        found.notes.push(format!(
            "{loose} requirements not pinned with == were not checked"
        ));
    }
    found
}

/// The normalized names of the dependencies the `pyproject.toml` in `folder` declares, as PEP 621, PEP 735 or Poetry write them; empty when there is none.
fn python_direct(folder: &Path) -> BTreeSet<String> {
    let Some(project) = std::fs::read_to_string(folder.join("pyproject.toml"))
        .ok()
        .and_then(|text| toml::from_str::<toml::Table>(&text).ok())
    else {
        return BTreeSet::new();
    };
    let mut lists: Vec<&toml::Value> = Vec::new();
    let pep621 = project.get("project");
    lists.extend(pep621.and_then(|p| p.get("dependencies")));
    for table in [
        pep621.and_then(|p| p.get("optional-dependencies")),
        project.get("dependency-groups"),
    ]
    .into_iter()
    .flatten()
    .filter_map(toml::Value::as_table)
    {
        lists.extend(table.values());
    }
    let mut names: BTreeSet<String> = lists
        .into_iter()
        .filter_map(toml::Value::as_array)
        .flatten()
        .filter_map(toml::Value::as_str)
        .map(|spec| python_name(requirement_name(spec)))
        .collect();
    let poetry = project.get("tool").and_then(|tool| tool.get("poetry"));
    let mut tables: Vec<&toml::Value> = Vec::new();
    tables.extend(poetry.and_then(|p| p.get("dependencies")));
    tables.extend(poetry.and_then(|p| p.get("dev-dependencies")));
    for group in poetry
        .and_then(|p| p.get("group"))
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(|groups| groups.values())
    {
        tables.extend(group.get("dependencies"));
    }
    for table in tables.into_iter().filter_map(toml::Value::as_table) {
        names.extend(
            table
                .keys()
                .filter(|name| *name != "python")
                .map(|name| python_name(name)),
        );
    }
    names
}

/// Whether `entry`, a package of a Python TOML lockfile, comes from a package index rather than a folder, a file or version control.
fn from_index(entry: &toml::Value) -> bool {
    let Some(source) = entry.get("source").and_then(toml::Value::as_table) else {
        return true;
    };
    let local = ["editable", "virtual", "directory", "path", "git", "url"]
        .iter()
        .any(|key| source.contains_key(*key));
    let other = source
        .get("type")
        .and_then(toml::Value::as_str)
        .is_some_and(|kind| matches!(kind, "directory" | "file" | "git" | "url"));
    !local && !other
}

/// The packages a `poetry.lock`, `uv.lock` or `pdm.lock` pins from an index; `direct` names the project's own dependencies.
///
/// # Errors
///
/// Returns the reason when the text is not TOML.
fn python_toml(text: &str, direct: &BTreeSet<String>) -> Result<Read, String> {
    let lock: toml::Table = toml::from_str(text).map_err(|error| error.to_string())?;
    Ok(read(
        lock.get("package")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter(|entry| from_index(entry))
            .filter_map(|entry| {
                let name = python_name(entry.get("name")?.as_str()?);
                let version = entry.get("version")?.as_str()?;
                let is_direct = direct.contains(&name);
                Some(package(Ecosystem::PyPi, &name, version, is_direct))
            })
            .collect(),
    ))
}

/// The packages a `Pipfile.lock` pins, for use and for development; `direct` names the project's own dependencies.
///
/// # Errors
///
/// Returns the reason when the text is not JSON.
fn pipfile(text: &str, direct: &BTreeSet<String>) -> Result<Read, String> {
    let lock: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    Ok(read(
        ["default", "develop"]
            .iter()
            .filter_map(|section| lock.get(section)?.as_object())
            .flatten()
            .filter_map(|(name, entry)| {
                let version = entry.get("version")?.as_str()?.strip_prefix("==")?;
                let name = python_name(name);
                let is_direct = direct.contains(&name);
                Some(package(Ecosystem::PyPi, &name, version, is_direct))
            })
            .collect(),
    ))
}

/// The modules a `go.mod` requires; those marked `// indirect` are not direct.
fn go_mod(text: &str) -> Read {
    let mut packages = Vec::new();
    let mut block = false;
    for line in text.lines() {
        let line = line.trim();
        let spec = if block {
            if line.starts_with(')') {
                block = false;
                continue;
            }
            line
        } else if line.starts_with("require (") {
            block = true;
            continue;
        } else if let Some(spec) = line.strip_prefix("require ") {
            spec
        } else {
            continue;
        };
        let indirect = spec.contains("// indirect");
        let mut words = spec.split_whitespace();
        if let (Some(module), Some(version)) = (words.next(), words.next())
            && !module.starts_with("//")
        {
            packages.push(package(Ecosystem::Go, module, version, !indirect));
        }
    }
    read(packages)
}

/// The gems a `Gemfile.lock` pins from a gem server; those under `DEPENDENCIES` are direct.
fn gemfile(text: &str) -> Read {
    let mut direct = BTreeSet::new();
    let mut specs = Vec::new();
    let mut section = "";
    for line in text.lines() {
        if !line.starts_with(' ') {
            section = line.trim();
        } else if section == "DEPENDENCIES" {
            if let Some(name) = line.split_whitespace().next() {
                direct.insert(name.trim_end_matches('!').to_owned());
            }
        } else if section == "GEM"
            && line.starts_with("    ")
            && !line.starts_with("     ")
            && let Some((name, rest)) = line.trim().split_once(" (")
        {
            let version = rest.trim_end_matches(')');
            specs.push((name, version.split('-').next().unwrap_or(version)));
        }
    }
    let mut packages: Vec<Package> = specs
        .into_iter()
        .map(|(name, version)| package(Ecosystem::RubyGems, name, version, direct.contains(name)))
        .collect();
    dedupe(&mut packages);
    read(packages)
}

/// The names the `composer.json` in `folder` requires; empty when there is none.
fn composer_direct(folder: &Path) -> BTreeSet<String> {
    json_keys(&folder.join("composer.json"), &["require", "require-dev"])
}

/// The packages a `composer.lock` pins, for use and for development; `direct` names the project's own requirements.
///
/// # Errors
///
/// Returns the reason when the text is not JSON.
fn composer(text: &str, direct: &BTreeSet<String>) -> Result<Read, String> {
    let lock: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    Ok(read(
        ["packages", "packages-dev"]
            .iter()
            .filter_map(|section| lock.get(section)?.as_array())
            .flatten()
            .filter_map(|entry| {
                let name = entry.get("name")?.as_str()?;
                let version = entry.get("version")?.as_str()?;
                let version = version.strip_prefix('v').unwrap_or(version);
                version
                    .starts_with(|c: char| c.is_ascii_digit())
                    .then(|| package(Ecosystem::Packagist, name, version, direct.contains(name)))
            })
            .collect(),
    ))
}

/// The packages a NuGet `packages.lock.json` resolves, for every target framework; projects of the solution are left out.
///
/// # Errors
///
/// Returns the reason when the text is not JSON.
fn nuget(text: &str) -> Result<Read, String> {
    let lock: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let mut packages: Vec<Package> = lock
        .get("dependencies")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|frameworks| frameworks.values())
        .filter_map(Value::as_object)
        .flatten()
        .filter_map(|(name, entry)| {
            let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
            if kind == "Project" {
                return None;
            }
            let version = entry.get("resolved")?.as_str()?;
            Some(package(Ecosystem::NuGet, name, version, kind == "Direct"))
        })
        .collect();
    dedupe(&mut packages);
    Ok(read(packages))
}

/// The packages a Gradle `gradle.lockfile` pins, named `group:artifact`.
fn gradle(text: &str) -> Read {
    let mut packages: Vec<Package> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#') && !line.starts_with("empty="))
        .filter_map(|line| {
            let mut parts = line.split('=').next()?.split(':');
            let (group, artifact, version) = (parts.next()?, parts.next()?, parts.next()?);
            let name = format!("{group}:{artifact}");
            Some(package(Ecosystem::Maven, &name, version, false))
        })
        .collect();
    dedupe(&mut packages);
    read(packages)
}

/// The packages a Dart `pubspec.lock` pins from pub.dev; those marked `direct` are direct.
fn pubspec(text: &str) -> Read {
    let mut packages = Vec::new();
    let mut inside = false;
    let mut name = String::new();
    let mut direct = false;
    let mut hosted = false;
    for line in text.lines() {
        if !line.starts_with(' ') && !line.is_empty() {
            inside = line.trim_end() == "packages:";
            continue;
        }
        if !inside {
            continue;
        }
        let trimmed = line.trim();
        if line.starts_with("  ") && !line.starts_with("   ") {
            name = trimmed.trim_end_matches(':').trim_matches('"').to_owned();
            direct = false;
            hosted = false;
        } else if let Some(kind) = trimmed.strip_prefix("dependency: ") {
            direct = kind.trim_matches('"').starts_with("direct");
        } else if let Some(source) = trimmed.strip_prefix("source: ") {
            hosted = source.trim_matches('"') == "hosted";
        } else if let Some(version) = trimmed.strip_prefix("version: ")
            && hosted
            && !name.is_empty()
        {
            packages.push(package(
                Ecosystem::Pub,
                &name,
                version.trim_matches('"'),
                direct,
            ));
        }
    }
    read(packages)
}

/// The packages an Elixir `mix.lock` pins from Hex.
fn mix(text: &str) -> Read {
    read(
        text.lines()
            .filter_map(|line| {
                let (_, rest) = line.split_once("{:hex, :")?;
                let (name, rest) = rest.split_once(',')?;
                let version = rest.split('"').nth(1)?;
                Some(package(Ecosystem::Hex, name.trim(), version, false))
            })
            .collect(),
    )
}

/// Removes from `packages` repeats of the same package at the same version, keeping it direct when any repeat was.
fn dedupe(packages: &mut Vec<Package>) {
    packages
        .sort_by(|a, b| (&a.name, &a.version, !a.direct).cmp(&(&b.name, &b.version, !b.direct)));
    packages.dedup_by(|later, kept| later.name == kept.name && later.version == kept.version);
}

#[cfg(test)]
/// Tests for reading lockfiles.
mod tests {
    use super::*;

    /// The name, version and directness of each package, for comparing.
    fn shown(read: &Read) -> Vec<(String, String, bool)> {
        read.packages
            .iter()
            .map(|p| (p.name.clone(), p.version.clone(), p.direct))
            .collect()
    }

    /// A tuple for a package named `name` at `version`, direct when `direct` holds.
    fn row(name: &str, version: &str, direct: bool) -> (String, String, bool) {
        (name.to_owned(), version.to_owned(), direct)
    }

    /// Cargo.lock keeps registry packages, leaves out the workspace and git ones, and marks the workspace's own dependencies direct.
    #[test]
    fn cargo_lock() {
        let text = r#"
version = 4
[[package]]
name = "app"
version = "0.1.0"
dependencies = ["serde", "time 0.3.1"]
[[package]]
name = "serde"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
[[package]]
name = "itoa"
version = "1.0.1"
source = "registry+https://github.com/rust-lang/crates.io-index"
[[package]]
name = "time"
version = "0.3.1"
source = "registry+https://github.com/rust-lang/crates.io-index"
[[package]]
name = "forked"
version = "0.1.0"
source = "git+https://example.com/forked"
"#;
        assert_eq!(
            shown(&cargo(text).unwrap()),
            [
                row("serde", "1.0.0", true),
                row("itoa", "1.0.1", false),
                row("time", "0.3.1", true)
            ]
        );
    }

    /// package-lock.json reads nested and scoped packages, skips links and the root, and reads the first form too.
    #[test]
    fn npm_lockfile() {
        let text = r#"{"lockfileVersion":3,"packages":{
            "":{"name":"app","version":"1.0.0"},
            "node_modules/lodash":{"version":"4.17.20"},
            "node_modules/@babel/core":{"version":"7.0.0"},
            "node_modules/a/node_modules/lodash":{"version":"3.0.0"},
            "node_modules/local":{"link":true}
        }}"#;
        let direct = BTreeSet::from(["lodash".to_owned()]);
        let mut rows = shown(&npm_lock(text, &direct).unwrap());
        rows.sort();
        assert_eq!(
            rows,
            [
                row("@babel/core", "7.0.0", false),
                row("lodash", "3.0.0", false),
                row("lodash", "4.17.20", true)
            ]
        );
        let old = r#"{"lockfileVersion":1,"dependencies":{"a":{"version":"1.0.0","dependencies":{"b":{"version":"2.0.0"}}}}}"#;
        let direct = BTreeSet::from(["a".to_owned()]);
        assert_eq!(
            shown(&npm_lock(old, &direct).unwrap()),
            [row("a", "1.0.0", true), row("b", "2.0.0", false)]
        );
    }

    /// yarn.lock reads the classic and the Berry forms and skips workspaces and metadata.
    #[test]
    fn yarn_lockfiles() {
        let classic = "# yarn lockfile v1\n\n\"@babel/code-frame@^7.0.0\", \"@babel/code-frame@^7.10.4\":\n  version \"7.12.13\"\n  resolved \"x\"\n\nlodash@^4.17.0:\n  version \"4.17.20\"\n";
        let direct = BTreeSet::from(["lodash".to_owned()]);
        assert_eq!(
            shown(&yarn(classic, &direct)),
            [
                row("@babel/code-frame", "7.12.13", false),
                row("lodash", "4.17.20", true)
            ]
        );
        let berry = "__metadata:\n  version: 6\n\n\"app@workspace:.\":\n  version: 0.0.0-use.local\n\n\"lodash@npm:^4.17.21\":\n  version: 4.17.21\n  resolution: \"lodash@npm:4.17.21\"\n";
        assert_eq!(
            shown(&yarn(berry, &direct)),
            [row("lodash", "4.17.21", true)]
        );
    }

    /// pnpm-lock.yaml reads its fifth, sixth and ninth forms, dropping peer suffixes.
    #[test]
    fn pnpm_lockfiles() {
        let text = "lockfileVersion: '9.0'\n\nimporters:\n  .:\n    dependencies:\n      lodash:\n        version: 4.17.21\n\npackages:\n\n  lodash@4.17.21:\n    resolution: {integrity: x}\n\n  '@babel/core@7.24.0':\n    resolution: {integrity: y}\n\n  /react-dom@18.2.0(react@18.2.0):\n    resolution: {integrity: z}\n\n  /string_decoder/1.3.0_x@1:\n    resolution: {integrity: w}\n\n  /@scope/pkg/2.0.0:\n    resolution: {integrity: v}\n\nsnapshots:\n\n  lodash@4.17.21: {}\n";
        let direct = BTreeSet::from(["lodash".to_owned()]);
        assert_eq!(
            shown(&pnpm(text, &direct)),
            [
                row("@babel/core", "7.24.0", false),
                row("@scope/pkg", "2.0.0", false),
                row("lodash", "4.17.21", true),
                row("react-dom", "18.2.0", false),
                row("string_decoder", "1.3.0", false)
            ]
        );
    }

    /// bun.lock is read despite its trailing commas, and workspace packages are skipped.
    #[test]
    fn bun_lockfile() {
        let text = "{\n  \"lockfileVersion\": 1,\n  \"workspaces\": { \"\": { \"name\": \"app\", }, },\n  \"packages\": {\n    \"app\": [\"app@workspace:.\"],\n    \"zod\": [\"zod@3.22.0\", \"\", {}, \"sha512-x,\"],\n    \"@types/node\": [\"@types/node@20.1.0\", \"\", {}, \"sha\"],\n  },\n}\n";
        let direct = BTreeSet::from(["zod".to_owned()]);
        assert_eq!(
            shown(&bun(text, &direct).unwrap()),
            [
                row("@types/node", "20.1.0", false),
                row("zod", "3.22.0", true)
            ]
        );
    }

    /// Requirements files keep pinned lines, normalize names, and count the rest.
    #[test]
    fn requirements_files() {
        let found = requirements(
            "# deps\n-r base.txt\nDjango==4.2.1 # web\nrequests[socks]==2.31.0 ; python_version > \"3\"\nflask>=2\n",
        );
        assert_eq!(
            shown(&found),
            [
                row("django", "4.2.1", true),
                row("requests", "2.31.0", true)
            ]
        );
        assert_eq!(found.notes.len(), 1);
    }

    /// uv.lock and Pipfile.lock leave out the project itself and mark what pyproject.toml names as direct.
    #[test]
    fn python_lockfiles() {
        let text = r#"
[[package]]
name = "app"
version = "0.1.0"
source = { editable = "." }
[[package]]
name = "Jinja2"
version = "3.1.2"
source = { registry = "https://pypi.org/simple" }
[[package]]
name = "markupsafe"
version = "2.1.3"
"#;
        let direct = BTreeSet::from(["jinja2".to_owned()]);
        assert_eq!(
            shown(&python_toml(text, &direct).unwrap()),
            [
                row("jinja2", "3.1.2", true),
                row("markupsafe", "2.1.3", false)
            ]
        );
        let pipfile_text = r#"{"default":{"requests":{"version":"==2.31.0"}},"develop":{"pytest":{"version":"==7.0.0"},"local":{"path":"."}}}"#;
        assert_eq!(
            shown(&pipfile(pipfile_text, &BTreeSet::new()).unwrap()),
            [
                row("requests", "2.31.0", false),
                row("pytest", "7.0.0", false)
            ]
        );
    }

    /// go.mod reads single and block requirements and marks indirect ones.
    #[test]
    fn go_modules() {
        let text = "module example.com/app\n\ngo 1.22\n\nrequire github.com/a/b v1.2.3\n\nrequire (\n\tgolang.org/x/net v0.17.0 // indirect\n\tgithub.com/c/d v0.1.0\n)\n";
        assert_eq!(
            shown(&go_mod(text)),
            [
                row("github.com/a/b", "v1.2.3", true),
                row("golang.org/x/net", "v0.17.0", false),
                row("github.com/c/d", "v0.1.0", true)
            ]
        );
    }

    /// Gemfile.lock reads the specs of GEM, strips platforms, and marks DEPENDENCIES direct.
    #[test]
    fn gemfile_lock() {
        let text = "GEM\n  remote: https://rubygems.org/\n  specs:\n    nokogiri (1.15.0-x86_64-linux)\n      racc (~> 1.4)\n    racc (1.7.1)\n\nPLATFORMS\n  x86_64-linux\n\nDEPENDENCIES\n  nokogiri\n";
        assert_eq!(
            shown(&gemfile(text)),
            [row("nokogiri", "1.15.0", true), row("racc", "1.7.1", false)]
        );
    }

    /// composer.lock, NuGet, Gradle, pub and mix lockfiles are read.
    #[test]
    fn other_lockfiles() {
        let composer_text = r#"{"packages":[{"name":"guzzlehttp/guzzle","version":"v7.5.0"}],"packages-dev":[{"name":"x/y","version":"dev-main"}]}"#;
        let direct = BTreeSet::from(["guzzlehttp/guzzle".to_owned()]);
        assert_eq!(
            shown(&composer(composer_text, &direct).unwrap()),
            [row("guzzlehttp/guzzle", "7.5.0", true)]
        );
        let nuget_text = r#"{"version":1,"dependencies":{"net8.0":{"Newtonsoft.Json":{"type":"Direct","resolved":"13.0.1"},"Lib":{"type":"Project"}},"net6.0":{"Newtonsoft.Json":{"type":"Direct","resolved":"13.0.1"}}}}"#;
        assert_eq!(
            shown(&nuget(nuget_text).unwrap()),
            [row("Newtonsoft.Json", "13.0.1", true)]
        );
        let gradle_text = "# comment\ncom.google.guava:guava:31.0-jre=compileClasspath\nempty=\n";
        assert_eq!(
            shown(&gradle(gradle_text)),
            [row("com.google.guava:guava", "31.0-jre", false)]
        );
        let pub_text = "packages:\n  http:\n    dependency: \"direct main\"\n    description:\n      name: http\n    source: hosted\n    version: \"1.1.0\"\n  mine:\n    dependency: \"direct main\"\n    source: path\n    version: \"0.0.1\"\nsdks:\n  dart: \">=3.0.0\"\n";
        assert_eq!(shown(&pubspec(pub_text)), [row("http", "1.1.0", true)]);
        let mix_text = "%{\n  \"plug\": {:hex, :plug, \"1.14.0\", \"hash\", [:mix], [], \"hexpm\", \"h\"},\n  \"local\": {:git, \"x\", \"y\", []},\n}\n";
        assert_eq!(shown(&mix(mix_text)), [row("plug", "1.14.0", false)]);
    }

    /// The scan finds lockfiles by name, skips installed dependencies, and notes a binary Bun lockfile.
    #[test]
    fn scanning_finds_lockfiles() {
        let root =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../build/tests/omc-audit/scan");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("web/node_modules/x")).unwrap();
        std::fs::write(root.join("requirements.txt"), "flask==2.0.0\n").unwrap();
        std::fs::write(root.join("web/bun.lockb"), [0u8, 1, 2]).unwrap();
        std::fs::write(root.join("web/node_modules/x/yarn.lock"), "").unwrap();
        let found = scan(&root);
        let names: Vec<PathBuf> = found
            .iter()
            .map(|f| f.path.strip_prefix(&root).unwrap().to_path_buf())
            .collect();
        assert_eq!(
            names,
            [
                PathBuf::from("requirements.txt"),
                PathBuf::from("web").join("bun.lockb")
            ]
        );
        assert_eq!(found[0].read.packages.len(), 1);
        assert_eq!(found[1].read.notes.len(), 1);
    }
}
