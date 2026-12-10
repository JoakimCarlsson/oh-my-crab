//! The results of calls that only read files, kept for one turn so that a call made again while its files are unchanged is answered without running the tool.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use omc_tools::{Subject, Tool, ToolOutput};
use serde_json::Value;

/// What a file looked like when a result was kept: its path, when it last changed and its length.
type Stamp = (PathBuf, SystemTime, u64);

/// One kept result and the files it was read from.
struct Entry {
    /// What the tool returned.
    output: ToolOutput,
    /// The files it depends on, as they were when it ran.
    stamps: Vec<Stamp>,
}

/// The results kept in one turn, by tool name and arguments.
#[derive(Default)]
pub(crate) struct ResultCache {
    /// The kept results.
    entries: Mutex<HashMap<String, Entry>>,
}

impl ResultCache {
    /// The key a call of `tool` with `arguments` is kept under.
    fn key(tool: &dyn Tool, arguments: &Value) -> String {
        format!("{}\0{arguments}", tool.name())
    }

    /// The stamps of the files a call of `tool` with `arguments` depends on, taken before it runs so that a file changed while it was read is never taken as unchanged; nothing when the call may not be kept or a file cannot be looked at.
    pub(crate) fn stamps(tool: &dyn Tool, arguments: &Value) -> Option<Vec<Stamp>> {
        if !tool.cacheable(arguments) {
            return None;
        }
        let Subject::Files(files) = tool.subject(arguments) else {
            return None;
        };
        files
            .into_iter()
            .map(|file| {
                let meta = std::fs::metadata(&file).ok()?;
                Some((file, meta.modified().ok()?, meta.len()))
            })
            .collect()
    }

    /// The result kept for a call of `tool` with `arguments`, when there is one and its files still have `stamps`.
    pub(crate) fn get(
        &self,
        tool: &dyn Tool,
        arguments: &Value,
        stamps: &[Stamp],
    ) -> Option<ToolOutput> {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = entries.get(&Self::key(tool, arguments))?;
        (entry.stamps == stamps).then(|| entry.output.clone())
    }

    /// Keeps `output`, the result of a call of `tool` with `arguments` whose files had `stamps` before it ran, unless it changed files.
    pub(crate) fn put(
        &self,
        tool: &dyn Tool,
        arguments: &Value,
        stamps: Vec<Stamp>,
        output: &ToolOutput,
    ) {
        if !output.changes.is_empty() {
            return;
        }
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                Self::key(tool, arguments),
                Entry {
                    output: output.clone(),
                    stamps,
                },
            );
    }

    /// Forgets every kept result, as a call that may change anything is about to run.
    pub(crate) fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

#[cfg(test)]
/// Tests for the results kept in a turn.
mod tests {
    use super::*;
    use async_trait::async_trait;
    use omc_tools::ToolError;

    /// A tool that reads the one file it is given.
    struct Reader;

    #[async_trait]
    impl Tool for Reader {
        /// Returns `read`.
        fn name(&self) -> &'static str {
            "read"
        }

        /// Returns an empty description.
        fn description(&self) -> &str {
            ""
        }

        /// Returns an empty schema.
        fn schema(&self) -> Value {
            Value::Null
        }

        /// Every call may be kept.
        fn cacheable(&self, _args: &Value) -> bool {
            true
        }

        /// The file named by `path`.
        fn subject(&self, args: &Value) -> Subject {
            Subject::Files(vec![PathBuf::from(args["path"].as_str().unwrap())])
        }

        /// Reads the file.
        async fn call(&self, args: Value) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::new(
                std::fs::read_to_string(args["path"].as_str().unwrap()).unwrap(),
            ))
        }
    }

    /// A kept result is handed back until its file changes or the cache is cleared.
    #[test]
    fn kept_until_the_file_changes() {
        let file = crate::testkit::scratch("result-cache").join("a.txt");
        std::fs::write(&file, "one").unwrap();
        let arguments = serde_json::json!({ "path": file.to_str().unwrap() });
        let cache = ResultCache::default();
        let stamps = ResultCache::stamps(&Reader, &arguments).unwrap();
        cache.put(&Reader, &arguments, stamps.clone(), &ToolOutput::new("one"));
        assert_eq!(cache.get(&Reader, &arguments, &stamps).unwrap().text, "one");
        std::fs::write(&file, "three").unwrap();
        let changed = ResultCache::stamps(&Reader, &arguments).unwrap();
        assert!(cache.get(&Reader, &arguments, &changed).is_none());
        cache.put(
            &Reader,
            &arguments,
            changed.clone(),
            &ToolOutput::new("three"),
        );
        cache.clear();
        assert!(cache.get(&Reader, &arguments, &changed).is_none());
    }
}
