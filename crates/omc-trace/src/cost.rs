//! What the model requests of exported span files cost and why: tokens and recorded cost by
//! model, purpose and context size, the conversations the requests belong to, the requests that
//! missed the prompt cache and the reductions that made a context smaller.
//!
//! Requests of one session interleave the main conversation and its subagents. A request that
//! names its conversation (a subagent id, or a warm-up for a conversation other than the main
//! one) goes to the chain of that name; every other request is placed by the rule: it continues
//! the chain whose last context (input, cache read and cache write tokens) its cache read
//! equals, within a small tolerance. A request that matches none but whose context carries on
//! from a chain's (it has not shrunk and has grown by no more than a normal step) is that chain's
//! cache miss; one that fell by more than a fifth from a large context is that chain's
//! reduction; anything else starts a chain. Only the state of each live chain is kept, at most
//! [`MAX_CHAINS`] a session, so memory does not grow with the length of a file.
//!
//! No price is inferred: the trace records the cost of each request, and these figures sum it.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::simulate::{ModelPrice, PriceSamples, Rec, SimRow, Simulator};

/// The most chains kept live for one session; the one idle longest is retired for a new one.
const MAX_CHAINS: usize = 48;

/// The tolerance, in tokens, added to a hundredth of the previous context when a cache read is
/// matched to it.
const MATCH_SLACK: u64 = 256;

/// The growth, in tokens, a request may add to the previous context and still carry on from it.
const STEP_FLOOR: u64 = 20_000;

/// The smallest context, in tokens, whose fall by a fifth is taken as a reduction.
const DROP_FLOOR: u64 = 150_000;

/// The upper edges, in tokens, of the context bands; the last band has no upper edge.
pub const BAND_EDGES: [u64; 4] = [100_000, 200_000, 300_000, 500_000];

/// The labels of the context bands.
pub const BAND_LABELS: [&str; 5] = ["<100k", "100-200k", "200-300k", "300-500k", ">500k"];

/// The upper edges, in seconds, of the idle-gap buckets; the last bucket has no upper edge.
pub const GAP_EDGES: [u64; 5] = [60, 300, 600, 1800, 3600];

/// The labels of the idle-gap buckets.
pub const GAP_LABELS: [&str; 6] = ["<1m", "1-5m", "5-10m", "10-30m", "30-60m", ">1h"];

/// The upper edges, in requests, of the chain-length buckets; the last bucket has no upper edge.
pub const LENGTH_EDGES: [u64; 7] = [1, 2, 5, 10, 20, 50, 100];

/// The labels of the chain-length buckets.
pub const LENGTH_LABELS: [&str; 8] = ["1", "2", "3-5", "6-10", "11-20", "21-50", "51-100", ">100"];

/// The width, in tokens, of one bin of a [`Histogram`].
const BIN_WIDTH: u64 = 256;

/// The most bins a [`Histogram`] grows to; larger values land in the last bin.
const MAX_BINS: usize = 8192;

/// Why a model request was made.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Purpose {
    /// A request for a turn's reply.
    Turn,
    /// A request that keeps a conversation's cache warm.
    Warm,
    /// Any other request, such as a side question.
    Other,
}

/// What the collector reads of one chat span.
pub(crate) struct Request<'a> {
    /// The session it belongs to.
    pub session: i64,
    /// The model it went to.
    pub model: &'a str,
    /// Why it was made.
    pub purpose: Purpose,
    /// The conversation it names, when the trace records one.
    pub identity: Option<&'a str>,
    /// When it started, in nanoseconds since the epoch.
    pub start: u64,
    /// When it ended, in nanoseconds since the epoch.
    pub end: u64,
    /// Input tokens.
    pub input: u64,
    /// Output tokens.
    pub output: u64,
    /// Cache-read tokens.
    pub read: u64,
    /// Cache-write tokens.
    pub write: u64,
    /// The recorded cost, in US dollars.
    pub cost: f64,
}

/// Counts in bins of equal width, for percentiles of a stream without keeping its values.
#[derive(Default)]
struct Histogram {
    /// The count of each bin.
    bins: Vec<u64>,
    /// Values added.
    count: u64,
    /// The largest value added.
    max: u64,
}

/// Adding to a histogram and reading percentiles from it.
impl Histogram {
    /// Counts one `value`.
    fn add(&mut self, value: u64) {
        let bin = ((value / BIN_WIDTH) as usize).min(MAX_BINS - 1);
        if self.bins.len() <= bin {
            self.bins.resize(bin + 1, 0);
        }
        self.bins[bin] += 1;
        self.count += 1;
        self.max = self.max.max(value);
    }

