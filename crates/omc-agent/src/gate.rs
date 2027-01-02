//! The decision to reduce a context: whether rewriting it pays.
//!
//! A reduction rewrites the provider's prompt cache from the first message it changes, which costs the write price for everything after that point, and then saves the read price on the tokens it removed with every later reply until the context has grown back. So a context that reaches the ceiling is only eligible: a reduction is made when what it is expected to save is at least [`WORTH_FACTOR`] times what it is expected to cost, and it must be deep or it does not happen. Everything is on one scale, the whole request as the provider counts it.
//!
//! The model: reducing from `B` tokens to `A`, with a fixed prefix of `P` tokens and growth of `g` tokens a reply, saves `(B - A)^2 / (2 g)` token-reads, since the context grows back linearly to `B`, and costs `(A - P)` token-writes, with the request that makes a summary added when there is one.

use omc_providers::{ChatModel, Message, Pruning};

use crate::compaction::{self, Prefix};
use crate::hooks::ReductionKind;
use crate::{pruning, shake};

/// How many times what a reduction is expected to cost the saving must be for it to be made.
pub(crate) const WORTH_FACTOR: f64 = 2.0;

/// How many times a cached token costs to write what it costs to read, when the model's prices are not known; the ratios of the models whose prices are known run from 12.5 to 25.
pub(crate) const FALLBACK_WRITE_RATIO: f64 = 12.5;

/// How many tokens the context is taken to grow by with each reply when too few replies say.
pub(crate) const DEFAULT_GROWTH: u64 = 2_000;

/// The least growth a reply is taken to add, so that a context that hardly grows does not look as if a reduction would last for ever.
pub(crate) const MIN_GROWTH: u64 = 500;

/// How many of the latest replies growth is averaged over.
pub(crate) const GROWTH_REPLIES: usize = 20;

/// How few replies that say what their request counted are too few to tell the growth by.
pub(crate) const MIN_GROWTH_REPLIES: usize = 5;

/// The share of the context, in percent, that a reduction by pruning alone must leave for it to be chosen over a summary.
pub(crate) const DEEP_PERCENT: u64 = 50;

/// The least size, in tokens, of a context that is reduced because its next request is cold: below it nothing is rewritten for the sake of a miss, however cheap.
pub(crate) const COLD_FLOOR: u64 = 80_000;

/// How many times the size a reduction leaves a cold context must have been at least for it to be reduced.
pub(crate) const COLD_SHRINK: u64 = 2;

/// Whether a cold context of `before` tokens that a reduction would bring to `after` is worth reducing at all: it is at least [`COLD_FLOOR`] and at least [`COLD_SHRINK`] times what is left, so that there is something to take out.
pub(crate) fn cold_reducible(before: u64, after: u64) -> bool {
    before >= COLD_FLOOR && before >= COLD_SHRINK * after
}

/// The least size, in tokens, of a cold context that is summarized: a lesser one is only pruned, since a summary loses what a prune does not and a short pause does not call for it.
pub(crate) const COLD_COMPACT_FLOOR: u64 = 150_000;

/// How many times the size a summary leaves a cold context must have been at least.
pub(crate) const COLD_COMPACT_SHRINK: u64 = 3;

/// Whether a cold context of `before` tokens may be summarized down to `after`: it is at least [`COLD_COMPACT_FLOOR`] and [`COLD_COMPACT_SHRINK`] times what is left, and the turn is not in the middle, which `mid_turn` says, since a summary would then cover the turn under way.
pub(crate) fn cold_compactible(before: u64, after: u64, mid_turn: bool) -> bool {
    !mid_turn && before >= COLD_COMPACT_FLOOR && before >= COLD_COMPACT_SHRINK * after
}

/// The most, in percent, of a context that a plan may leave for it to count as a reduction, whatever called for it.
pub(crate) const MAX_REMAINDER_PERCENT: u64 = 90;

