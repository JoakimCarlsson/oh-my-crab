//! A what-if replay of recorded conversations under a context ceiling.
//!
//! This is a model, not a measurement. Each conversation chain is replayed request by request
//! and the harness's reduction gate is applied to the recorded context sizes. The replay assumes
//! the conversation would have gone on the same way after a reduction: the same replies, the
//! same tool outputs, the same growth and the same cache misses.
//!
//! The assumptions, in the order they matter:
//!
//! - The gate is the harness's: a context is eligible at the lower of the ceiling and
//!   [`WINDOW_THRESHOLD`] (the threshold of an assumed 1,000,000-token window; the trace does not
//!   record the window); after a declined weighing it is weighed again only once it has grown
//!   by a tenth of that size; with the stable prefix `P`, the size reduced to `A`, the growth
//!   `g` and the model's write to read price ratio, the reduction is made when
//!   `(B - A)^2 / (2 g)` is at least twice `(A - P) * ratio`, or at once at the window threshold.
//! - `P` is the smallest cache read of at least [`MIN_PREFIX_READ`] tokens seen in the chain
//!   after its first request (cold reads of nothing are not a prefix), or the first request's
//!   context when there is none, and never more than that. `A` is `P` plus the summary reserve
//!   and the kept tail. `g` is the mean rise of the simulated context over the last 20 turn
//!   replies, at least 500 and 2,000 when fewer than five say.
//! - A reduction is decided after a turn reply and applies from the next request: the simulated
//!   context is the recorded context less the tokens removed so far, so growth keeps following
//!   the recorded differences.
//! - The removed tokens come off the cache read of a request, and off its cache write when it
//!   is a recorded miss, so a miss keeps its shape with its written tokens scaled to the
//!   simulated context.
//! - A reduction is charged the rewrite of `A - P` tokens at the write price instead of the
//!   read price, one request over the whole context before it at the read price, and a summary
//!   of [`SUMMARY_TOKENS`] tokens at the write price. A reduction that takes effect on a request
//!   that is a recorded miss is not charged the rewrite, since that request writes its whole
//!   context anyway.
//! - The cold rule: a turn request that is a recorded cache miss in its chain is a cold
//!   request. Before it, whatever the ceiling, a context of at least [`COLD_FLOOR`] tokens that
//!   is at least [`COLD_SHRINK`] times `A` is reduced to `A` when `(B - A) * ratio +
//!   (B - A)^2 / (2 g)` is at least twice the summary, which is the only cost: one request
//!   over `B` at the read price and [`SUMMARY_TOKENS`] at the write price. The request then
//!   writes `A` instead of `B`. Such reductions are counted apart, with the saving the gate
//!   expected of them.
//! - Prices are the model's, derived from spans that are almost purely cache read or cache
//!   write, with the write to read ratio 12.5 when one of them cannot be derived.
//! - Requests that belong to no chain (side questions) and models whose cost is not recorded
//!   are left as recorded.

use std::collections::{HashMap, VecDeque};

use serde::{Deserialize, Serialize};

/// The ceilings of a sweep, in tokens, lowest first.
pub const SWEEP: [u64; 5] = [100_000, 150_000, 200_000, 300_000, 400_000];

/// The lowest ceiling the harness takes; a lower one is raised to it.
pub const MIN_CEILING: u64 = 50_000;

/// The size at which a context must be reduced whatever it costs: the threshold of an assumed
/// window of 1,000,000 tokens, the window less 15%.
pub const WINDOW_THRESHOLD: u64 = 850_000;

/// How many times its cost a reduction's saving must be.
pub const WORTH_FACTOR: f64 = 2.0;

/// The write to read price ratio when it cannot be derived.
pub const FALLBACK_RATIO: f64 = 12.5;

/// The growth, in tokens a reply, when fewer than [`MIN_GROWTH_REPLIES`] replies say.
pub const DEFAULT_GROWTH: u64 = 2_000;

/// The least growth, in tokens a reply.
pub const MIN_GROWTH: u64 = 500;

/// How many of the latest replies growth is averaged over.
pub const GROWTH_REPLIES: usize = 20;

/// How few replies are too few to tell the growth by.
pub const MIN_GROWTH_REPLIES: usize = 5;

/// The share of the trigger, in percent, a context must grow by after a declined weighing
/// before it is weighed again.
pub const RETRY_PERCENT: u64 = 10;

/// The tokens a reduced context holds besides the prefix and the kept tail: the summary and the
/// lists of files after it.
pub const SUMMARY_RESERVE: u64 = 4_500;

/// The tokens of the latest messages a reduction keeps as they are.
pub const KEPT_TAIL: u64 = 20_000;

/// The tokens of the summary a reduction writes.
pub const SUMMARY_TOKENS: u64 = 3_000;

/// The smallest cache read taken as showing the stable prefix of a chain.
const MIN_PREFIX_READ: u64 = 1_000;

/// The most chains listed for a ceiling.
const TOP_CHAINS: usize = 10;

/// The least context, in tokens, that is summarized because its request is a cache miss.
pub const COLD_COMPACT_FLOOR: u64 = 150_000;

