//! Listing a directory's entries for `read`.

use std::path::Path;

use ignore::WalkBuilder;

/// Most entries one listing shows.
pub(super) const MAX_ENTRIES: usize = 500;

/// The entries of the directory `dir` that a listing shows, as whether each is a directory and its name: those that `.gitignore` does not exclude, `.git` itself left out, in no particular order.
fn shown_entries(dir: &Path) -> Vec<(bool, String)> {
    WalkBuilder::new(dir)
        .hidden(false)
        .require_git(false)
        .max_depth(Some(1))
        .filter_entry(|entry| entry.file_name() != ".git")
        .build()
        .flatten()
        .filter(|entry| entry.depth() == 1)
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            (entry.path().is_dir(), name)
        })
        .collect()
}

/// Whether a listing of `dir` leaves out an entry that `ls` shows, with entries whose names start with a dot counted only when `all`: one that `.gitignore` excludes, `.git`, or any past [`MAX_ENTRIES`]; also when the directory cannot be read.
pub(crate) fn hides_entries(dir: &Path, all: bool) -> bool {
    let Ok(names) = std::fs::read_dir(dir) else {
        return true;
    };
    let wanted = names
        .flatten()
        .filter(|entry| all || !entry.file_name().to_string_lossy().starts_with('.'))
        .count();
    let shown = shown_entries(dir);
    let kept = shown
        .iter()
        .filter(|(_, name)| all || !name.starts_with('.'))
        .count();
    kept < wanted || shown.len() > MAX_ENTRIES
}

/// Lists the entries of the directory `dir`, called `label` in the header.
///
/// Directories come first and end in `/`; within each group entries are sorted
/// by name. Entries that `.gitignore` excludes, and `.git` itself, are left
/// out. Past [`MAX_ENTRIES`] a last line says how many more there are.
pub(super) fn list(dir: &Path, label: &str) -> String {
    let mut entries = shown_entries(dir);
    if entries.is_empty() {
        return format!("[directory {label} is empty]");
    }
    entries.sort_by(|(a_dir, a), (b_dir, b)| b_dir.cmp(a_dir).then_with(|| a.cmp(b)));
    let total = entries.len();
    let noun = if total == 1 { "entry" } else { "entries" };
    let mut out = format!("[directory {label}, {total} {noun}]\n");
    for (is_dir, name) in entries.iter().take(MAX_ENTRIES) {
        out.push_str(name);
        if *is_dir {
            out.push('/');
        }
        out.push('\n');
    }
    if total > MAX_ENTRIES {
        out.push_str(&format!("… {} more\n", total - MAX_ENTRIES));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::scratch;

    /// Directories come first with a slash, ignored entries and `.git` are hidden.
    #[test]
    fn lists_entries_respecting_gitignore() {
        let dir = scratch("read-listing");
        std::fs::create_dir_all(dir.join("src/inner")).unwrap();
        std::fs::create_dir(dir.join(".git")).unwrap();
        std::fs::create_dir(dir.join("target")).unwrap();
        std::fs::write(dir.join(".gitignore"), "target/\n*.log\n").unwrap();
        std::fs::write(dir.join("b.txt"), "").unwrap();
        std::fs::write(dir.join("a.rs"), "").unwrap();
        std::fs::write(dir.join("debug.log"), "").unwrap();
        std::fs::write(dir.join("src/inner/deep.rs"), "").unwrap();
        assert_eq!(
            list(&dir, "."),
            "[directory ., 4 entries]\nsrc/\n.gitignore\na.rs\nb.txt\n"
        );
    }

    /// Long listings stop at the cap and count the rest.
    #[test]
    fn caps_long_listings() {
        let dir = scratch("read-listing-cap");
        for index in 0..MAX_ENTRIES + 7 {
            std::fs::write(dir.join(format!("f{index:04}")), "").unwrap();
        }
        let out = list(&dir, "d");
        assert!(out.ends_with("… 7 more\n"));
        assert_eq!(out.lines().count(), MAX_ENTRIES + 2);
    }

    /// An empty directory says so.
    #[test]
    fn reports_empty_directories() {
        let dir = scratch("read-listing-empty");
        assert_eq!(list(&dir, "d"), "[directory d is empty]");
    }

    /// A listing hides what `.gitignore` excludes, `.git` and entries past the cap; dot entries matter only when `ls -a` would show them.
    #[test]
    fn tells_when_a_listing_hides_entries() {
        let dir = scratch("read-listing-hides");
        std::fs::write(dir.join("a.rs"), "").unwrap();
        std::fs::write(dir.join(".env"), "").unwrap();
        assert!(!hides_entries(&dir, false));
        assert!(!hides_entries(&dir, true));
        std::fs::create_dir(dir.join(".git")).unwrap();
        assert!(!hides_entries(&dir, false));
        assert!(hides_entries(&dir, true));
        std::fs::write(dir.join(".gitignore"), "*.log\n").unwrap();
        std::fs::write(dir.join("x.log"), "").unwrap();
        assert!(hides_entries(&dir, false));
        let big = scratch("read-listing-hides-big");
        for index in 0..MAX_ENTRIES + 1 {
            std::fs::write(big.join(format!("f{index:04}")), "").unwrap();
        }
        assert!(hides_entries(&big, false));
    }
}