    /// The value at rank `p` (from 0 to 1, nearest rank), to the width of a bin and never above
    /// the largest value; 0 when empty.
    fn percentile(&self, p: f64) -> u64 {
        if self.count == 0 {
            return 0;
        }
        let rank = ((self.count as f64 * p).ceil() as u64).clamp(1, self.count);
        let mut seen = 0;
        for (index, bin) in self.bins.iter().enumerate() {
            seen += bin;
            if seen >= rank {
                return (index as u64 * BIN_WIDTH + BIN_WIDTH / 2).min(self.max);
            }
        }
        self.max
    }
}

/// Requests and recorded cost of one group.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Split {
    /// Requests.
    pub requests: u64,
    /// Recorded cost, in US dollars.
    pub cost_usd: f64,
}

/// Tokens by class and recorded cost of one model.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelCost {
    /// The model's name.
    pub model: String,
    /// Requests of every purpose.
    pub requests: u64,
    /// Input tokens.
    pub input_tokens: u64,
    /// Output tokens.
    pub output_tokens: u64,
    /// Cache-read tokens.
    pub cache_read_tokens: u64,
    /// Cache-write tokens.
    pub cache_write_tokens: u64,
    /// Recorded cost of every purpose.
    pub cost_usd: f64,
    /// Requests for turn replies and their cost.
    pub turn: Split,
    /// Warm-up requests and their cost.
    pub warm: Split,
    /// Requests of any other purpose and their cost.
    pub other: Split,
}

/// Requests and cost of one context band.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Band {
    /// The band's label.
    pub label: String,
    /// Requests whose context falls in it.
    pub requests: u64,
    /// Their recorded cost, in US dollars.
    pub cost_usd: f64,
}

/// The size of the requests' contexts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ContextStats {
    /// Median of input, cache-read and cache-write tokens over every request.
    pub median: u64,
    /// 90th percentile of the same.
    pub p90: u64,
    /// The largest.
    pub max: u64,
    /// Median growth of the context from one turn reply to the next of its chain.
    pub median_growth: u64,
    /// Requests and cost in each band, smallest first.
    pub bands: Vec<Band>,
}

/// The conversations the requests were grouped into.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ChainStats {
    /// Chains.
    pub count: u64,
    /// Chains grouped by a recorded subagent or conversation name.
    pub identified: u64,
    /// Chains of 1, 2, 3-5, 6-10, 11-20, 21-50, 51-100 and more requests.
    pub lengths: [u64; 8],
    /// The most requests in one chain.
    pub longest: u64,
    /// Mean context of the first request of a chain.
    pub start_mean: u64,
    /// Median of the same.
    pub start_median: u64,
    /// Mean of the largest context of a chain.
    pub peak_mean: u64,
    /// Median of the same.
    pub peak_median: u64,
    /// The largest context of any chain.
    pub peak_max: u64,
}

/// Cache misses, partial rewrites and the idle time before requests.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CacheStats {
    /// Requests that continue a chain and so can hit or miss.
    pub judged: u64,
    /// Requests whose cache read was under half the previous context of their chain.
    pub misses: u64,
    /// Misses that were warm-up requests.
    pub warm_misses: u64,
    /// Tokens the misses wrote to the cache.
    pub miss_write_tokens: u64,
    /// Recorded cost of the misses, in US dollars.
    pub miss_cost_usd: f64,
    /// Misses by idle gap before them.
    pub miss_gaps: [u64; 6],
    /// Requests that read at least half the previous context and were not misses, by idle gap
    /// before them.
    pub hit_gaps: [u64; 6],
    /// Requests that read at least half the previous context but fell short of all of it, so
    /// part was written again.
    pub partial_rewrites: u64,
    /// Partial rewrites less than a minute after the request before.
    pub partial_rewrites_no_gap: u64,
    /// Tokens written by the partial rewrites without a gap.
    pub partial_write_tokens: u64,
    /// Recorded cost of the partial rewrites without a gap, in US dollars.
    pub partial_cost_usd: f64,
}

/// A kind of reduction and what it took out.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ReductionKind {
    /// `prune`, `shake` or `compact`.
    pub kind: String,
    /// Reductions of this kind.
    pub count: u64,
    /// Sum of the sizes before them, in tokens.
    pub tokens_before: u64,
    /// Sum of the sizes after them, in tokens.
    pub tokens_after: u64,
    /// Reductions whose span carries what the gate expected of them.
    #[serde(default)]
    pub predicted: u64,
    /// Sum of the savings they were expected to make, in token-reads.
    #[serde(default)]
    pub predicted_saving: f64,
    /// Sum of the costs they were expected to have, in token-reads.
    #[serde(default)]
    pub predicted_cost: f64,
    /// Sum of the growth a reply was taken to add, in tokens, of those that say.
    #[serde(default)]
    pub growth_tokens: u64,
    /// How many of them say it.
    #[serde(default)]
    pub growth_spans: u64,
}