/// How many times what is left a context summarized at a cache miss must be at least.
pub const COLD_COMPACT_SHRINK: u64 = 3;

/// The most, in percent, of a context that a reduction may leave for it to count.
pub const MAX_REMAINDER_PERCENT: u64 = 90;

/// The most tokens of input a summary request is charged for.
pub const SUMMARY_INPUT_CAP: u64 = 200_000;

/// The input price, as a multiple of the read price, of a model whose input price the spans do
/// not show.
pub const FALLBACK_INPUT_RATIO: f64 = 10.0;

/// The output price, as a multiple of the read price, of a model whose output price the spans do
/// not show.
pub const FALLBACK_OUTPUT_RATIO: f64 = 50.0;

/// The share of a span's tokens that must be of one class for the span to price that class.
const PURE: f64 = 0.999;

/// What the replay keeps of one request.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Rec {
    /// The index of its model.
    pub model: u32,
    /// Whether it is a turn reply, as against a warm-up.
    pub turn: bool,
    /// Whether it is a recorded cache miss.
    pub miss: bool,
    /// Input tokens.
    pub input: u64,
    /// Cache-read tokens.
    pub read: u64,
    /// Cache-write tokens.
    pub write: u64,
    /// Its recorded cost, in US dollars.
    pub cost: f64,
}

/// Reading a request's context.
impl Rec {
    /// Input, cache-read and cache-write tokens.
    fn context(&self) -> u64 {
        self.input + self.read + self.write
    }
}

/// What the spans of one model say its tokens cost.
#[derive(Default)]
struct Sample {
    /// Cost of the spans that are almost purely cache read.
    read_cost: f64,
    /// Their cache-read tokens.
    read_tokens: u64,
    /// Cost of the spans that are almost purely cache write.
    write_cost: f64,
    /// Their cache-write tokens.
    write_tokens: u64,
    /// Cost of the spans that are almost purely uncached input.
    input_cost: f64,
    /// Their input tokens.
    input_tokens: u64,
    /// Cost of the spans that are almost purely output.
    output_cost: f64,
    /// Their output tokens.
    output_tokens: u64,
    /// Requests that were no turn's or warm-up's, such as summaries and side questions.
    asides: u64,
    /// Cost of every span.
    all_cost: f64,
    /// Cache-read tokens plus the cache-write tokens at the fallback ratio, over every span.
    all_weight: f64,
}

/// The prices derived for one model, in US dollars a token.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelPrice {
    /// The model's name.
    pub model: String,
    /// Price of a cache-read token.
    pub read: f64,
    /// Price of a cache-write token.
    pub write: f64,
    /// Price of an uncached input token: from spans that are almost purely input, else
    /// [`FALLBACK_INPUT_RATIO`] times `read`.
    #[serde(default)]
    pub input: f64,
    /// Price of an output token: from spans that are almost purely output, else
    /// [`FALLBACK_OUTPUT_RATIO`] times `read`.
    #[serde(default)]
    pub output: f64,
    /// Whether the trace shows this model writing the summaries: it made most of the requests
    /// that were no turn's or warm-up's.
    #[serde(default)]
    pub summarizer: bool,
    /// How the cache prices were found: `spans` (both from spans of one token class), `read` or
    /// `write` (one from spans, the other at the fallback ratio), `fallback` (from the cost of
    /// all spans at the fallback ratio) or `none` (no cost recorded).
    pub source: String,
}

/// Collects what the spans of each model say about prices.
#[derive(Default)]
pub(crate) struct PriceSamples {
    /// The samples of each model.
    models: HashMap<String, Sample>,
}

/// Collecting samples and working out prices.
impl PriceSamples {
    /// Counts one chat span of `model`; `aside` says it was no turn's or warm-up's.
    pub(crate) fn add(
        &mut self,
        model: &str,
        tokens: (u64, u64, u64, u64),
        cost: f64,
        aside: bool,
    ) {
        let (input, output, read, write) = tokens;
        if cost <= 0.0 && !self.models.contains_key(model) {
            return;
        }
        if !self.models.contains_key(model) {
            self.models.insert(model.to_string(), Sample::default());
        }
        let Some(sample) = self.models.get_mut(model) else {
            return;
        };
        sample.asides += u64::from(aside);
        if cost <= 0.0 {
            return;
        }
        let total = (input + output + read + write) as f64;
        sample.all_cost += cost;
        sample.all_weight += read as f64 + write as f64 * FALLBACK_RATIO;
        if read as f64 >= total * PURE {
            sample.read_cost += cost;
            sample.read_tokens += read;
        }
        if write as f64 >= total * PURE {
            sample.write_cost += cost;
            sample.write_tokens += write;
        }
        if input as f64 >= total * PURE {
            sample.input_cost += cost;
            sample.input_tokens += input;
        }
        if output as f64 >= total * PURE {
            sample.output_cost += cost;
            sample.output_tokens += output;
        }
    }