/// What reading, writing and summarizing cost, each as a multiple of the price of reading a cached token.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Prices {
    /// What writing a token to the cache costs.
    pub(crate) write: f64,
    /// What a token of input to the model that writes summaries costs, when it is known.
    pub(crate) summary_input: Option<f64>,
    /// What a token of output of the model that writes summaries costs, when it is known.
    pub(crate) summary_output: Option<f64>,
}

impl Prices {
    /// The prices of `model`, whose cache is rewritten by a reduction, and of `summarizer`, which writes the summary: ratios to the read price, with [`FALLBACK_WRITE_RATIO`] for the write price when `model` does not say.
    pub(crate) fn of(model: &dyn ChatModel, summarizer: &dyn ChatModel) -> Self {
        let write = model
            .pricing()
            .and_then(|(pricing, retention)| {
                let write = pricing.cache_write_for(retention);
                (pricing.cache_read > 0.0 && write > 0.0).then_some(write / pricing.cache_read)
            })
            .unwrap_or(FALLBACK_WRITE_RATIO);
        let summary = summarizer
            .pricing()
            .map(|(pricing, _)| pricing)
            .filter(|pricing| pricing.cache_read > 0.0);
        Self {
            write,
            summary_input: summary.map(|pricing| pricing.input / pricing.cache_read),
            summary_output: summary.map(|pricing| pricing.output / pricing.cache_read),
        }
    }
}

/// What a reduction is expected to save and to cost, in token-reads.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Outlook {
    /// The reads of cached context it saves before the context grows back.
    pub(crate) saving: f64,
    /// What rewriting the cache, and the summary request when there is one, cost.
    pub(crate) cost: f64,
}

impl Outlook {
    /// What reducing a context of `before` tokens to `after`, of which `fixed` are the system prompt and tool specs that stay cached, is expected to save and cost when the context grows by `growth` tokens a reply under `prices`; `summary` is the tokens the request for a summary takes in and gives back, when there is one.
    pub(crate) fn of(
        before: u64,
        after: u64,
        fixed: u64,
        growth: u64,
        prices: &Prices,
        summary: Option<(u64, u64)>,
    ) -> Self {
        let gap = before.saturating_sub(after) as f64;
        let saving = gap * gap / (2.0 * growth.max(1) as f64);
        let mut cost = after.saturating_sub(fixed) as f64 * prices.write;
        if let (Some((input, output)), Some(price_in), Some(price_out)) =
            (summary, prices.summary_input, prices.summary_output)
        {
            cost += input as f64 * price_in + output as f64 * price_out;
        }
        Self { saving, cost }
    }

    /// What reducing a context of `before` tokens to `after` is expected to save and cost when the next request finds the cache empty, so that the whole context is written again whatever is done: it saves writing the `before - after` tokens it takes out, at the write price, besides the reads of them until the context has grown back, and costs only the request for a summary, when there is one, under `prices`.
    pub(crate) fn cold(
        before: u64,
        after: u64,
        growth: u64,
        prices: &Prices,
        summary: Option<(u64, u64)>,
    ) -> Self {
        let gap = before.saturating_sub(after) as f64;
        let saving = gap * prices.write + gap * gap / (2.0 * growth.max(1) as f64);
        let mut cost = 0.0;
        if let (Some((input, output)), Some(price_in), Some(price_out)) =
            (summary, prices.summary_input, prices.summary_output)
        {
            cost += input as f64 * price_in + output as f64 * price_out;
        }
        Self { saving, cost }
    }

    /// Whether the saving is at least [`WORTH_FACTOR`] times the cost.
    pub(crate) fn worth_it(&self) -> bool {
        self.saving >= WORTH_FACTOR * self.cost
    }
}