/// Steps that made a context smaller.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ReductionStats {
    /// Steps the trace records, by kind.
    pub recorded: Vec<ReductionKind>,
    /// Compaction spans of a trace that records no compaction as a reduction.
    pub compact_spans: u64,
    /// Falls of more than a fifth of a large context within a chain, found from the requests.
    pub inferred: u64,
    /// Sum of the contexts before the inferred falls.
    pub inferred_before: u64,
    /// Sum of the contexts after them.
    pub inferred_after: u64,
    /// Reductions the trace records, by the cause it gives.
    #[serde(default)]
    pub causes: std::collections::BTreeMap<String, u64>,
    /// Weighings the trace records as having found a reduction would not pay.
    #[serde(default)]
    pub declined: u64,
}

/// Reading the totals of reductions.
impl ReductionStats {
    /// Steps the trace records: the reductions, or the compaction spans when there are none.
    pub fn recorded_total(&self) -> u64 {
        let all: u64 = self.recorded.iter().map(|kind| kind.count).sum();
        if all == 0 { self.compact_spans } else { all }
    }

    /// The reductions to report: the recorded ones, or the inferred falls when none are recorded.
    pub fn total(&self) -> u64 {
        match self.recorded_total() {
            0 => self.inferred,
            recorded => recorded,
        }
    }
}

/// Everything counted about what the requests cost.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CostStats {
    /// Each model, dearest first.
    pub models: Vec<ModelCost>,
    /// Requests and cost of turn requests.
    pub turn: Split,
    /// Requests and cost of warm-up requests.
    pub warm: Split,
    /// Requests and cost of other requests.
    pub other: Split,
    /// Mean cost of a session, in US dollars.
    pub session_mean_usd: f64,
    /// Median cost of a session, in US dollars.
    pub session_median_usd: f64,
    /// The conversations.
    pub chains: ChainStats,
    /// Context sizes and bands.
    pub context: ContextStats,
    /// Cache misses.
    pub cache: CacheStats,
    /// Reductions.
    pub reductions: ReductionStats,
    /// The prices derived for each model from its spans, for the replay.
    #[serde(default)]
    pub prices: Vec<ModelPrice>,
    /// The replay under each ceiling asked for, lowest first; empty when none was.
    #[serde(default)]
    pub simulation: Vec<SimRow>,
}

/// A live conversation.
struct Chain {
    /// The name the trace gives it; `None` for a chain placed by the rule.
    key: Option<Box<str>>,
    /// Context of its last request.
    context: u64,
    /// When its last request ended, in nanoseconds since the epoch.
    ended: u64,
    /// Requests so far.
    length: u64,
    /// Context of its first request.
    start: u64,
    /// Its largest context.
    peak: u64,
    /// The order in which it was last used, to retire the one idle longest.
    used: u64,
    /// Its requests, kept when a replay is wanted.
    log: Vec<Rec>,
}

/// Totals of the chains that ended.
#[derive(Default)]
struct ChainTotals {
    /// Chains.
    count: u64,
    /// Chains grouped by name.
    identified: u64,
    /// Chains by length bucket.
    lengths: [u64; 8],
    /// The longest.
    longest: u64,
    /// Starting contexts.
    starts: Histogram,
    /// Peak contexts.
    peaks: Histogram,
    /// Sum of the starting contexts.
    start_sum: u64,
    /// Sum of the peak contexts.
    peak_sum: u64,
}

/// What a `reduce` span says, as the collector reads it.
pub(crate) struct Reduced<'a> {
    /// `prune`, `shake`, `compact` or another kind.
    pub kind: &'a str,
    /// Why it was made, when the span says.
    pub cause: Option<&'a str>,
    /// Tokens before.
    pub before: u64,
    /// Tokens after.
    pub after: u64,
    /// The saving the gate expected, in token-reads.
    pub saving: Option<f64>,
    /// The cost the gate expected, in token-reads.
    pub cost: Option<f64>,
    /// The growth a reply was taken to add, in tokens.
    pub growth: Option<u64>,
}