    /// The prices of every model sampled, by name.
    pub(crate) fn finish(&self) -> Vec<ModelPrice> {
        let summarizer = self
            .models
            .iter()
            .filter(|(_, s)| s.asides > 0)
            .max_by(|a, b| a.1.asides.cmp(&b.1.asides).then_with(|| b.0.cmp(a.0)))
            .map(|(model, _)| model.clone());
        let mut prices: Vec<ModelPrice> = self
            .models
            .iter()
            .map(|(model, s)| {
                let read = (s.read_tokens > 0).then_some(s.read_cost / s.read_tokens as f64);
                let write = (s.write_tokens > 0).then_some(s.write_cost / s.write_tokens as f64);
                let (read, write, source) = match (read, write) {
                    (Some(r), Some(w)) => (r, w, "spans"),
                    (Some(r), None) => (r, r * FALLBACK_RATIO, "read"),
                    (None, Some(w)) => (w / FALLBACK_RATIO, w, "write"),
                    (None, None) if s.all_weight > 0.0 => {
                        let r = s.all_cost / s.all_weight;
                        (r, r * FALLBACK_RATIO, "fallback")
                    }
                    (None, None) => (0.0, 0.0, "none"),
                };
                let input = if s.input_tokens > 0 {
                    s.input_cost / s.input_tokens as f64
                } else {
                    read * FALLBACK_INPUT_RATIO
                };
                let output = if s.output_tokens > 0 {
                    s.output_cost / s.output_tokens as f64
                } else {
                    read * FALLBACK_OUTPUT_RATIO
                };
                ModelPrice {
                    model: model.clone(),
                    read,
                    write,
                    input,
                    output,
                    summarizer: summarizer.as_deref() == Some(model.as_str()),
                    source: source.to_string(),
                }
            })
            .collect();
        prices.sort_by(|a, b| a.model.cmp(&b.model));
        prices
    }
}

/// One chain of the most expensive, replayed.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ChainSim {
    /// The model of the chain's first request.
    pub model: String,
    /// The name the trace gives the chain, when it does.
    pub name: Option<String>,
    /// Requests in it.
    pub requests: u64,
    /// Recorded cost, in US dollars.
    pub recorded_usd: f64,
    /// Simulated cost, in US dollars.
    pub simulated_usd: f64,
    /// Largest recorded context.
    pub recorded_peak: u64,
    /// Largest simulated context.
    pub simulated_peak: u64,
    /// Reductions simulated.
    pub reductions: u64,
}

/// The recorded and simulated cost of one model.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelSim {
    /// The model's name.
    pub model: String,
    /// Recorded cost, in US dollars.
    pub recorded_usd: f64,
    /// Simulated cost, in US dollars.
    pub simulated_usd: f64,
}

/// The replay under one ceiling.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SimRow {
    /// The ceiling, in tokens.
    pub ceiling: u64,
    /// Recorded cost of everything, in US dollars.
    pub recorded_usd: f64,
    /// Simulated cost of everything, in US dollars.
    pub simulated_usd: f64,
    /// Reductions simulated.
    pub reductions: u64,
    /// Of those, the reductions made at a cache miss: the whole context was written again
    /// anyway, so only the summary cost.
    #[serde(default)]
    pub cold_reductions: u64,
    /// What the cold reductions were expected to gain, in US dollars: the tokens not written at
    /// the write price and the later reads they save, less the summary; it is the gate's figure,
    /// not a measured difference.
    #[serde(default)]
    pub cold_saving_usd: f64,
    /// Weighings that found a reduction would not pay.
    pub declined: u64,
    /// Requests of models with no recorded cost, left as recorded.
    pub unpriced_requests: u64,
    /// Each model's recorded and simulated cost.
    pub models: Vec<ModelSim>,
    /// The ten chains that cost most.
    pub chains: Vec<ChainSim>,
}

/// Reading the saving of a row.
impl SimRow {
    /// Recorded less simulated cost, in US dollars.
    pub fn saving_usd(&self) -> f64 {
        self.recorded_usd - self.simulated_usd
    }

    /// The saving as a percentage of the recorded cost.
    pub fn saving_percent(&self) -> f64 {
        if self.recorded_usd > 0.0 {
            self.saving_usd() * 100.0 / self.recorded_usd
        } else {
            0.0
        }
    }
}

/// What a replay of one chain under one ceiling came to.
struct Outcome {
    /// Recorded cost of the chain.
    recorded: f64,
    /// Simulated cost of the chain.
    simulated: f64,
    /// Largest recorded context.
    recorded_peak: u64,
    /// Largest simulated context.
    simulated_peak: u64,
    /// Reductions made.
    reductions: u64,
    /// Reductions made because the request was a cache miss, counted in `reductions` too.
    cold_reductions: u64,
    /// What those were expected to gain, in US dollars.
    cold_saving: f64,
    /// Weighings that declined.
    declined: u64,
    /// Requests left as recorded for want of a price.
    unpriced: u64,
    /// Recorded and simulated cost by model index.
    by_model: Vec<(u32, f64, f64)>,
}

/// A reduction decided and not yet applied.
struct Pending {
    /// Tokens it removes from the context.
    removed: u64,
    /// Tokens it rewrites.
    rewrite: u64,
}