/// How many tokens the context of `history` grows by with each reply: the mean rise of what the provider counted between the latest [`GROWTH_REPLIES`] replies that say; a pair of replies with a reduction between them says nothing of growth and is left out of the sum and of the count; at least [`MIN_GROWTH`], and [`DEFAULT_GROWTH`] when fewer than [`MIN_GROWTH_REPLIES`] replies say or no pair is left.
pub(crate) fn growth(history: &[Message]) -> u64 {
    let mut counted: Vec<(usize, u64)> = history
        .iter()
        .enumerate()
        .rev()
        .filter_map(|(at, message)| match message {
            Message::Assistant(reply) => reply.tokens.map(|tokens| (at, tokens.context())),
            _ => None,
        })
        .take(GROWTH_REPLIES + 1)
        .collect();
    counted.reverse();
    if counted.len() < MIN_GROWTH_REPLIES {
        return DEFAULT_GROWTH;
    }
    let (mut rises, mut pairs) = (0u64, 0u64);
    for pair in counted.windows(2) {
        let (from, to) = (pair[0], pair[1]);
        let reduced = history[from.0 + 1..to.0]
            .iter()
            .any(|message| matches!(message, Message::Pruning(_) | Message::Compaction(_)));
        if !reduced {
            rises += to.1.saturating_sub(from.1);
            pairs += 1;
        }
    }
    if pairs == 0 {
        return DEFAULT_GROWTH;
    }
    (rises / pairs).max(MIN_GROWTH)
}

/// The steps of a reduction by leaving out and cutting out, each with the pruning it appends.
pub(crate) type Light = Vec<(ReductionKind, Pruning)>;

/// What a reduction would do.
pub(crate) enum Planned {
    /// Leave outputs out, and cut heavy content out when that is needed to reach half the context.
    Light(Light),
    /// Summarize the older messages.
    Compact,
}

/// A reduction planned and weighed before anything is rewritten.
pub(crate) struct Choice {
    /// What to do.
    pub(crate) planned: Planned,
    /// What to do instead when a summary cannot be made; nothing to do when it is empty.
    pub(crate) fallback: Light,
    /// What the fallback is expected to save and cost, when there is one.
    pub(crate) fallback_outlook: Option<Outlook>,
    /// About how many tokens the whole request holds now.
    pub(crate) before: u64,
    /// How many tokens the context grows by a reply.
    pub(crate) growth: u64,
    /// About how many tokens the whole request holds after it.
    pub(crate) after: u64,
    /// What it is expected to save and cost.
    pub(crate) outlook: Outlook,
}

/// How many tokens the whole request holds when a plan leaves `local` tokens of the `estimate` that the history makes locally: `before`, the provider's count, less what the plan removes by the estimate, scaled by `ratio`.
fn remainder(before: u64, estimate: u64, local: u64, ratio: f64) -> u64 {
    before.saturating_sub(compaction::scaled(estimate.saturating_sub(local), ratio))
}

/// Whether a plan that leaves `after` of `before` tokens is a reduction at all: it leaves at most [`MAX_REMAINDER_PERCENT`] of them.
fn shrinks(before: u64, after: u64) -> bool {
    after * 100 <= before * MAX_REMAINDER_PERCENT
}

/// Plans the leaving out and cutting out for `history` as one rewrite: the pruning, and the shake too when the pruning alone leaves more than [`DEEP_PERCENT`] of `before` tokens, the provider's count, of which `estimate` is the local estimate and `ratio` the scale between them; with how many tokens the request holds after it, as [`remainder`] works it out. Nothing when there is nothing to leave out. `history` is left as it was.
fn plan_light(
    history: &mut Vec<Message>,
    prefix: &Prefix<'_>,
    trigger: Option<u64>,
    before: u64,
    estimate: u64,
    ratio: f64,
) -> Option<(Light, u64)> {
    let keep = compaction::keep_recent(trigger);
    let mut steps = Light::new();
    if let Some(pruning) = pruning::prune(history, trigger) {
        history.push(Message::Pruning(pruning.clone()));
        steps.push((ReductionKind::Prune, pruning));
    }
    let mut after = remainder(
        before,
        estimate,
        compaction::estimated(history, prefix),
        ratio,
    );
    if (steps.is_empty() || after * 100 > before * DEEP_PERCENT)
        && let Some(shaking) = shake::shake(history, keep)
    {
        history.push(Message::Pruning(shaking.clone()));
        steps.push((ReductionKind::Shake, shaking));
        after = remainder(
            before,
            estimate,
            compaction::estimated(history, prefix),
            ratio,
        );
    }
    for _ in 0..steps.len() {
        history.pop();
    }
    (!steps.is_empty()).then_some((steps, after))
}