/// Collects requests one at a time and works out the [`CostStats`].
#[derive(Default)]
pub(crate) struct Tracker {
    /// Live chains of each session.
    chains: HashMap<i64, Vec<Chain>>,
    /// How many requests have been placed.
    clock: u64,
    /// Each model.
    models: HashMap<String, ModelCost>,
    /// Recorded cost of each session.
    sessions: HashMap<i64, f64>,
    /// Requests and cost by band.
    bands: [Band; 5],
    /// Context of every request.
    contexts: Histogram,
    /// Growth of the context between turn replies.
    growth: Histogram,
    /// Chains that ended.
    done: ChainTotals,
    /// Cache figures.
    cache: CacheStats,
    /// Reductions the trace records, by kind.
    recorded: HashMap<String, ReductionKind>,
    /// Compaction spans.
    compact_spans: u64,
    /// Falls found from the requests.
    inferred: (u64, u64, u64),
    /// Requests and cost by purpose: turn, warm and other.
    purposes: [Split; 3],
    /// What the spans say about prices.
    samples: PriceSamples,
    /// The replay, when one is wanted.
    sim: Option<Simulator>,
    /// The index of each model, for the replay.
    model_ids: HashMap<String, u32>,
    /// The names of the models by index.
    model_names: Vec<String>,
    /// Reductions by the cause the trace gives.
    causes: std::collections::BTreeMap<String, u64>,
    /// Weighings that declined, from the turn spans.
    declined: u64,
}

/// The index of the band holding `context`.
pub fn band_of(context: u64) -> usize {
    BAND_EDGES
        .iter()
        .position(|edge| context < *edge)
        .unwrap_or(BAND_EDGES.len())
}

/// The index of the idle-gap bucket holding `seconds`.
pub fn gap_bucket(seconds: u64) -> usize {
    GAP_EDGES
        .iter()
        .position(|edge| seconds < *edge)
        .unwrap_or(GAP_EDGES.len())
}

/// The index of the length bucket holding a chain of `length` requests.
pub fn length_bucket(length: u64) -> usize {
    LENGTH_EDGES
        .iter()
        .position(|edge| length <= *edge)
        .unwrap_or(LENGTH_EDGES.len())
}

/// Whether `read` equals `context` within the tolerance.
fn matches(read: u64, context: u64) -> bool {
    read.abs_diff(context) <= MATCH_SLACK + context / 100
}

