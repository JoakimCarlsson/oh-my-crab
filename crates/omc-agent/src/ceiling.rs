//! The context ceiling: how large a conversation's context may grow before it is looked at for a reduction, however large the model's window.
//!
//! Every request reads the whole context again, so a context that grows to the end of a large window costs most of its money in requests far above the size a task needs. Reaching the ceiling only makes the conversation eligible for a reduction: [`crate::gate`] weighs what the reduction costs, since it rewrites the prompt cache from the first message it changes, against what it saves, and the reduction is made only when it pays. The window's own limit is not weighed: past it a reduction is made whatever it costs.

use omc_providers::Message;

use crate::compaction::threshold;

/// The environment variable that sets the ceiling for every conversation, in tokens, `0` or `off` for none; it wins over the conversation's setting.
pub const CEILING_ENV: &str = "OMC_CONTEXT_CEILING";

/// The ceiling in tokens when nothing sets another.
pub const DEFAULT_CEILING: u64 = 200_000;

/// The lowest ceiling in tokens; a lower value is raised to it.
pub const MIN_CEILING: u64 = 50_000;

/// How far the context must grow, in percent of the size at which it is looked at, before it is looked at again after a look that found nothing worth doing.
pub(crate) const RETRY_PERCENT: u64 = 10;

/// How many tokens the context must grow by from the size at which a reduction was last declined or found impossible, `trigger` being the size at which it is looked at, before it is looked at again.
pub(crate) fn retry_margin(trigger: Option<u64>) -> u64 {
    trigger.map_or(0, |trigger| trigger / 100 * RETRY_PERCENT)
}

/// Whether the context, `tokens` now, is to be looked at: nothing was found to do at `idle_at` tokens, or it has since grown by `margin`. A context that was weighed and left alone is not weighed again on every request.
pub(crate) fn worth_trying(idle_at: Option<u64>, tokens: u64, margin: u64) -> bool {
    idle_at.is_none_or(|idle| tokens >= idle + margin)
}

/// The ceiling `value` names: `None` when it is no ceiling setting, `Some(None)` for no ceiling (`0` or `off`), and `Some(Some(tokens))` for a whole number of tokens, which may end in `k` or `m` for thousands or millions. A number under [`MIN_CEILING`] is raised to it.
pub fn parse_ceiling(value: &str) -> Option<Option<u64>> {
    let value = value.trim().to_ascii_lowercase();
    if value == "off" {
        return Some(None);
    }
    let (digits, scale) = match value.strip_suffix('k') {
        Some(digits) => (digits, 1_000),
        None => match value.strip_suffix('m') {
            Some(digits) => (digits, 1_000_000),
            None => (value.as_str(), 1),
        },
    };
    let tokens = digits.trim().parse::<u64>().ok()?.checked_mul(scale)?;
    Some((tokens > 0).then_some(tokens.max(MIN_CEILING)))
}

/// The ceiling a conversation runs with: `env`, the value of [`CEILING_ENV`] when it is set to something [`parse_ceiling`] takes, else the conversation's `setting`.
pub fn ceiling_with(setting: Option<u64>, env: Option<&str>) -> Option<u64> {
    env.and_then(parse_ceiling).unwrap_or(setting)
}

/// What [`CEILING_ENV`] decides for the process: nothing when it is unset or not a ceiling, which is then said once on standard error.
fn env_ceiling() -> Option<Option<u64>> {
    static SAID: std::sync::Once = std::sync::Once::new();
    let value = std::env::var(CEILING_ENV).ok()?;
    let parsed = parse_ceiling(&value);
    if parsed.is_none() {
        SAID.call_once(|| {
            eprintln!(
                "{CEILING_ENV} is {value:?}, which is neither a number of tokens nor `off`; it is ignored"
            );
        });
    }
    parsed
}

/// The ceiling a conversation with the setting `setting` runs with, given the process's environment.
pub fn ceiling_in_effect(setting: Option<u64>) -> Option<u64> {
    env_ceiling().unwrap_or(setting)
}

/// Whether [`CEILING_ENV`] is set to something that decides the ceiling for the process.
pub fn ceiling_pinned() -> bool {
    env_ceiling().is_some()
}

/// How many tokens the context may reach before it is looked at for a reduction: the window's threshold, or `ceiling` when that is lower; either alone when only one is known, and nothing when neither is.
pub(crate) fn trigger(window: Option<u64>, ceiling: Option<u64>) -> Option<u64> {
    match (window.map(threshold), ceiling) {
        (Some(threshold), Some(ceiling)) => Some(threshold.min(ceiling)),
        (threshold, ceiling) => threshold.or(ceiling),
    }
}