/// Plans and weighs the reduction of the context of `history`, sent with `prefix`, and says which way is chosen: the leaving out when that alone brings the request to half of what it is and to no more than the size at which the context is looked at, otherwise a summary in the same pass, so that the cache is rewritten once; a shallow leaving out only when a summary cannot be made. `trigger` is the size at which the context is looked at, which scales what is kept, and `prices` what a rewrite costs. `cold` says the next request finds no cache entries, so that the rewrite is paid whatever is done and [`Outlook::cold`] weighs it.
///
/// What is left of the request is worked out from the provider's count: only the tokens a plan removes are estimated, and scaled by the calibration. A plan that leaves more than [`MAX_REMAINDER_PERCENT`] of the request is no reduction and is not offered, whatever the cause. Nothing when there is no plan left.
///
/// `history` is left as it was.
pub(crate) fn choose(
    history: &mut Vec<Message>,
    prefix: &Prefix<'_>,
    trigger: Option<u64>,
    prices: &Prices,
    cold: bool,
) -> Option<Choice> {
    let ratio = compaction::calibration(history, prefix);
    let before = compaction::context_tokens(history, prefix);
    let estimate = compaction::estimated(history, prefix);
    let fixed = compaction::scaled(prefix.tokens(), ratio);
    let growth = growth(history);
    let left_of = |local: u64| remainder(before, estimate, local, ratio);
    let light = plan_light(history, prefix, trigger, before, estimate, ratio)
        .filter(|(_, after)| shrinks(before, *after));
    let compact = compaction::plan(history, compaction::keep_recent(trigger), before)
        .map(|plan| {
            let kept = compaction::kept_tokens(history, &plan);
            let after = left_of(prefix.tokens() + compaction::SUMMARY_RESERVE_TOKENS + kept);
            let input = compaction::summary_input_tokens(history, &plan);
            (plan, after, input)
        })
        .filter(|(_, after, _)| shrinks(before, *after));
    let deep = light.as_ref().is_some_and(|(_, after)| {
        after * 100 <= before * DEEP_PERCENT
            && (compact.is_none() || trigger.is_none_or(|trigger| *after <= trigger))
    });
    let (planned, after, summary, fallback) = match (light, compact) {
        (Some((steps, after)), _) if deep => (Planned::Light(steps), after, None, None),
        (light, Some((_, after, input))) => (
            Planned::Compact,
            after,
            Some((input, compaction::SUMMARY_TOKENS)),
            light,
        ),
        (Some((steps, after)), None) => (Planned::Light(steps), after, None, None),
        (None, None) => return None,
    };
    let outlook = if cold {
        Outlook::cold(before, after, growth, prices, summary)
    } else {
        Outlook::of(before, after, fixed, growth, prices, summary)
    };
    let (fallback, fallback_outlook) = match fallback {
        Some((steps, light_after)) => (
            steps,
            Some(Outlook::of(
                before,
                light_after,
                fixed,
                growth,
                prices,
                None,
            )),
        ),
        None => (Light::new(), None),
    };
    Some(Choice {
        planned,
        fallback,
        fallback_outlook,
        before,
        growth,
        after,
        outlook,
    })
}

#[cfg(test)]
/// Tests for weighing a reduction.
mod tests {
    use omc_providers::{Reply, Tokens};

    use super::*;

    /// Prices at 25 token-reads to write a token, with the summary request unpriced.
    fn opus() -> Prices {
        Prices {
            write: 25.0,
            summary_input: None,
            summary_output: None,
        }
    }