/// The totals of one ceiling while chains are added.
struct Row {
    /// The ceiling, in tokens.
    ceiling: u64,
    /// Recorded cost of the chains.
    recorded: f64,
    /// Simulated cost of the chains.
    simulated: f64,
    /// Reductions.
    reductions: u64,
    /// Reductions made at a cache miss, counted in `reductions` too.
    cold_reductions: u64,
    /// What those were expected to gain, in US dollars.
    cold_saving: f64,
    /// Declined weighings.
    declined: u64,
    /// Requests left as recorded.
    unpriced: u64,
    /// Recorded and simulated cost of the chains by model name.
    models: HashMap<String, (f64, f64)>,
    /// The most expensive chains so far, dearest first.
    top: Vec<ChainSim>,
}

/// Replays chains under several ceilings at once.
pub(crate) struct Simulator {
    /// Prices by model name, read then write.
    prices: HashMap<String, (f64, f64)>,
    /// Input and output prices by model name.
    summary_prices: HashMap<String, (f64, f64)>,
    /// The input and output prices of the model the trace shows writes the summaries, when it
    /// shows one.
    summarizer: Option<(f64, f64)>,
    /// One row for each ceiling.
    rows: Vec<Row>,
}

/// The mean rise of `window`, the latest simulated contexts, a reply: falls count as no rise;
/// at least [`MIN_GROWTH`], and [`DEFAULT_GROWTH`] when fewer than [`MIN_GROWTH_REPLIES`] say.
fn growth(window: &VecDeque<u64>) -> u64 {
    if window.len() < MIN_GROWTH_REPLIES {
        return DEFAULT_GROWTH;
    }
    let rises: u64 = window
        .iter()
        .zip(window.iter().skip(1))
        .map(|(before, after)| after.saturating_sub(*before))
        .sum();
    (rises / (window.len() as u64 - 1)).max(MIN_GROWTH)
}

/// What a summary of `span` tokens costs, in US dollars, at the input and output prices of
/// `summary`: the span, up to [`SUMMARY_INPUT_CAP`] tokens, as uncached input, and
/// [`SUMMARY_TOKENS`] of output.
fn summary_dollars(span: u64, summary: (f64, f64)) -> f64 {
    span.min(SUMMARY_INPUT_CAP) as f64 * summary.0 + SUMMARY_TOKENS as f64 * summary.1
}

/// What a reduction to `after` tokens is expected to gain, in token-reads, for a request that is
/// a cache miss and so writes its whole context of `before` tokens whatever is done, when the
/// context grows `growth` tokens a reply and a token costs `ratio` times as much to write as to
/// read, and the summary costs `summary` token-reads; `None` when it is not worth making. Only a
/// summary is modelled: a context under [`COLD_COMPACT_FLOOR`], or one that is not at least
/// [`COLD_COMPACT_SHRINK`] times `after`, is left. The saving is the `before - after` tokens not
/// written, at the write price, plus the reads of them until the context has grown back, and
/// the cost is the summary. It is made when the saving is at least [`WORTH_FACTOR`] times the
/// cost, and the gain is the saving less the cost.
fn cold_gain(before: u64, after: u64, growth: u64, ratio: f64, summary: f64) -> Option<f64> {
    if before < COLD_COMPACT_FLOOR || before < COLD_COMPACT_SHRINK * after {
        return None;
    }
    let gap = (before - after) as f64;
    let saving = gap * ratio + gap * gap / (2.0 * growth.max(1) as f64);
    (saving >= WORTH_FACTOR * summary).then_some(saving - summary)
}

