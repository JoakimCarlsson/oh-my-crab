//! A conversation the harness has saved, as a client lists it.

use std::path::PathBuf;

/// One saved conversation, as `crab conversations` lists it and `omc_session::conversations` returns it.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SavedConversation {
    /// The id the client gave the conversation when it opened it, which names its file.
    pub id: String,
    /// The conversation's name, when it has one.
    #[serde(default)]
    pub title: Option<String>,
    /// The folder the conversation was opened in, as the harness was told it. Conversations saved before the harness recorded it have none.
    #[serde(default)]
    pub directory: Option<PathBuf>,
    /// When the conversation's file last changed, in milliseconds since the Unix epoch.
    pub changed: u64,
    /// How many turns the conversation holds: the prompts on the branch it is on.
    pub turns: u64,
    /// Whether the conversation is open in a running harness, this one or another, right now.
    #[serde(default)]
    pub open: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A summary reads back as written, and one written before the folder was recorded reads with none.
    #[test]
    fn a_summary_round_trips_and_optional_fields_may_be_left_out() {
        let saved = SavedConversation {
            id: "c-1".into(),
            title: Some("fix".into()),
            directory: Some(PathBuf::from("/w")),
            changed: 1_700_000_000_000,
            turns: 3,
            open: true,
        };
        let text = serde_json::to_string(&saved).unwrap();
        assert_eq!(
            serde_json::from_str::<SavedConversation>(&text).unwrap(),
            saved
        );
        let bare: SavedConversation =
            serde_json::from_str(r#"{"id":"c","changed":5,"turns":0}"#).unwrap();
        assert_eq!((bare.title, bare.directory, bare.open), (None, None, false));
    }
}