    /// Reducing a context of 200,000 tokens to 45,000 with a prefix of 20,000 and growth of 1,200 a reply saves about ten million token-reads for a cost of about 0.6 million, and is worth it.
    #[test]
    fn a_deep_reduction_of_a_slow_context_pays() {
        let outlook = Outlook::of(200_000, 45_000, 20_000, 1_200, &opus(), None);
        assert!((outlook.saving - 10_010_416.0).abs() < 1.0, "{outlook:?}");
        assert_eq!(outlook.cost, 625_000.0);
        assert!(outlook.worth_it());
    }

    /// Reducing a context of 100,000 tokens to 70,000 with growth of 5,000 a reply saves about 0.09 million token-reads for a cost of over a million, and is not.
    #[test]
    fn a_shallow_reduction_of_a_fast_context_does_not() {
        let outlook = Outlook::of(100_000, 70_000, 20_000, 5_000, &opus(), None);
        assert_eq!(outlook.saving, 90_000.0);
        assert_eq!(outlook.cost, 1_250_000.0);
        assert!(!outlook.worth_it());
    }

    /// A summary request adds its input and output at their prices to the cost when they are known, and nothing when they are not.
    #[test]
    fn a_summary_request_adds_to_the_cost() {
        let priced = Prices {
            summary_input: Some(20.0),
            summary_output: Some(100.0),
            ..opus()
        };
        let with = Outlook::of(
            200_000,
            45_000,
            20_000,
            1_200,
            &priced,
            Some((80_000, 3_000)),
        );
        let without = Outlook::of(
            200_000,
            45_000,
            20_000,
            1_200,
            &opus(),
            Some((80_000, 3_000)),
        );
        assert_eq!(with.cost - without.cost, 80_000.0 * 20.0 + 3_000.0 * 100.0);
    }

    /// A context right after a reduction cannot pass the weighing for another within a few replies, however it grew: what a reduction saves is the square of what it takes out over twice the growth, and what it takes out is small. At 1,200 tokens a reply it takes more than 40 replies, at 5,000 more than 20.
    #[test]
    fn a_context_just_reduced_never_passes() {
        let fixed = 27_500;
        let after = 27_500 + 4_500 + 20_000;
        for (growth, replies) in [(1_200u64, 40u64), (5_000, 20)] {
            for replies in 0..=replies {
                let before = after + replies * growth;
                let outlook = Outlook::of(before, after, fixed, growth, &opus(), None);
                assert!(
                    !outlook.worth_it(),
                    "{replies} replies at {growth}: {outlook:?}"
                );
            }
        }
    }

    /// A reply that counted its request as `tokens` tokens.
    fn counted(tokens: u64) -> Message {
        Message::Assistant(Reply {
            tokens: Some(Tokens {
                input: tokens,
                ..Tokens::default()
            }),
            ..Reply::default()
        })
    }

    /// Growth is the mean rise between the latest replies that say, never less than 500, 2,000 when fewer than five say, and falls from reductions do not count against it.
    #[test]
    fn growth_is_the_mean_rise_of_the_counted_context() {
        let user = || Message::User("go".into());
        let mut history = vec![user(), counted(10_000), counted(11_000)];
        assert_eq!(growth(&history), DEFAULT_GROWTH);
        history.extend([counted(12_000), counted(13_000), counted(14_000)]);
        assert_eq!(growth(&history), 1_000);
        history.extend([counted(5_000), counted(6_000)]);
        assert_eq!(growth(&history), (4_000 + 1_000) / 6);
        let flat: Vec<Message> = (0..8).map(|_| counted(50_000)).collect();
        assert_eq!(growth(&flat), MIN_GROWTH);
    }

    /// A history of one old prompt of `old` tokens and `replies` replies, each counting 20,000 tokens of prefix and what came before and followed by a prompt of `growth` tokens.
    fn grown(old: u64, growth: u64, replies: u64) -> Vec<Message> {
        let mut history = vec![Message::User("o".repeat(old as usize * 4))];
        for reply in 0..replies {
            history.push(counted(20_000 + old + reply * growth));
            history.push(Message::User("u".repeat(growth as usize * 4)));
        }
        history
    }