/// Replays `recs` under `ceiling` with the price of each model index in `prices`, read then
/// write, where a price of 0 means none is known, and the input and output prices of the model
/// that writes the summaries in `summary`.
fn replay(recs: &[Rec], prices: &[(f64, f64)], summary: (f64, f64), ceiling: u64) -> Outcome {
    let first = recs.first().map_or(0, Rec::context);
    let prefix = recs
        .iter()
        .skip(1)
        .map(|rec| rec.read)
        .filter(|read| *read >= MIN_PREFIX_READ)
        .min()
        .unwrap_or(first)
        .min(first);
    let after = prefix + SUMMARY_RESERVE + KEPT_TAIL;
    let trigger = ceiling.clamp(MIN_CEILING, WINDOW_THRESHOLD);
    let margin = trigger / 100 * RETRY_PERCENT;
    let mut outcome = Outcome {
        recorded: 0.0,
        simulated: 0.0,
        recorded_peak: 0,
        simulated_peak: 0,
        reductions: 0,
        declined: 0,
        cold_reductions: 0,
        cold_saving: 0.0,
        unpriced: 0,
        by_model: Vec::new(),
    };
    let mut removed = 0;
    let mut idle_at: Option<u64> = None;
    let mut window: VecDeque<u64> = VecDeque::new();
    let mut pending: Option<Pending> = None;
    let mut extra = 0.0;
    for rec in recs {
        let (read_price, write_price) = prices.get(rec.model as usize).copied().unwrap_or_default();
        if let Some(applied) = pending.take() {
            removed += applied.removed;
            let rewrite = if rec.miss {
                0.0
            } else {
                applied.rewrite as f64 * (write_price - read_price)
            };
            extra = summary_dollars(applied.removed, summary) + rewrite;
        }
        if rec.miss && rec.turn && read_price > 0.0 {
            let before = rec.context().saturating_sub(removed);
            let dollars = summary_dollars(before.saturating_sub(after), summary);
            let gain = cold_gain(
                before,
                after,
                growth(&window),
                write_price / read_price,
                dollars / read_price,
            );
            if let Some(net) = gain {
                removed += before - after;
                extra += dollars;
                idle_at = None;
                outcome.reductions += 1;
                outcome.cold_reductions += 1;
                outcome.cold_saving += net * read_price;
            }
        }
        let context = rec.context();
        let simulated_context = context.saturating_sub(removed);
        let cut = context - simulated_context;
        let (cut_read, cut_write) = if rec.miss {
            let write = cut.min(rec.write);
            ((cut - write).min(rec.read), write)
        } else {
            let read = cut.min(rec.read);
            (read, (cut - read).min(rec.write))
        };
        let simulated = (rec.cost - read_price * cut_read as f64 - write_price * cut_write as f64)
            .max(0.0)
            + std::mem::take(&mut extra);
        outcome.recorded += rec.cost;
        outcome.simulated += simulated;
        outcome.recorded_peak = outcome.recorded_peak.max(context);
        outcome.simulated_peak = outcome.simulated_peak.max(simulated_context);
        match outcome.by_model.iter_mut().find(|m| m.0 == rec.model) {
            Some(entry) => {
                entry.1 += rec.cost;
                entry.2 += simulated;
            }
            None => outcome.by_model.push((rec.model, rec.cost, simulated)),
        }
        if read_price <= 0.0 {
            outcome.unpriced += 1;
            continue;
        }
        if !rec.turn {
            continue;
        }
        window.push_back(simulated_context);
        if window.len() > GROWTH_REPLIES + 1 {
            window.pop_front();
        }
        if simulated_context < trigger
            || idle_at.is_some_and(|idle| simulated_context < idle + margin)
        {
            continue;
        }
        if after * 100 > simulated_context * MAX_REMAINDER_PERCENT {
            idle_at = Some(simulated_context);
            continue;
        }
        let gap = (simulated_context - after) as f64;
        let saving = gap * gap / (2.0 * growth(&window) as f64);
        let cost = (after - prefix) as f64 * write_price / read_price
            + summary_dollars(simulated_context - after, summary) / read_price;
        if simulated_context >= WINDOW_THRESHOLD || saving >= WORTH_FACTOR * cost {
            pending = Some(Pending {
                removed: simulated_context - after,
                rewrite: after - prefix,
            });
            idle_at = None;
            outcome.reductions += 1;
        } else {
            idle_at = Some(simulated_context);
            outcome.declined += 1;
        }
    }
    outcome
}

/// Adding chains to a simulator and reading the rows.
impl Simulator {
    /// A simulator with the model `prices`, replaying under each of `ceilings`.
    pub(crate) fn new(prices: &[ModelPrice], ceilings: &[u64]) -> Self {
        Self {
            prices: prices
                .iter()
                .map(|p| (p.model.clone(), (p.read, p.write)))
                .collect(),
            summary_prices: prices
                .iter()
                .map(|p| (p.model.clone(), (p.input, p.output)))
                .collect(),
            summarizer: prices
                .iter()
                .find(|p| p.summarizer)
                .map(|p| (p.input, p.output)),
            rows: ceilings
                .iter()
                .map(|ceiling| Row {
                    ceiling: *ceiling,
                    recorded: 0.0,
                    simulated: 0.0,
                    reductions: 0,
                    declined: 0,
                    unpriced: 0,
                    cold_reductions: 0,
                    cold_saving: 0.0,
                    models: HashMap::new(),
                    top: Vec::new(),
                })
                .collect(),
        }
    }

    /// Replays one chain, `recs` in order, whose requests name their models by index into
    /// `names`, under every ceiling; `name` is what the trace calls the chain.
    pub(crate) fn add_chain(&mut self, recs: &[Rec], name: Option<&str>, names: &[String]) {
        if recs.is_empty() {
            return;
        }
        let prices: Vec<(f64, f64)> = names
            .iter()
            .map(|model| self.prices.get(model).copied().unwrap_or_default())
            .collect();
        let summary = self.summarizer.unwrap_or_else(|| {
            names
                .get(recs[0].model as usize)
                .and_then(|model| self.summary_prices.get(model))
                .copied()
                .unwrap_or_default()
        });
        for row in &mut self.rows {
            let outcome = replay(recs, &prices, summary, row.ceiling);
            row.recorded += outcome.recorded;
            row.simulated += outcome.simulated;
            row.reductions += outcome.reductions;
            row.declined += outcome.declined;
            row.unpriced += outcome.unpriced;
            row.cold_reductions += outcome.cold_reductions;
            row.cold_saving += outcome.cold_saving;
            for (model, recorded, simulated) in &outcome.by_model {
                let model = names.get(*model as usize).map_or("", String::as_str);
                if !row.models.contains_key(model) {
                    row.models.insert(model.to_string(), (0.0, 0.0));
                }
                if let Some(entry) = row.models.get_mut(model) {
                    entry.0 += recorded;
                    entry.1 += simulated;
                }
            }
            let worth_listing = row.top.len() < TOP_CHAINS
                || row
                    .top
                    .last()
                    .is_some_and(|least| outcome.recorded > least.recorded_usd);
            if worth_listing {
                let model = names
                    .get(recs[0].model as usize)
                    .cloned()
                    .unwrap_or_default();
                row.top.push(ChainSim {
                    model,
                    name: name.map(str::to_string),
                    requests: recs.len() as u64,
                    recorded_usd: outcome.recorded,
                    simulated_usd: outcome.simulated,
                    recorded_peak: outcome.recorded_peak,
                    simulated_peak: outcome.simulated_peak,
                    reductions: outcome.reductions,
                });
                row.top
                    .sort_by(|a, b| b.recorded_usd.total_cmp(&a.recorded_usd));
                row.top.truncate(TOP_CHAINS);
            }
        }
    }