/// Placing requests in chains and counting them.
impl Tracker {
    /// Counts one request.
    pub(crate) fn add(&mut self, request: &Request) {
        let context = request.input + request.read + request.write;
        self.add_totals(request, context);
        if request.purpose == Purpose::Other {
            return;
        }
        self.clock += 1;
        let rec = self.sim.is_some().then(|| self.rec_of(request));
        let index = self.place(request, context);
        let mut retired = None;
        let session = self.chains.entry(request.session).or_default();
        match index {
            Some(index) => {
                let chain = &mut session[index];
                let previous = chain.context;
                let gap = request.start.saturating_sub(chain.ended) / 1_000_000_000;
                chain.context = context;
                chain.ended = request.end.max(chain.ended);
                chain.length += 1;
                chain.peak = chain.peak.max(context);
                chain.used = self.clock;
                let miss = Self::judge(
                    &mut self.cache,
                    &mut self.growth,
                    &mut self.inferred,
                    request,
                    previous,
                    context,
                    gap,
                );
                if let Some(rec) = rec {
                    chain.log.push(Rec { miss, ..rec });
                }
            }
            None => {
                if session.len() >= MAX_CHAINS {
                    let oldest = session
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, chain)| chain.used)
                        .map(|(index, _)| index);
                    if let Some(oldest) = oldest {
                        retired = Some(session.swap_remove(oldest));
                    }
                }
                session.push(Chain {
                    key: Self::key_of(request).map(Box::from),
                    context,
                    ended: request.end,
                    length: 1,
                    start: context,
                    peak: context,
                    used: self.clock,
                    log: rec.into_iter().collect(),
                });
            }
        }
        if let Some(chain) = retired {
            self.retire(&chain);
        }
    }

    /// What the replay keeps of `request`.
    fn rec_of(&mut self, request: &Request) -> Rec {
        let model = match self.model_ids.get(request.model) {
            Some(id) => *id,
            None => {
                let id = self.model_names.len() as u32;
                self.model_names.push(request.model.to_string());
                self.model_ids.insert(request.model.to_string(), id);
                id
            }
        };
        Rec {
            model,
            turn: request.purpose == Purpose::Turn,
            miss: false,
            input: request.input,
            read: request.read,
            write: request.write,
            cost: request.cost,
        }
    }

    /// Counts a chain that will take no more requests, and replays it when a replay is wanted.
    fn retire(&mut self, chain: &Chain) {
        self.done.retire(chain);
        if let Some(sim) = &mut self.sim {
            sim.add_chain(&chain.log, chain.key.as_deref(), &self.model_names);
        }
    }

    /// A tracker that also replays every chain under each of `ceilings`, with the model `prices`.
    pub(crate) fn simulating(prices: &[ModelPrice], ceilings: &[u64]) -> Self {
        Self {
            sim: Some(Simulator::new(prices, ceilings)),
            ..Self::default()
        }
    }

    /// Adds `request` to the sums by model, purpose, session and band and to the context
    /// histogram.
    fn add_totals(&mut self, request: &Request, context: u64) {
        if !self.models.contains_key(request.model) {
            self.models.insert(
                request.model.to_string(),
                ModelCost {
                    model: request.model.to_string(),
                    ..ModelCost::default()
                },
            );
        }
        let slot = match request.purpose {
            Purpose::Turn => 0,
            Purpose::Warm => 1,
            Purpose::Other => 2,
        };
        if let Some(model) = self.models.get_mut(request.model) {
            model.requests += 1;
            model.input_tokens += request.input;
            model.output_tokens += request.output;
            model.cache_read_tokens += request.read;
            model.cache_write_tokens += request.write;
            model.cost_usd += request.cost;
            let split = match slot {
                0 => &mut model.turn,
                1 => &mut model.warm,
                _ => &mut model.other,
            };
            split.requests += 1;
            split.cost_usd += request.cost;
        }
        self.purposes[slot].requests += 1;
        self.purposes[slot].cost_usd += request.cost;
        *self.sessions.entry(request.session).or_insert(0.0) += request.cost;
        let band = &mut self.bands[band_of(context)];
        band.requests += 1;
        band.cost_usd += request.cost;
        self.contexts.add(context);
        self.samples.add(
            request.model,
            (request.input, request.output, request.read, request.write),
            request.cost,
            request.purpose == Purpose::Other,
        );
    }

    /// The name that places `request` in a chain without the rule, when it has one: a subagent
    /// id, or a warm-up's conversation unless that is the main one.
    fn key_of<'a>(request: &Request<'a>) -> Option<&'a str> {
        request.identity.filter(|name| *name != "main")
    }

    /// The index in its session of the chain `request` continues, when it continues one.
    fn place(&self, request: &Request, context: u64) -> Option<usize> {
        let chains = self.chains.get(&request.session)?;
        if let Some(key) = Self::key_of(request) {
            return chains.iter().position(|c| c.key.as_deref() == Some(key));
        }
        let anonymous = || chains.iter().enumerate().filter(|(_, c)| c.key.is_none());
        let exact = anonymous()
            .filter(|(_, c)| matches(request.read, c.context))
            .min_by_key(|(_, c)| request.read.abs_diff(c.context));
        if let Some((index, _)) = exact {
            return Some(index);
        }
        let carried = anonymous()
            .filter(|(_, c)| {
                request.start >= c.ended
                    && context >= c.context - c.context / 50
                    && context - c.context.min(context) <= STEP_FLOOR.max(c.context / 5)
                    && request.read <= c.context + MATCH_SLACK + c.context / 100
            })
            .min_by_key(|(_, c)| context.abs_diff(c.context));
        if let Some((index, _)) = carried {
            return Some(index);
        }
        anonymous()
            .filter(|(_, c)| {
                request.start >= c.ended
                    && c.context >= DROP_FLOOR
                    && context < c.context - c.context / 5
                    && request.read >= c.context * 3 / 10
                    && request.read <= c.context
            })
            .min_by_key(|(_, c)| request.read.abs_diff(c.context))
            .map(|(index, _)| index)
    }

    /// Classifies a request that continued a chain whose context was `previous`: a reduction, a
    /// miss, a partial rewrite or a hit, after an idle gap of `gap` seconds.
    fn judge(
        cache: &mut CacheStats,
        growth: &mut Histogram,
        inferred: &mut (u64, u64, u64),
        request: &Request,
        previous: u64,
        context: u64,
        gap: u64,
    ) -> bool {
        if context < previous - previous / 5 && previous >= DROP_FLOOR {
            inferred.0 += 1;
            inferred.1 += previous;
            inferred.2 += context;
            return false;
        }
        cache.judged += 1;
        let bucket = gap_bucket(gap);
        if request.read * 2 < previous {
            cache.misses += 1;
            cache.miss_write_tokens += request.write;
            cache.miss_cost_usd += request.cost;
            cache.miss_gaps[bucket] += 1;
            if request.purpose == Purpose::Warm {
                cache.warm_misses += 1;
            }
            return true;
        }
        cache.hit_gaps[bucket] += 1;
        if request.read + MATCH_SLACK + previous / 100 < previous {
            cache.partial_rewrites += 1;
            if bucket == 0 {
                cache.partial_rewrites_no_gap += 1;
                cache.partial_write_tokens += request.write;
                cache.partial_cost_usd += request.cost;
            }
        } else if request.purpose == Purpose::Turn {
            growth.add(context.saturating_sub(previous));
        }
        false
    }

    /// Counts a `reduce` span, with the gate's figures when it carries them.
    pub(crate) fn add_reduction(&mut self, reduced: &Reduced) {
        let kind = reduced.kind;
        if !self.recorded.contains_key(kind) {
            self.recorded.insert(
                kind.to_string(),
                ReductionKind {
                    kind: kind.to_string(),
                    ..ReductionKind::default()
                },
            );
        }
        if let Some(entry) = self.recorded.get_mut(kind) {
            entry.count += 1;
            entry.tokens_before += reduced.before;
            entry.tokens_after += reduced.after;
            if let (Some(saving), Some(cost)) = (reduced.saving, reduced.cost) {
                entry.predicted += 1;
                entry.predicted_saving += saving;
                entry.predicted_cost += cost;
            }
            if let Some(growth) = reduced.growth {
                entry.growth_tokens += growth;
                entry.growth_spans += 1;
            }
        }
        if let Some(cause) = reduced.cause {
            *self.causes.entry(cause.to_string()).or_insert(0) += 1;
        }
    }

    /// Counts weighings a turn's span says found a reduction would not pay.
    pub(crate) fn add_declined(&mut self, declined: u64) {
        self.declined += declined;
    }

    /// Counts a `compact` span.
    pub(crate) fn add_compact_span(&mut self) {
        self.compact_spans += 1;
    }

    /// The figures over every request added.
    pub(crate) fn finish(mut self) -> CostStats {
        for chains in std::mem::take(&mut self.chains).into_values() {
            for chain in &chains {
                self.retire(chain);
            }
        }
        let mut models: Vec<ModelCost> = std::mem::take(&mut self.models).into_values().collect();
        models.sort_by(|a, b| {
            b.cost_usd
                .total_cmp(&a.cost_usd)
                .then_with(|| a.model.cmp(&b.model))
        });
        let by_model: Vec<(String, f64)> = models
            .iter()
            .map(|model| (model.model.clone(), model.cost_usd))
            .collect();
        let total: f64 = self.purposes.iter().map(|split| split.cost_usd).sum();
        let simulation = match self.sim.take() {
            Some(sim) => sim.finish(total, &by_model),
            None => Vec::new(),
        };
        let prices = self.samples.finish();
        let mut costs: Vec<f64> = self.sessions.values().copied().collect();
        costs.sort_by(f64::total_cmp);
        let session_mean_usd = match costs.len() {
            0 => 0.0,
            n => costs.iter().sum::<f64>() / n as f64,
        };
        let session_median_usd = match costs.len() {
            0 => 0.0,
            n if n % 2 == 1 => costs[n / 2],
            n => (costs[n / 2 - 1] + costs[n / 2]) / 2.0,
        };
        let mut bands = self.bands.to_vec();
        for (band, label) in bands.iter_mut().zip(BAND_LABELS) {
            band.label = label.to_string();
        }
        let mut recorded: Vec<ReductionKind> = self.recorded.into_values().collect();
        recorded.sort_by(|a, b| a.kind.cmp(&b.kind));
        let [turn, warm, other] = self.purposes;
        let done = &self.done;
        let mean = |sum: u64| sum.checked_div(done.count).unwrap_or(0);
        CostStats {
            models,
            turn,
            warm,
            other,
            session_mean_usd,
            session_median_usd,
            chains: ChainStats {
                count: done.count,
                identified: done.identified,
                lengths: done.lengths,
                longest: done.longest,
                start_mean: mean(done.start_sum),
                start_median: done.starts.percentile(0.5),
                peak_mean: mean(done.peak_sum),
                peak_median: done.peaks.percentile(0.5),
                peak_max: done.peaks.max,
            },
            context: ContextStats {
                median: self.contexts.percentile(0.5),
                p90: self.contexts.percentile(0.9),
                max: self.contexts.max,
                median_growth: self.growth.percentile(0.5),
                bands,
            },
            cache: self.cache,
            reductions: ReductionStats {
                recorded,
                compact_spans: self.compact_spans,
                inferred: self.inferred.0,
                inferred_before: self.inferred.1,
                inferred_after: self.inferred.2,
                causes: self.causes,
                declined: self.declined,
            },
            prices,
            simulation,
        }
    }
}