    /// The first worked example: a request of 200,000 tokens growing 1,200 a reply, with a prefix of 20,000, is summarized, and that pays; the second: 100,000 growing 5,000 a reply would be summarized to about as much for far less than it costs, and is left.
    #[test]
    fn the_worked_examples_are_decided_as_worked() {
        let prefix = Prefix {
            system: "",
            tools: 20_000,
        };
        let mut slow = grown(156_000, 1_200, 20);
        let choice =
            choose(&mut slow, &prefix, Some(200_000), &opus(), false).expect("something to do");
        assert!(matches!(choice.planned, Planned::Compact));
        assert_eq!(choice.before, 200_000);
        assert_eq!(choice.growth, 1_200);
        assert!(choice.outlook.worth_it(), "{:?}", choice.outlook);
        let mut fast = grown(30_000, 5_000, 10);
        let choice =
            choose(&mut fast, &prefix, Some(100_000), &opus(), false).expect("something to do");
        assert!(matches!(choice.planned, Planned::Compact));
        assert_eq!(choice.before, 100_000);
        assert_eq!(choice.growth, 5_000);
        assert!(!choice.outlook.worth_it(), "{:?}", choice.outlook);
    }

    /// Planning leaves the history as it was.
    #[test]
    fn planning_writes_nothing() {
        let prefix = Prefix {
            system: "",
            tools: 20_000,
        };
        let mut history = grown(156_000, 1_200, 20);
        let before = history.clone();
        let _ = choose(&mut history, &prefix, Some(200_000), &opus(), false);
        assert_eq!(history, before);
    }

    /// A history of one prompt and `pairs` calls of `bash`, each answered with an output of `tokens` tokens, ending with a reply.
    fn outputs(pairs: usize, tokens: usize) -> Vec<Message> {
        use omc_providers::{ToolCall, ToolResult};
        let mut history = vec![Message::User("go".into())];
        for index in 0..pairs {
            let id = format!("c{index}");
            history.push(Message::Assistant(Reply {
                tool_calls: vec![ToolCall {
                    id: id.clone(),
                    name: "bash".into(),
                    arguments: serde_json::json!({}),
                }],
                ..Reply::default()
            }));
            history.push(Message::ToolResults(vec![ToolResult {
                call_id: id,
                name: "bash".into(),
                text: "x".repeat(tokens * 4),
                is_error: false,
                images: Vec::new(),
            }]));
        }
        history.push(Message::Assistant(Reply {
            text: "ok".into(),
            ..Reply::default()
        }));
        history
    }

    /// A cold context of 300,000 tokens reduced to 52,000 passes with nothing to pay for the rewrite: it saves the 248,000 tokens not written at 25 times the read price, besides the later reads, and a plan without a summary costs nothing.
    #[test]
    fn a_cold_reduction_costs_no_rewrite() {
        let outlook = Outlook::cold(300_000, 52_000, 1_200, &opus(), None);
        assert_eq!(outlook.cost, 0.0);
        let gap = 248_000.0;
        assert!((outlook.saving - (gap * 25.0 + gap * gap / 2_400.0)).abs() < 1.0);
        assert!(outlook.worth_it());
        assert!(cold_reducible(300_000, 52_000));
        let warm = Outlook::of(300_000, 52_000, 20_000, 1_200, &opus(), None);
        assert!(warm.cost > 0.0 && outlook.saving > warm.saving);
    }

    /// Only the summary request costs when it is priced, and a context that is large enough to pass but would keep more than half is left.
    #[test]
    fn a_cold_reduction_pays_only_the_summary() {
        let priced = Prices {
            summary_input: Some(20.0),
            summary_output: Some(100.0),
            ..opus()
        };
        let outlook = Outlook::cold(300_000, 52_000, 1_200, &priced, Some((250_000, 3_000)));
        assert_eq!(outlook.cost, 250_000.0 * 20.0 + 3_000.0 * 100.0);
        assert!(outlook.worth_it());
        assert!(!cold_reducible(150_000, 80_000));
    }

