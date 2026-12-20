//! What the harness asks of the client's text files, and what comes back.
//!
//! A client that serves text files says so when it opens a conversation, and the harness then asks it, instead of the disk, for the text of the files the agent reads, and has it write the files the agent writes, so that the client reads what its reader has not saved yet and sees every change as it is made. Files that are not text are always read from the disk. The messages are the harness's own, so a client may answer them however it likes.

use std::path::PathBuf;

/// What the harness asks the client about a text file.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileAsk {
    /// The text of the file at `path`, as the client has it, unsaved changes included; answered with [`FileAnswer::Text`], or with [`FileAnswer::Failed`] when the client does not have the file, which makes the harness read it from the disk.
    Read {
        /// The file, as an absolute path.
        path: PathBuf,
        /// The line to start at, counted from one; the whole file when there is none.
        #[serde(default)]
        line: Option<u32>,
        /// The most lines to give; all of them when there is no limit.
        #[serde(default)]
        limit: Option<u32>,
    },
    /// Makes the file at `path` hold exactly `content`, creating it, and the folders it is in, when it does not exist; answered with [`FileAnswer::Written`], or with [`FileAnswer::Failed`], which fails the tool call that wrote it: the harness writes nothing to the disk itself.
    Write {
        /// The file, as an absolute path.
        path: PathBuf,
        /// What the file holds afterwards.
        content: String,
    },
}

/// What the client answers a [`FileAsk`] with.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileAnswer {
    /// The text asked for, answering [`FileAsk::Read`].
    Text {
        /// The text of the file, or of the lines asked for.
        text: String,
    },
    /// The file was written, answering [`FileAsk::Write`].
    Written {},
    /// The client could not do what it was asked.
    Failed {
        /// Why, in a sentence the agent can be shown.
        reason: String,
    },
}

/// A question about a text file, with the ticket the answer is sent back under.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FileRequest {
    /// The number the answering [`crate::Command::File`] repeats.
    pub ticket: u64,
    /// What is asked.
    pub ask: FileAsk,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The asks and answers read back as they were written, with snake_case tags, and a read that leaves out `line` and `limit` reads as one with none.
    #[test]
    fn messages_round_trip() {
        let request = FileRequest {
            ticket: 3,
            ask: FileAsk::Write {
                path: PathBuf::from("/w/a.rs"),
                content: "fn a() {}\n".into(),
            },
        };
        let text = serde_json::to_string(&request).unwrap();
        assert_eq!(serde_json::from_str::<FileRequest>(&text).unwrap(), request);
        assert_eq!(
            serde_json::from_str::<FileAsk>(r#"{"read":{"path":"/w/a.rs"}}"#).unwrap(),
            FileAsk::Read {
                path: PathBuf::from("/w/a.rs"),
                line: None,
                limit: None
            }
        );
        for answer in [
            FileAnswer::Text { text: "x\n".into() },
            FileAnswer::Written {},
            FileAnswer::Failed {
                reason: "no".into(),
            },
        ] {
            let text = serde_json::to_string(&answer).unwrap();
            assert_eq!(serde_json::from_str::<FileAnswer>(&text).unwrap(), answer);
        }
        assert_eq!(
            serde_json::to_string(&FileAnswer::Written {}).unwrap(),
            r#"{"written":{}}"#
        );
    }
}