    /// The rows, given the recorded cost of everything, `total`, and of each model in
    /// `recorded_by_model`; what no chain holds stays as recorded.
    pub(crate) fn finish(self, total: f64, recorded_by_model: &[(String, f64)]) -> Vec<SimRow> {
        self.rows
            .into_iter()
            .map(|row| {
                let models = recorded_by_model
                    .iter()
                    .map(|(model, recorded)| {
                        let (chain_recorded, chain_simulated) =
                            row.models.get(model).copied().unwrap_or_default();
                        ModelSim {
                            model: model.clone(),
                            recorded_usd: *recorded,
                            simulated_usd: recorded - chain_recorded + chain_simulated,
                        }
                    })
                    .collect();
                SimRow {
                    ceiling: row.ceiling,
                    recorded_usd: total,
                    simulated_usd: total - row.recorded + row.simulated,
                    reductions: row.reductions,
                    declined: row.declined,
                    unpriced_requests: row.unpriced,
                    cold_reductions: row.cold_reductions,
                    cold_saving_usd: row.cold_saving,
                    models,
                    chains: row.top,
                }
            })
            .collect()
    }
}

/// The ceilings a `--simulate-ceiling` value names: `sweep` for [`SWEEP`], else one whole number
/// of tokens that may end in `k` or `m`, raised to the lowest ceiling the harness takes; `None`
/// when it is neither.
pub fn parse_ceilings(value: &str) -> Option<Vec<u64>> {
    let value = value.trim().to_ascii_lowercase();
    if value == "sweep" {
        return Some(SWEEP.to_vec());
    }
    let (digits, scale) = match value.strip_suffix('k') {
        Some(digits) => (digits, 1_000),
        None => match value.strip_suffix('m') {
            Some(digits) => (digits, 1_000_000),
            None => (value.as_str(), 1),
        },
    };
    let tokens = digits.trim().parse::<u64>().ok()?.checked_mul(scale)?;
    (tokens > 0).then(|| vec![tokens.max(MIN_CEILING)])
}

#[cfg(test)]
/// Tests of the replay of chains under a ceiling.
mod tests {
    use super::*;

    /// The price of a read token in the tests, in US dollars.
    const READ: f64 = 0.000_001;

    /// A turn request whose cost follows from its tokens at the test prices.
    fn rec(read: u64, write: u64) -> Rec {
        Rec {
            model: 0,
            turn: true,
            miss: false,
            input: 4,
            read,
            write,
            cost: (read as f64 + write as f64 * 12.5) * READ,
        }
    }

    /// A chain whose context grows by `step` tokens a reply from `from` to `to`.
    fn growing(from: u64, to: u64, step: u64) -> Vec<Rec> {
        let mut recs = vec![rec(0, from)];
        let mut context = from;
        while context < to {
            recs.push(rec(context, step));
            context += step;
        }
        recs
    }

    /// The prices of the tests for one model.
    fn prices() -> Vec<(f64, f64)> {
        vec![(READ, READ * 12.5)]
    }

    /// The input and output prices of the model that writes the summaries in the tests, at the
    /// fallback ratios.
    fn summary() -> (f64, f64) {
        (READ * FALLBACK_INPUT_RATIO, READ * FALLBACK_OUTPUT_RATIO)
    }

    /// A model price entry for the tests.
    fn priced(model: &str, summarizer: bool, scale: f64) -> ModelPrice {
        ModelPrice {
            model: model.into(),
            read: READ,
            write: READ * 12.5,
            input: READ * 10.0 * scale,
            output: READ * 50.0 * scale,
            summarizer,
            source: "spans".into(),
        }
    }

    /// A chain growing 1.2k a reply to 500k is reduced and costs well under what was recorded.
    #[test]
    fn a_slow_chain_is_reduced_and_cheaper() {
        let recs = growing(36_000, 500_000, 1_200);
        let outcome = replay(&recs, &prices(), summary(), 200_000);
        assert!(outcome.reductions >= 1);
        assert!(outcome.simulated < outcome.recorded * 0.6);
        assert!(outcome.simulated_peak < outcome.recorded_peak);
        assert!(outcome.simulated_peak < 300_000);
    }