    /// A cold context under 80,000 tokens is never reduced, whatever it would leave.
    #[test]
    fn a_small_cold_context_is_left() {
        assert!(!cold_reducible(70_000, 20_000));
        assert!(!cold_reducible(COLD_FLOOR - 1, 1_000));
        assert!(cold_reducible(COLD_FLOOR, 20_000));
    }

    /// When pruning alone brings a cold context to half, that lossless reduction is chosen with no summary and no cost; a context that pruning cannot bring to half is summarized.
    #[test]
    fn a_cold_deep_prune_is_preferred() {
        let prefix = Prefix {
            system: "",
            tools: 20_000,
        };
        let mut prunable = outputs(8, 20_000);
        let choice =
            choose(&mut prunable, &prefix, Some(200_000), &opus(), true).expect("something to do");
        assert!(matches!(choice.planned, Planned::Light(_)));
        assert_eq!(choice.outlook.cost, 0.0);
        assert!(choice.after * 100 <= choice.before * DEEP_PERCENT);
        assert!(cold_reducible(choice.before, choice.after));
        let mut summarizable = grown(156_000, 1_200, 20);
        let choice = choose(&mut summarizable, &prefix, Some(200_000), &opus(), true)
            .expect("something to do");
        assert!(matches!(choice.planned, Planned::Compact));
        let warm = choose(&mut summarizable, &prefix, Some(200_000), &opus(), false)
            .expect("something to do");
        assert!(choice.outlook.saving > warm.outlook.saving);
        assert!(choice.outlook.cost < warm.outlook.cost);
    }

    /// A cold summary needs 150,000 tokens, a shrink to a third and a turn that is not in the middle; the lossless leaving out needs only the floor and a shrink to half.
    #[test]
    fn a_cold_summary_is_held_to_more_than_a_cold_prune() {
        assert!(cold_compactible(180_000, 50_000, false));
        assert!(!cold_compactible(180_000, 50_000, true));
        assert!(!cold_compactible(100_000, 30_000, false));
        assert!(!cold_compactible(180_000, 70_000, false));
        assert!(cold_reducible(100_000, 45_000));
    }

    /// A prune that brings 520,000 tokens to 240,000, half of them and still over the trigger, would be followed by another rewrite on the next request, so the summary is chosen in the same pass, with the prune kept as the fallback; with no trigger to pass the prune stands.
    #[test]
    fn a_prune_that_leaves_more_than_the_trigger_gives_way_to_a_summary() {
        let prefix = Prefix {
            system: "",
            tools: 20_000,
        };
        let mut history = crate::testkit::heavy_history(false);
        let choice =
            choose(&mut history, &prefix, Some(200_000), &opus(), false).expect("something to do");
        assert!(matches!(choice.planned, Planned::Compact));
        assert!(!choice.fallback.is_empty());
        assert!(choice.fallback_outlook.is_some());
        assert!(choice.after < 200_000);
        let choice = choose(&mut history, &prefix, None, &opus(), false).expect("something to do");
        assert!(matches!(choice.planned, Planned::Light(_)));
    }

    /// A plan that would leave nearly the whole context, as a summary does when the kept tail is huge, is no reduction and is not offered, whatever called for it.
    #[test]
    fn a_plan_that_leaves_nearly_everything_is_not_offered() {
        let prefix = Prefix {
            system: "",
            tools: 20_000,
        };
        let mut history = vec![
            Message::User("a".repeat(4_000)),
            Message::Assistant(Reply::default()),
            Message::User("b".repeat(150_000 * 4)),
        ];
        assert!(choose(&mut history, &prefix, Some(200_000), &opus(), false).is_none());
        assert!(shrinks(100_000, 90_000));
        assert!(!shrinks(100_000, 90_001));
    }

    /// What a plan leaves is the provider's count less only what it removes, as estimated and scaled: 1,000 counted, 400 estimated, 200 left by the estimate, at twice the estimate, leaves 600.
    #[test]
    fn only_the_removed_part_is_estimated() {
        assert_eq!(remainder(1_000, 400, 200, 2.0), 600);
        assert_eq!(remainder(1_000, 400, 500, 2.0), 1_000);
    }

