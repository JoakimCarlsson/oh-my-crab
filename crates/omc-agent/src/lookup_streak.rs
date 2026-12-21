//! Noticing replies that each make one lookup, so that the model is told to send independent lookups together.

use omc_providers::ToolCall;

/// How many replies in a row that each make one lookup earn the tip.
pub(crate) const STREAK: u32 = 3;

/// The tools that only look things up.
const LOOKUPS: [&str; 3] = ["read", "grep", "glob"];

/// Added to the result of the reply that completes a streak.
pub(crate) const TIP: &str = "[tip: 3 replies in a row made one lookup each; send independent reads and searches together in one reply]";

/// How many replies in a row of one turn have made exactly one call, a lookup.
#[derive(Debug, Default)]
pub(crate) struct LookupStreak {
    /// Replies in a row so far since the streak began or the tip was given.
    run: u32,
}

/// Counting replies that make a single lookup call.
impl LookupStreak {
    /// Takes in the `calls` of one reply and returns [`TIP`] when this reply is the [`STREAK`]th in a row to make exactly one call that is a lookup. Any other reply shape, and the reply that earns the tip, restart the count.
    pub(crate) fn observe(&mut self, calls: &[ToolCall]) -> Option<&'static str> {
        match calls {
            [call] if LOOKUPS.contains(&call.name.as_str()) => {
                self.run += 1;
                if self.run < STREAK {
                    return None;
                }
                self.run = 0;
                Some(TIP)
            }
            _ => {
                self.run = 0;
                None
            }
        }
    }
}

#[cfg(test)]
/// Tests of the lookup streak counting.
mod tests {
    use super::*;

    /// A call of the tool `name`.
    fn call(name: &str) -> ToolCall {
        ToolCall {
            id: "1".into(),
            name: name.into(),
            arguments: serde_json::Value::Null,
        }
    }

    /// The third single lookup in a row earns the tip, and the next one starts the count again.
    #[test]
    fn the_third_single_lookup_in_a_row_earns_the_tip() {
        let mut streak = LookupStreak::default();
        assert_eq!(streak.observe(&[call("read")]), None);
        assert_eq!(streak.observe(&[call("grep")]), None);
        assert_eq!(streak.observe(&[call("glob")]), Some(TIP));
        assert_eq!(streak.observe(&[call("read")]), None);
        assert_eq!(streak.observe(&[call("read")]), None);
        assert_eq!(streak.observe(&[call("read")]), Some(TIP));
    }

    /// The tip names the number of replies that [`STREAK`] sets.
    #[test]
    fn the_tip_names_the_streak_length() {
        assert!(TIP.contains(&format!("{STREAK} replies in a row")), "{TIP}");
    }

    /// A reply of several calls, of another tool or of none breaks the streak.
    #[test]
    fn other_reply_shapes_break_the_streak() {
        let mut streak = LookupStreak::default();
        assert_eq!(streak.observe(&[call("read")]), None);
        assert_eq!(streak.observe(&[call("read")]), None);
        assert_eq!(streak.observe(&[call("read"), call("grep")]), None);
        assert_eq!(streak.observe(&[call("read")]), None);
        assert_eq!(streak.observe(&[call("read")]), None);
        assert_eq!(streak.observe(&[call("bash")]), None);
        assert_eq!(streak.observe(&[call("read")]), None);
        assert_eq!(streak.observe(&[]), None);
        assert_eq!(streak.observe(&[call("read")]), None);
        assert_eq!(streak.observe(&[call("read")]), None);
        assert_eq!(streak.observe(&[call("read")]), Some(TIP));
    }
}