    /// A chain that stays under the ceiling is left as recorded.
    #[test]
    fn a_chain_under_the_ceiling_is_unchanged() {
        let recs = growing(36_000, 150_000, 1_200);
        let outcome = replay(&recs, &prices(), summary(), 200_000);
        assert_eq!(outcome.reductions, 0);
        assert_eq!(outcome.declined, 0);
        assert_eq!(outcome.simulated, outcome.recorded);
        assert_eq!(outcome.simulated_peak, outcome.recorded_peak);
    }

    /// A short chain that grows fast reaches the ceiling but a reduction would not pay, so the
    /// gate declines and the cost is unchanged.
    #[test]
    fn a_fast_short_chain_is_declined() {
        let recs = growing(100_000, 260_000, 20_000);
        let outcome = replay(&recs, &prices(), summary(), 100_000);
        assert_eq!(outcome.reductions, 0);
        assert!(outcome.declined >= 1);
        assert_eq!(outcome.simulated, outcome.recorded);
    }

    /// A recorded miss has its written tokens scaled to the simulated context after a reduction.
    #[test]
    fn a_miss_is_scaled_to_the_simulated_context() {
        let mut recs = growing(36_000, 400_000, 1_200);
        let base = replay(&recs, &prices(), summary(), 200_000);
        let context = recs[recs.len() - 1].context();
        let miss = Rec {
            miss: true,
            ..rec(0, context)
        };
        recs.push(miss);
        let with = replay(&recs, &prices(), summary(), 200_000);
        let added = with.simulated - base.simulated;
        assert!(base.reductions >= 1);
        assert!(added > 0.0 && added < miss.cost * 0.8);
        assert!((with.recorded - base.recorded - miss.cost).abs() < 1e-9);
    }

    /// The window threshold forces a reduction whatever it costs.
    #[test]
    fn the_window_threshold_forces_a_reduction() {
        let recs = growing(100_000, 880_000, 90_000);
        let outcome = replay(&recs, &prices(), summary(), 900_000);
        assert!(outcome.reductions >= 1);
    }

    /// A sweep lists the ceilings lowest first, and each row saves money on a slow chain.
    #[test]
    fn the_sweep_is_ordered_and_saves_on_a_slow_chain() {
        let ceilings = parse_ceilings("sweep").unwrap();
        assert_eq!(ceilings, SWEEP);
        assert!(ceilings.windows(2).all(|pair| pair[0] < pair[1]));
        let book = [priced("m", false, 1.0)];
        let mut simulator = Simulator::new(&book, &ceilings);
        let recs = growing(36_000, 500_000, 1_200);
        let total: f64 = recs.iter().map(|r| r.cost).sum();
        simulator.add_chain(&recs, None, &["m".to_string()]);
        let rows = simulator.finish(total, &[("m".to_string(), total)]);
        let order: Vec<u64> = rows.iter().map(|row| row.ceiling).collect();
        assert_eq!(order, SWEEP);
        assert!(rows.iter().all(|row| row.saving_usd() > 0.0));
        assert!(rows[2].saving_percent() > 20.0);
        assert_eq!(rows[2].chains.len(), 1);
        assert_eq!(rows[2].models[0].recorded_usd, total);
    }

    /// A chain of `from` to `to` tokens growing `step` a reply, ending with a request that is a
    /// cache miss over the whole context.
    fn growing_then_missing(from: u64, to: u64, step: u64) -> Vec<Rec> {
        let mut recs = growing(from, to, step);
        let context = recs[recs.len() - 1].context() + step;
        recs.push(Rec {
            miss: true,
            ..rec(0, context)
        });
        recs
    }

    /// A cold context of 300,000 tokens reduced to 52,000 passes; one under 150,000, one that
    /// would keep more than a third and one whose summary costs more than it saves do not.
    #[test]
    fn the_cold_gate_has_a_floor_and_needs_something_to_remove() {
        let gain = cold_gain(300_000, 52_000, 1_200, 12.5, 1_000_000.0).expect("passes");
        assert!(gain > 0.0);
        assert_eq!(cold_gain(140_000, 30_000, 1_200, 12.5, 1_000.0), None);
        assert!(cold_gain(150_000, 30_000, 1_200, 12.5, 1_000.0).is_some());
        assert_eq!(cold_gain(180_000, 70_000, 1_200, 12.5, 1_000.0), None);
        assert_eq!(cold_gain(300_000, 52_000, 1_200, 12.5, 1e12), None);
    }

    /// A summary is charged as uncached input up to the cap plus its output, at the summarizer's
    /// prices.
    #[test]
    fn a_summary_is_charged_at_input_and_output_prices() {
        let dollars = summary_dollars(1_000_000, (2e-6, 10e-6));
        assert!((dollars - (200_000.0 * 2e-6 + 3_000.0 * 10e-6)).abs() < 1e-12);
        let small = summary_dollars(50_000, (2e-6, 10e-6));
        assert!((small - (50_000.0 * 2e-6 + 3_000.0 * 10e-6)).abs() < 1e-12);
    }