/// Counting the chains that ended.
impl ChainTotals {
    /// Adds a chain that will take no more requests.
    fn retire(&mut self, chain: &Chain) {
        self.count += 1;
        if chain.key.is_some() {
            self.identified += 1;
        }
        self.lengths[length_bucket(chain.length)] += 1;
        self.longest = self.longest.max(chain.length);
        self.starts.add(chain.start);
        self.peaks.add(chain.peak);
        self.start_sum += chain.start;
        self.peak_sum += chain.peak;
    }
}

#[cfg(test)]
/// Tests of the grouping of requests into chains and of the figures drawn from them.
mod tests {
    use super::*;

    /// A turn request of session 1 with the given tokens, start and end in seconds.
    fn request(read: u64, write: u64, start: u64, end: u64) -> Request<'static> {
        Request {
            session: 1,
            model: "m",
            purpose: Purpose::Turn,
            identity: None,
            start: start * 1_000_000_000,
            end: end * 1_000_000_000,
            input: 4,
            output: 10,
            read,
            write,
            cost: 1.0,
        }
    }

    /// Two chains that take turns are told apart by their cache reads.
    #[test]
    fn interleaved_chains_are_rebuilt() {
        let mut tracker = Tracker::default();
        tracker.add(&request(0, 50_000, 0, 1));
        tracker.add(&request(0, 20_000, 2, 3));
        tracker.add(&request(50_004, 1_000, 4, 5));
        tracker.add(&request(20_004, 500, 6, 7));
        tracker.add(&request(51_004, 1_000, 8, 9));
        let stats = tracker.finish();
        assert_eq!(stats.chains.count, 2);
        assert_eq!(stats.chains.lengths[0], 0);
        assert_eq!(stats.chains.lengths[1], 1);
        assert_eq!(stats.chains.lengths[2], 1);
        assert_eq!(stats.chains.longest, 3);
        assert_eq!(stats.cache.misses, 0);
        assert_eq!(stats.cache.judged, 3);
        assert_eq!(stats.chains.peak_max, 52_000 + 8);
    }

    /// A request that read under half the previous context is a miss with its write counted.
    #[test]
    fn a_miss_is_counted_with_its_gap_and_cost() {
        let mut tracker = Tracker::default();
        tracker.add(&request(0, 100_000, 0, 10));
        tracker.add(&request(100_004, 500, 20, 30));
        tracker.add(&request(0, 101_000, 2_000, 2_010));
        let stats = tracker.finish();
        let cache = &stats.cache;
        assert_eq!(cache.misses, 1);
        assert_eq!(cache.miss_write_tokens, 101_000);
        assert_eq!(cache.miss_cost_usd, 1.0);
        assert_eq!(cache.miss_gaps, [0, 0, 0, 0, 1, 0]);
        assert_eq!(cache.hit_gaps, [1, 0, 0, 0, 0, 0]);
        assert_eq!(stats.chains.count, 1);
    }

    /// A fall of more than a fifth of a large context is a reduction, not a miss.
    #[test]
    fn a_fall_in_context_is_a_reduction() {
        let mut tracker = Tracker::default();
        tracker.add(&request(0, 200_000, 0, 1));
        tracker.add(&request(200_004, 1_000, 2, 3));
        tracker.add(&request(80_000, 20_000, 4, 5));
        let stats = tracker.finish();
        assert_eq!(stats.reductions.inferred, 1);
        assert_eq!(stats.reductions.inferred_before, 201_008);
        assert_eq!(stats.reductions.inferred_after, 100_004);
        assert_eq!(stats.cache.misses, 0);
        assert_eq!(stats.chains.count, 1);
        assert_eq!(stats.reductions.total(), 1);
    }

    /// A miss that wrote the context again carries on the chain it came from.
    #[test]
    fn a_rewrite_stays_in_its_chain() {
        let mut tracker = Tracker::default();
        tracker.add(&request(0, 60_000, 0, 1));
        tracker.add(&request(60_004, 1_000, 2, 3));
        tracker.add(&request(0, 61_800, 4_000, 4_001));
        let stats = tracker.finish();
        assert_eq!(stats.chains.count, 1);
        assert_eq!(stats.cache.misses, 1);
        assert_eq!(stats.cache.miss_gaps[5], 1);
    }

    /// A read that fell short of the previous context is a partial rewrite; one right after
    /// the request before has no gap.
    #[test]
    fn partial_rewrites_are_counted_apart() {
        let mut tracker = Tracker::default();
        tracker.add(&request(0, 100_000, 0, 1));
        tracker.add(&request(90_000, 11_000, 2, 3));
        let stats = tracker.finish();
        assert_eq!(stats.cache.partial_rewrites, 1);
        assert_eq!(stats.cache.partial_rewrites_no_gap, 1);
        assert_eq!(stats.cache.partial_write_tokens, 11_000);
        assert_eq!(stats.cache.misses, 0);
    }

    /// Requests with a subagent id go to the chain of that name, whatever they read.
    #[test]
    fn named_requests_keep_their_chain() {
        let mut tracker = Tracker::default();
        let mut sub = request(0, 30_000, 0, 1);
        sub.identity = Some("3.1");
        tracker.add(&sub);
        tracker.add(&request(0, 30_000, 2, 3));
        let mut again = request(0, 31_000, 100, 101);
        again.identity = Some("3.1");
        tracker.add(&again);
        let stats = tracker.finish();
        assert_eq!(stats.chains.count, 2);
        assert_eq!(stats.chains.identified, 1);
        assert_eq!(stats.cache.misses, 1);
    }

    /// Contexts fall in the band whose edges they sit between, the edge going up.
    #[test]
    fn bands_split_at_their_edges() {
        assert_eq!(band_of(0), 0);
        assert_eq!(band_of(99_999), 0);
        assert_eq!(band_of(100_000), 1);
        assert_eq!(band_of(299_999), 2);
        assert_eq!(band_of(300_000), 3);
        assert_eq!(band_of(499_999), 3);
        assert_eq!(band_of(500_000), 4);
        let mut tracker = Tracker::default();
        tracker.add(&request(0, 50_000, 0, 1));
        tracker.add(&request(0, 600_000, 0, 1));
        let stats = tracker.finish();
        assert_eq!(stats.context.bands[0].requests, 1);
        assert_eq!(stats.context.bands[4].requests, 1);
        assert_eq!(stats.context.bands[4].cost_usd, 1.0);
        assert_eq!(stats.context.max, 600_004);
    }

    /// Idle gaps fall in their buckets, the edge going up.
    #[test]
    fn gaps_fall_in_buckets() {
        let seconds = [
            0, 59, 60, 299, 300, 599, 600, 1799, 1800, 3599, 3600, 90_000,
        ];
        let buckets: Vec<usize> = seconds.iter().map(|s| gap_bucket(*s)).collect();
        assert_eq!(buckets, [0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5]);
    }

    /// Chain lengths fall in their buckets.
    #[test]
    fn lengths_fall_in_buckets() {
        let lengths = [1, 2, 3, 5, 6, 10, 11, 20, 21, 50, 51, 100, 101];
        let buckets: Vec<usize> = lengths.iter().map(|n| length_bucket(*n)).collect();
        assert_eq!(buckets, [0, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7]);
    }

    /// Cost is split by model and purpose, and sessions are averaged.
    #[test]
    fn cost_splits_by_model_and_purpose() {
        let mut tracker = Tracker::default();
        tracker.add(&request(0, 1_000, 0, 1));
        let mut warm = request(1_004, 0, 2, 3);
        warm.purpose = Purpose::Warm;
        warm.model = "n";
        warm.cost = 0.25;
        tracker.add(&warm);
        let mut other = request(0, 1_000, 0, 1);
        other.session = 2;
        other.cost = 3.0;
        tracker.add(&other);
        let stats = tracker.finish();
        assert_eq!(stats.models[0].model, "m");
        assert_eq!(stats.models[1].warm.requests, 1);
        assert_eq!(stats.turn.requests, 2);
        assert_eq!(stats.warm.cost_usd, 0.25);
        assert_eq!(stats.session_mean_usd, 2.125);
        assert_eq!(stats.session_median_usd, 2.125);
    }

    /// Recorded reductions are counted by kind with their sizes.
    #[test]
    fn recorded_reductions_are_counted() {
        let mut tracker = Tracker::default();
        let reduced = |kind, before, after| Reduced {
            kind,
            cause: Some("grew"),
            before,
            after,
            saving: (kind == "compact").then_some(1_000.0),
            cost: (kind == "compact").then_some(100.0),
            growth: Some(1_200),
        };
        tracker.add_reduction(&reduced("prune", 300_000, 250_000));
        tracker.add_reduction(&reduced("compact", 400_000, 20_000));
        tracker.add_reduction(&reduced("prune", 100, 50));
        tracker.add_declined(4);
        tracker.add_compact_span();
        let stats = tracker.finish();
        let reductions = &stats.reductions;
        assert_eq!(reductions.recorded_total(), 3);
        assert_eq!(reductions.recorded[0].kind, "compact");
        assert_eq!(reductions.recorded[1].count, 2);
        assert_eq!(reductions.recorded[1].tokens_before, 300_100);
    }
}