/// How many replies the history holds since the latest compaction or pruning, none when there was none.
pub(crate) fn replies_since_reduction(history: &[Message]) -> Option<usize> {
    let at = history
        .iter()
        .rposition(|message| matches!(message, Message::Compaction(_) | Message::Pruning(_)))?;
    Some(
        history[at + 1..]
            .iter()
            .filter(|message| matches!(message, Message::Assistant(_)))
            .count(),
    )
}

#[cfg(test)]
/// Tests for the trigger and the ceiling.
mod tests {
    use super::*;

    /// A large window is cut to the ceiling, one under it keeps its own threshold, and without a ceiling the threshold stands.
    #[test]
    fn the_trigger_is_the_lower_of_the_threshold_and_the_ceiling() {
        let ceiling = Some(DEFAULT_CEILING);
        assert_eq!(trigger(Some(1_000_000), ceiling), Some(200_000));
        assert_eq!(trigger(Some(200_000), ceiling), Some(170_000));
        assert_eq!(trigger(Some(1_000_000), None), Some(850_000));
        assert_eq!(trigger(None, ceiling), Some(200_000));
        assert_eq!(trigger(None, None), None);
    }

    /// The environment wins over the setting, and an invalid value counts as unset.
    #[test]
    fn the_environment_overrides_the_setting() {
        let setting = Some(DEFAULT_CEILING);
        assert_eq!(ceiling_with(setting, None), setting);
        assert_eq!(ceiling_with(setting, Some("300000")), Some(300_000));
        assert_eq!(ceiling_with(setting, Some("150k")), Some(150_000));
        assert_eq!(ceiling_with(setting, Some("0")), None);
        assert_eq!(ceiling_with(setting, Some("off")), None);
        assert_eq!(ceiling_with(setting, Some("lots")), setting);
        assert_eq!(ceiling_with(None, Some("1m")), Some(1_000_000));
    }

    /// Values parse as tokens, with `k` and `m` suffixes, and `0` or `off` mean none.
    #[test]
    fn values_parse_as_tokens() {
        assert_eq!(parse_ceiling("200000"), Some(Some(200_000)));
        assert_eq!(parse_ceiling(" 200K "), Some(Some(200_000)));
        assert_eq!(parse_ceiling("0"), Some(None));
        assert_eq!(parse_ceiling("OFF"), Some(None));
        assert_eq!(parse_ceiling("-5"), None);
        assert_eq!(parse_ceiling(""), None);
    }

    /// A value under the lowest ceiling is raised to it, and `0` or `off` are still no ceiling.
    #[test]
    fn a_small_ceiling_is_raised() {
        assert_eq!(parse_ceiling("1000"), Some(Some(MIN_CEILING)));
        assert_eq!(parse_ceiling("49k"), Some(Some(MIN_CEILING)));
        assert_eq!(parse_ceiling("50k"), Some(Some(50_000)));
        assert_eq!(ceiling_with(None, Some("10")), Some(MIN_CEILING));
    }

    /// A context that was weighed and left alone waits until it has grown by a tenth of the size at which it is looked at before it is weighed again.
    #[test]
    fn a_declined_context_waits_to_grow() {
        let margin = retry_margin(Some(100_000));
        assert_eq!(margin, 10_000);
        assert_eq!(retry_margin(None), 0);
        assert!(worth_trying(None, 110_000, margin));
        assert!(!worth_trying(Some(110_000), 110_000, margin));
        assert!(!worth_trying(Some(110_000), 119_999, margin));
        assert!(worth_trying(Some(110_000), 120_000, margin));
    }

    /// Replies are counted from the latest compaction or pruning, and a history without any has none.
    #[test]
    fn replies_are_counted_from_the_latest_reduction() {
        use omc_providers::{Compaction, Pruning, Reply};
        let reply = || Message::Assistant(Reply::default());
        let mut history = vec![Message::User("go".into()), reply(), reply()];
        assert_eq!(replies_since_reduction(&history), None);
        history.push(Message::Pruning(Pruning::default()));
        history.extend([reply(), reply(), reply()]);
        assert_eq!(replies_since_reduction(&history), Some(3));
        history.push(Message::Compaction(Compaction::default()));
        history.push(reply());
        assert_eq!(replies_since_reduction(&history), Some(1));
    }
}