    /// Two replies with a reduction between them say nothing of growth: they leave the sum and the count, so the mean is that of the pairs that remain.
    #[test]
    fn pairs_across_a_reduction_do_not_count() {
        let mut history = vec![
            Message::User("go".into()),
            counted(10_000),
            counted(11_000),
            counted(12_000),
            Message::Pruning(omc_providers::Pruning::default()),
            counted(5_000),
            counted(6_000),
            counted(7_000),
        ];
        assert_eq!(growth(&history), 1_000);
        history.insert(5, Message::User("x".into()));
        assert_eq!(growth(&history), 1_000);
    }

    /// The replay of recorded conversations in `omc-trace` copies the gate's constants, since that crate cannot see this one; the copies are the gate's.
    #[test]
    fn the_simulation_uses_the_gates_constants() {
        use omc_trace::simulate as sim;
        assert_eq!(sim::MIN_CEILING, crate::ceiling::MIN_CEILING);
        assert_eq!(sim::WINDOW_THRESHOLD, compaction::threshold(1_000_000));
        assert_eq!(sim::WORTH_FACTOR, WORTH_FACTOR);
        assert_eq!(sim::FALLBACK_RATIO, FALLBACK_WRITE_RATIO);
        assert_eq!(sim::DEFAULT_GROWTH, DEFAULT_GROWTH);
        assert_eq!(sim::MIN_GROWTH, MIN_GROWTH);
        assert_eq!(sim::GROWTH_REPLIES, GROWTH_REPLIES);
        assert_eq!(sim::MIN_GROWTH_REPLIES, MIN_GROWTH_REPLIES);
        assert_eq!(sim::RETRY_PERCENT, crate::ceiling::RETRY_PERCENT);
        assert_eq!(sim::SUMMARY_RESERVE, compaction::SUMMARY_RESERVE_TOKENS);
        assert_eq!(sim::KEPT_TAIL, compaction::KEEP_RECENT_TOKENS);
        assert_eq!(sim::SUMMARY_TOKENS, compaction::SUMMARY_TOKENS);
        assert_eq!(sim::COLD_COMPACT_FLOOR, COLD_COMPACT_FLOOR);
        assert_eq!(sim::COLD_COMPACT_SHRINK, COLD_COMPACT_SHRINK);
        assert_eq!(sim::MAX_REMAINDER_PERCENT, MAX_REMAINDER_PERCENT);
    }

    /// A model that charges as an Opus model does, or says nothing, and answers nothing.
    struct Charging(bool);

    #[async_trait::async_trait]
    impl ChatModel for Charging {
        /// Answers nothing; the tests only ask what it charges.
        async fn complete(
            &self,
            _request: omc_providers::Request<'_>,
            _sink: &mut dyn omc_providers::Sink,
        ) -> Result<Reply, omc_providers::ProviderError> {
            Err(omc_providers::ProviderError::NoModels)
        }

        /// The prices of an Opus model when it charges.
        fn pricing(&self) -> Option<(omc_providers::Pricing, omc_providers::Retention)> {
            self.0.then_some((
                omc_providers::Pricing {
                    input: 4.0,
                    output: 20.0,
                    cache_read: 0.20,
                    cache_write: 5.0,
                    cache_write_long: 8.0,
                },
                omc_providers::Retention::Short,
            ))
        }
    }

    /// Prices are ratios to the read price: 25 to write, 20 and 100 for a token in and out of a summary; with none known, writing is taken to cost 12.5 and the summary nothing.
    #[test]
    fn prices_are_ratios_with_a_fallback() {
        let known = Prices::of(&Charging(true), &Charging(true));
        assert_eq!(known.write, 25.0);
        assert_eq!(
            (known.summary_input, known.summary_output),
            (Some(20.0), Some(100.0))
        );
        let unknown = Prices::of(&Charging(false), &Charging(false));
        assert_eq!(unknown.write, FALLBACK_WRITE_RATIO);
        assert_eq!(
            (unknown.summary_input, unknown.summary_output),
            (None, None)
        );
    }
}