    /// A cache miss in a chain far under the ceiling reduces the context first, so the request
    /// writes less, and the reduction is counted as cold with a gain.
    #[test]
    fn a_miss_under_the_ceiling_is_reduced_cold() {
        let recs = growing_then_missing(36_000, 260_000, 1_200);
        let cold = replay(&recs, &prices(), summary(), 400_000);
        assert_eq!(cold.reductions, 1);
        assert_eq!(cold.cold_reductions, 1);
        assert!(cold.cold_saving > 0.0);
        assert!(cold.simulated < cold.recorded);
        assert!(cold.simulated_peak < cold.recorded_peak);
        let warm: Vec<Rec> = recs
            .iter()
            .map(|rec| Rec {
                miss: false,
                ..*rec
            })
            .collect();
        let none = replay(&warm, &prices(), summary(), 400_000);
        assert_eq!(none.cold_reductions, 0);
        assert_eq!(none.simulated, none.recorded);
    }

    /// A miss under 150,000 tokens, or one that a summary would not bring to a third, is left
    /// alone, and so is one whose summary is dear enough to cost more than half of what it saves.
    #[test]
    fn a_small_or_dear_cold_context_is_not_reduced() {
        for recs in [
            growing_then_missing(20_000, 70_000, 1_200),
            growing_then_missing(36_000, 120_000, 1_200),
            growing_then_missing(36_000, 160_000, 1_200),
        ] {
            let outcome = replay(&recs, &prices(), summary(), 400_000);
            assert_eq!(outcome.reductions, 0);
            assert_eq!(outcome.simulated, outcome.recorded);
        }
        let recs = growing_then_missing(36_000, 260_000, 1_200);
        let dear = (READ * 1_000.0, READ * 5_000.0);
        assert_eq!(replay(&recs, &prices(), dear, 400_000).cold_reductions, 0);
    }

    /// The cold reductions are reported apart in the rows of a sweep, and the model the trace
    /// shows writing summaries sets what they cost.
    #[test]
    fn the_rows_report_cold_reductions_apart() {
        let recs = growing_then_missing(36_000, 260_000, 1_200);
        let total: f64 = recs.iter().map(|r| r.cost).sum();
        let names = ["m".to_string()];
        let mut costs = Vec::new();
        for scale in [1.0, 1_000.0] {
            let book = [priced("m", false, 1.0), priced("s", true, scale)];
            let mut simulator = Simulator::new(&book, &SWEEP);
            simulator.add_chain(&recs, None, &names);
            let rows = simulator.finish(total, &[("m".to_string(), total)]);
            costs.push((rows[4].cold_reductions, rows[4].simulated_usd));
            if scale == 1.0 {
                assert!(rows[4].cold_saving_usd > 0.0);
                assert!(rows[4].saving_usd() > 0.0);
            }
        }
        assert_eq!(costs[0].0, 1);
        assert_eq!(costs[1].0, 0);
        assert!(costs[1].1 > costs[0].1);
    }

    /// Ceilings parse as numbers with suffixes, raised to the lowest, and `sweep` names five.
    #[test]
    fn ceilings_parse() {
        assert_eq!(parse_ceilings("150k"), Some(vec![150_000]));
        assert_eq!(parse_ceilings("1m"), Some(vec![1_000_000]));
        assert_eq!(parse_ceilings("10"), Some(vec![50_000]));
        assert_eq!(parse_ceilings("lots"), None);
        assert_eq!(parse_ceilings("0"), None);
    }

    /// Prices come from spans of one token class, with the fallback ratio for the other; input
    /// and output prices come from spans of those classes, else from the read price, and the
    /// model that made most of the requests that were no turn's or warm-up's writes the summaries.
    #[test]
    fn prices_are_derived_from_pure_spans() {
        let mut samples = PriceSamples::default();
        samples.add("a", (0, 0, 1_000_000, 0), 0.5, false);
        samples.add("a", (0, 0, 0, 1_000_000), 5.0, false);
        samples.add("a", (1_000_000, 0, 0, 0), 4.0, true);
        samples.add("a", (0, 1_000_000, 0, 0), 20.0, true);
        samples.add("b", (0, 0, 1_000_000, 0), 0.3, false);
        samples.add("c", (100, 100, 1_000, 1_000), 1.0, false);
        let prices = samples.finish();
        assert_eq!(prices[0].source, "spans");
        assert!((prices[0].read - 0.5e-6).abs() < 1e-12);
        assert!((prices[0].write - 5e-6).abs() < 1e-12);
        assert!((prices[0].input - 4e-6).abs() < 1e-12);
        assert!((prices[0].output - 20e-6).abs() < 1e-12);
        assert!(prices[0].summarizer && !prices[1].summarizer && !prices[2].summarizer);
        assert_eq!(prices[1].source, "read");
        assert!((prices[1].write / prices[1].read - 12.5).abs() < 1e-9);
        assert!((prices[1].input / prices[1].read - FALLBACK_INPUT_RATIO).abs() < 1e-9);
        assert!((prices[1].output / prices[1].read - FALLBACK_OUTPUT_RATIO).abs() < 1e-9);
        assert_eq!(prices[2].source, "fallback");
    }
}
