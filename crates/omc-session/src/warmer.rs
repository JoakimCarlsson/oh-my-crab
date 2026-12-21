//! Keeping the provider's prompt cache warm while the agent waits on a long tool, on subagents or on the reader.
//!
//! A cache entry lives a few minutes from the start of the last request that read or wrote it. When nothing is sent for longer, the next request writes the whole conversation again at the full write price. Shortly before the entry would expire, the warmer sends the last request again asking for no output, which reads the entry and so keeps it alive for another lifetime, as long as that is expected to cost less than the miss it prevents.
//!
//! Every conversation that holds a cache entry is warmed on its own: the main agent's, the plan model's and each subagent's. A subagent is warmed for as long as its turn runs, whichever tool it waits on; the main agent's conversation is warmed while its turn waits on subagents as on any other call, and, once the turn ended, while the reader may come back.

use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use omc_agent::Subagent;
use omc_providers::{
    ChatModel, Effort, Message, Pricing, Provider, ProviderError, Reply, Request, Retention, Sink,
    Tokens, ToolSpec,
};
use tokio::task::AbortHandle;
use tokio::time::Instant;

use crate::shared::Shared;

/// The share of the cache lifetime after which the entry is warmed.
const WARM_AT: f64 = 0.9;

/// The least time left before the entry expires when it is warmed.
const MARGIN: Duration = Duration::from_secs(10);

/// The least time that must be left of an entry's life for a warm request to start: a request that starts later may find the entry gone and would write it again, which the next real request would have done anyway.
const EXPIRY_MARGIN: Duration = Duration::from_secs(2);

/// How long after a warm request that failed the next try is made.
const RETRY_AFTER: Duration = Duration::from_secs(10);

/// How many times a warm request that failed is tried again before warming ends.
const RETRIES: u32 = 2;

/// How long after the last real request of a conversation warming goes on while a turn runs, at most; the number of requests is bounded by what they cost, as [`pings_worth`] tells.
const RUNNING_HORIZON: Duration = Duration::from_secs(60 * 60);

/// How long after the last real request warming goes on while the conversation waits for the reader.
const IDLE_HORIZON: Duration = Duration::from_secs(30 * 60);

/// The chance that the reader sends something before the entry expires while the conversation waits on them, until there is evidence from the conversation itself.
const IDLE_CONTINUATION: f64 = 0.15;

/// How many idle periods of the conversation must have ended before the chance is taken from them rather than from [`IDLE_CONTINUATION`].
const MIN_OBSERVATIONS: usize = 3;

/// How many observations [`IDLE_CONTINUATION`] counts for when the evidence is blended with it.
const PRIOR_WEIGHT: f64 = 3.0;

/// How many idle periods are remembered.
const MAX_GAPS: usize = 32;

/// The most warm requests sent in one idle period: one for each lifetime of [`IDLE_HORIZON`].
const MAX_IDLE_PINGS: u32 = 6;

/// The least saving, in US dollars, that a warm request has to be expected to bring.
const MINIMUM_SAVING: f64 = 0.02;

/// The most the warm requests of the whole process may cost in an hour, in US dollars: a conversation of 150,000 tokens costs about $0.03 to warm once at a read price of $0.20 a million and $0.045 at $0.30; twelve warm requests an hour for each of ten such conversations at the dearer price is $5.40, so five dollars lets nine or ten large conversations be warmed for a full hour and stops a runaway, as many subagents all warming for an hour, long before it costs what the misses it prevents would.
const HOURLY_CAP: f64 = 5.0;

/// The reason a warm request is sent while a turn runs: the next request is expected.
pub(crate) const REASON_TURN: &str = "turn";

/// The reason a warm request is sent while the conversation waits for the reader: the reader may come back.
pub(crate) const REASON_IDLE: &str = "idle";

/// The key the cost of warming is saved under with the conversation.
pub(crate) const SPENT_FACT: &str = "cache_warming";

/// Whose conversation a request belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Whose {
    /// The main agent's, whose model, effort and tools are the conversation's own.
    Main,
    /// The plan model's, which the main agent's turn asks while plan mode is on.
    Plan,
    /// A subagent's, which asks the model it was given for as long as its turn runs.
    Subagent(Subagent),
}

impl Whose {
    /// Whether the conversation asks a model fixed for it, whatever the conversation's own model, effort and tools are now.
    fn pinned(&self) -> bool {
        !matches!(self, Self::Main)
    }

    /// Whether it is a subagent's, whose conversation is inside a running turn for as long as it is kept.
    fn is_subagent(&self) -> bool {
        matches!(self, Self::Subagent(_))
    }

    /// How the trace names the conversation: `main`, `plan`, or the subagent's id.
    pub(crate) fn label(&self) -> &str {
        match self {
            Self::Main => "main",
            Self::Plan => "plan",
            Self::Subagent(who) => &who.id,
        }
    }

    /// The subagent, when it is one's conversation.
    pub(crate) fn subagent(&self) -> Option<&Subagent> {
        match self {
            Self::Subagent(who) => Some(who),
            _ => None,
        }
    }
}

/// What a warm request on its way is for, which the trace writes with its span.
#[derive(Clone, Debug)]
pub(crate) struct Pinging {
    /// The conversation it keeps warm.
    pub(crate) whose: Whose,
    /// Why it is sent: [`REASON_TURN`] or [`REASON_IDLE`].
    pub(crate) reason: &'static str,
    /// Which of the warm requests since the conversation's last real request it is, counting from 1.
    pub(crate) ping: u32,
}

tokio::task_local! {
    /// The warm request the current task is sending.
    pub(crate) static PINGING: Pinging;
}

/// What the warm request the current task is sending is for; nothing when it is sending none.
pub(crate) fn pinging() -> Option<Pinging> {
    PINGING.try_with(Clone::clone).ok()
}

/// Which model and cache a request was sent to.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Target {
    /// The provider.
    pub(crate) provider: Provider,
    /// The model.
    pub(crate) model: String,
    /// How long the cache entries the request wrote live.
    pub(crate) retention: Retention,
    /// How hard the model was asked to think.
    pub(crate) effort: Option<Effort>,
    /// Whether the agent had the checkpoint and rewind tools, which changes the tool list.
    pub(crate) checkpoints: bool,
}

/// A request as it was sent, kept to be sent again.
struct Snapshot {
    /// The model it went to.
    model: Arc<dyn ChatModel>,
    /// Where it went.
    target: Target,
    /// Whose conversation it belongs to.
    whose: Whose,
    /// The system prompt.
    system: String,
    /// The conversation.
    messages: Vec<Message>,
    /// The tools.
    tools: Vec<ToolSpec>,
    /// How many tokens the prompt held, as the provider counted them.
    prompt_tokens: u64,
    /// When it was sent, which is when the lifetime of the entries it read or wrote began.
    started: Instant,
    /// The meter of the subagent run the request was made for, which its warm requests are charged to; nothing for the main agent's.
    billing: Option<omc_agent::Billing>,
}

impl Snapshot {
    /// The request again.
    fn request(&self) -> Request<'_> {
        Request {
            system: &self.system,
            messages: &self.messages,
            tools: &self.tools,
            effort: self.target.effort,
        }
    }
}

/// What warming has cost the conversation.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Spent {
    /// How many warm requests were answered.
    warms: u64,
    /// The tokens they were billed for.
    tokens: Tokens,
    /// What they cost, in US dollars.
    dollars: f64,
}

/// A task that keeps a request warm, and what tells it it was stopped.
struct Task {
    /// Ends the task where it waits.
    abort: AbortHandle,
    /// What the task is told by and tells.
    flags: Arc<Flags>,
}

impl Task {
    /// Stops the task: at once when it waits for its next warm request, and after the request it has on its way, which it is left to end so that what it cost is counted, otherwise.
    fn cancel(&self) {
        self.flags.cancelled.store(true, Ordering::SeqCst);
        if !self.flags.inflight.load(Ordering::SeqCst) {
            self.abort.abort();
        }
    }
}

/// What a warming task and the warmer tell each other.
#[derive(Default)]
struct Flags {
    /// Whether the warmer stopped the task.
    cancelled: AtomicBool,
    /// Whether a warm request is on its way.
    inflight: AtomicBool,
}

impl Flags {
    /// Whether the warmer stopped the task.
    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// What the warmer is doing.
#[derive(Default)]
struct State {
    /// The task that warms the entries of the last request, when there is one.
    task: Option<Task>,
    /// How many turns are running.
    turns: usize,
    /// What warming has cost so far.
    spent: Spent,
    /// When the last turn ended, while no turn has started since.
    idle_since: Option<Instant>,
    /// How long each earlier idle period lasted before the reader came back, the latest last.
    gaps: Vec<Duration>,
    /// How many warm requests were sent in the idle period under way.
    idle_pings: u32,
    /// Whether the reader sent a prompt that has not started a turn yet.
    reader: bool,
}

/// Keeps the cache entries of a conversation's last request warm.
#[derive(Default)]
pub(crate) struct Warmer {
    /// What it is doing.
    state: Mutex<State>,
    /// The latest request answered for each model of the conversation, shared with the task that warms it so that its warm requests count too.
    served: Arc<Mutex<Vec<Served>>>,
}

/// The latest request answered for a model of a conversation, which wrote or read the cache entries its next request would read.
#[derive(Clone, Debug)]
pub(crate) struct Served {
    /// When the request was sent, which is when the provider counts the life of the entries from.
    pub(crate) at: Instant,
    /// How long the entries live.
    pub(crate) ttl: Duration,
    /// The provider that answered.
    pub(crate) provider: Provider,
    /// The model that answered.
    pub(crate) model: String,
}

impl Served {
    /// Notes in `cell` that the entries of the latest request to `model` of `provider` were kept alive by a warm request sent at `at`, when there is one.
    fn refresh(cell: &Mutex<Vec<Served>>, provider: Provider, model: &str, at: Instant) {
        if let Some(served) = cell
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .iter_mut()
            .find(|served| served.provider == provider && served.model == model)
        {
            served.at = at;
        }
    }
}

/// A turn that is running, for as long as this is kept; dropping it, as a cancelled turn does, ends it.
pub(crate) struct Running(Arc<Warmer>);

impl Drop for Running {
    /// Counts the turn as over, and the conversation as waiting for the reader when no other turn runs and it was not waiting already: a turn crab started itself leaves the reader's absence as it was.
    fn drop(&mut self) {
        self.0.with(|state| {
            state.turns = state.turns.saturating_sub(1);
            if state.turns == 0 && state.idle_since.is_none() {
                state.idle_since = Some(Instant::now());
            }
        });
    }
}

impl Warmer {
    /// Runs `with` on the state.
    fn with<T>(&self, with: impl FnOnce(&mut State) -> T) -> T {
        let mut state = self.state.lock().unwrap_or_else(|held| held.into_inner());
        with(&mut state)
    }

    /// Notes that the reader sent a prompt, which the next turn to start answers; only a turn it starts ends an idle period as evidence of when the reader comes back.
    pub(crate) fn reader_spoke(&self) {
        self.with(|state| state.reader = true);
    }

    /// Counts a turn as running until what is returned is dropped; while one runs, the next request is all but sure to come. A turn the reader started after an idle period ends it, and how long it lasted is remembered as evidence of when the reader comes back; one crab started itself, for finished background runs, a goal or a queued prompt, leaves the period going.
    pub(crate) fn running(self: &Arc<Self>) -> Running {
        self.with(|state| {
            if state.turns == 0 && std::mem::take(&mut state.reader) {
                if let Some(since) = state.idle_since.take() {
                    state.gaps.push(since.elapsed());
                    if state.gaps.len() > MAX_GAPS {
                        state.gaps.remove(0);
                    }
                }
                state.idle_pings = 0;
            }
            state.turns += 1;
        });
        Running(self.clone())
    }

    /// Forgets everything about the conversation before, for one that is opened in its place: warming stops, and what it cost, how long its idle periods lasted and the warm requests of the idle period under way are counted from nothing.
    pub(crate) fn reset(&self) {
        self.stop();
        self.with(|state| {
            state.spent = Spent::default();
            state.idle_since = None;
            state.gaps.clear();
            state.idle_pings = 0;
            state.reader = false;
        });
        self.served
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .clear();
    }

    /// Takes what warming cost the conversation from `saved`, the value saved under [`SPENT_FACT`], as the conversation opened again had it; from nothing when there is none or it cannot be read.
    pub(crate) fn restore(&self, saved: Option<serde_json::Value>) {
        let spent = saved
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default();
        self.with(|state| state.spent = spent);
    }

    /// Whether a turn is running.
    fn turn_running(&self) -> bool {
        self.with(|state| state.turns > 0)
    }

    /// The chance that a turn starts within `interval` after `at`, in the idle period under way, which began when the last turn ended, or at `fallback` when none did.
    fn idle_chance(&self, at: Instant, interval: Duration, fallback: Instant) -> f64 {
        self.with(|state| {
            let since = state.idle_since.unwrap_or(fallback);
            idle_chance(&state.gaps, at.saturating_duration_since(since), interval)
        })
    }

    /// How many warm requests were sent in the idle period under way.
    fn idle_pings(&self) -> u32 {
        self.with(|state| state.idle_pings)
    }

    /// Counts a warm request sent in the idle period under way.
    fn count_idle_ping(&self) {
        self.with(|state| state.idle_pings += 1);
    }

    /// Whether a request is being kept warm.
    #[cfg(test)]
    pub(crate) fn armed(&self) -> bool {
        self.with(|state| state.task.is_some())
    }

    /// Pretends to keep a request warm, with a task that never ends.
    #[cfg(test)]
    pub(crate) fn arm(&self) {
        let task = Task {
            abort: tokio::spawn(std::future::pending::<()>()).abort_handle(),
            flags: Arc::default(),
        };
        self.with(|state| state.task.replace(task));
    }

    /// Stops warming until the next request. A warm request that is on its way is left to end, so that what it cost is counted, and sends nothing after it.
    pub(crate) fn stop(&self) {
        if let Some(task) = self.with(|state| state.task.take()) {
            task.cancel();
        }
    }

    /// Notes `served` as the latest request answered for its model in this conversation, in place of that model's earlier one, and forgets the entries of other models that have expired.
    fn served(&self, served: Served) {
        let mut held = self.served.lock().unwrap_or_else(|held| held.into_inner());
        let now = Instant::now();
        held.retain(|each| {
            (each.provider, &each.model) != (served.provider, &served.model)
                && alive(now, each.at, each.ttl)
        });
        held.push(served);
    }

    /// Whether a request to `model` of `provider` sent at `now` would find none of this conversation's cache entries: the model's own latest request answered, real or warm, is older than its entries live (with [`EXPIRY_MARGIN`] to spare, as the warmer keeps), or the model has not been asked in this conversation while another has, so it was changed. Each model of a conversation, as the plan model and the conversation's own, is judged by its own latest request. A conversation that has had no request answered is not cold, since nothing says its entries are gone.
    pub(crate) fn cold(&self, now: Instant, provider: Provider, model: &str) -> bool {
        let held = self.served.lock().unwrap_or_else(|held| held.into_inner());
        match held
            .iter()
            .find(|served| served.provider == provider && served.model == model)
        {
            Some(served) => !alive(now, served.at, served.ttl),
            None => !held.is_empty(),
        }
    }

    /// Keeps the entries `snapshot` read or wrote warm, for the conversation `shared`, in place of any earlier request's; they live `ttl` and cost what `pricing` says.
    fn start(&self, shared: Weak<Shared>, snapshot: Snapshot, ttl: Duration, pricing: Pricing) {
        let flags = Arc::new(Flags::default());
        let served = self.served.clone();
        let abort = tokio::spawn(keep_warm(
            shared,
            snapshot,
            ttl,
            pricing,
            flags.clone(),
            served,
        ))
        .abort_handle();
        if let Some(earlier) = self.with(|state| state.task.replace(Task { abort, flags })) {
            earlier.cancel();
        }
    }

    /// Adds a warm request that was billed `tokens` costing `dollars` to what warming cost, and returns the new total.
    fn spend(&self, tokens: Tokens, dollars: f64) -> Spent {
        self.with(|state| {
            let spent = &mut state.spent;
            spent.warms += 1;
            spent.tokens.input += tokens.input;
            spent.tokens.output += tokens.output;
            spent.tokens.cache_read += tokens.cache_read;
            spent.tokens.cache_write += tokens.cache_write;
            spent.dollars += dollars;
            *spent
        })
    }
}

impl Drop for Warmer {
    /// Stops warming with the conversation.
    fn drop(&mut self) {
        self.stop();
    }
}

/// What the warm requests of every conversation of the process may cost in a window of time. A conversation whose next warm request would pass the cap is not warmed any more until its next real request, which starts warming again once the window has moved on.
pub(crate) struct Budget {
    /// The most that may be spent in the window, in US dollars.
    cap: f64,
    /// How long a charge counts.
    window: Duration,
    /// The charges inside the window, oldest first, with when each was made.
    charges: Mutex<VecDeque<(Instant, f64)>>,
}

impl Budget {
    /// A budget of `cap` dollars in any `window`.
    pub(crate) fn new(cap: f64, window: Duration) -> Self {
        Self {
            cap,
            window,
            charges: Mutex::new(VecDeque::new()),
        }
    }

    /// Whether `dollars` more at `now` stay within the cap; when they do they are counted.
    fn admit(&self, now: Instant, dollars: f64) -> bool {
        let mut charges = self.charges.lock().unwrap_or_else(|held| held.into_inner());
        while charges
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= self.window)
        {
            charges.pop_front();
        }
        let total: f64 = charges.iter().map(|(_, dollars)| dollars).sum();
        if total + dollars > self.cap {
            return false;
        }
        charges.push_back((now, dollars));
        true
    }

    /// Counts `dollars` more at `now`, as when a warm request cost more than was counted for it.
    fn add(&self, now: Instant, dollars: f64) {
        let mut charges = self.charges.lock().unwrap_or_else(|held| held.into_inner());
        charges.push_back((now, dollars));
    }
}

/// The budget the process's warm requests share: [`HOURLY_CAP`] dollars in an hour.
pub(crate) fn process_budget() -> Arc<Budget> {
    static BUDGET: std::sync::OnceLock<Arc<Budget>> = std::sync::OnceLock::new();
    BUDGET
        .get_or_init(|| Arc::new(Budget::new(HOURLY_CAP, Duration::from_secs(60 * 60))))
        .clone()
}

/// When to warm an entry that lives `ttl`: at nine tenths of its life, and at least [`MARGIN`] before it ends; nothing when it lives too short for that.
fn warm_delay(ttl: Duration) -> Option<Duration> {
    let delay = ttl.mul_f64(WARM_AT).min(ttl.checked_sub(MARGIN)?);
    (!delay.is_zero()).then_some(delay)
}

/// Whether an entry written or read at `last` that lives `ttl` can still be read at `now`, with [`EXPIRY_MARGIN`] to spare for the request to arrive. A timer that fires late, because something held up the thread it runs on, is no reason to give up while this holds.
fn alive(now: Instant, last: Instant, ttl: Duration) -> bool {
    now + EXPIRY_MARGIN <= last + ttl
}

/// What warming the entries of a prompt of `tokens` tokens is expected to save, in US dollars, at `pricing` for entries that live as `retention` says, when the next request comes before they expire with the chance `continuation`.
///
/// A warm request reads the whole prompt from the cache and writes no output; without it the next request writes the whole prompt again instead of reading it.
fn expected_saving(pricing: &Pricing, retention: Retention, tokens: u64, continuation: f64) -> f64 {
    let dollars = |price: f64| price * tokens as f64 / 1_000_000.0;
    let hit = dollars(pricing.cache_read);
    let miss = (dollars(pricing.cache_write_for(retention)) - hit).max(0.0);
    continuation * miss - hit
}

/// How many warm requests in a row cost no more than the miss they can prevent, at `pricing` for entries that live as `retention` says: a miss costs the prompt at the write price less the read price, and a warm request costs it at the read price, whatever the prompt's size. At a read price a tenth of the input price and a write price a quarter more, that is eleven requests, about fifty minutes at one every four and a half; where reads cost a twentieth, twenty-four.
fn pings_worth(pricing: &Pricing, retention: Retention) -> u32 {
    if pricing.cache_read <= 0.0 {
        return u32::MAX;
    }
    let worth = (pricing.cache_write_for(retention) - pricing.cache_read) / pricing.cache_read;
    (worth + 1e-9).max(0.0).floor().min(f64::from(u32::MAX)) as u32
}

/// The chance that the reader sends something within `interval` after `elapsed` of an idle period, from `gaps`, how long the conversation's earlier idle periods lasted.
///
/// Until [`MIN_OBSERVATIONS`] periods have ended it is [`IDLE_CONTINUATION`]. After that it is the share of the earlier periods still going at `elapsed` that ended within the interval, blended with [`IDLE_CONTINUATION`] as if that had been seen [`PRIOR_WEIGHT`] times, so that a few periods do not decide it.
fn idle_chance(gaps: &[Duration], elapsed: Duration, interval: Duration) -> f64 {
    if gaps.len() < MIN_OBSERVATIONS {
        return IDLE_CONTINUATION;
    }
    let waiting = gaps.iter().filter(|gap| **gap > elapsed).count() as f64;
    let returned = gaps
        .iter()
        .filter(|gap| **gap > elapsed && **gap <= elapsed + interval)
        .count() as f64;
    (returned + IDLE_CONTINUATION * PRIOR_WEIGHT) / (waiting + PRIOR_WEIGHT)
}

/// Whether the conversation `held` still wants the request of `snapshot` kept warm: warming is on, the conversation is open and, for the main agent's, the model, cache lifetime, effort and checkpoint setting are those the request was sent with. A subagent's or the plan model's conversation asks a model of its own, so the conversation's settings do not apply to it.
fn wanted(held: &Shared, snapshot: &Snapshot) -> bool {
    let target = &snapshot.target;
    held.warming()
        && !held.closed()
        && (snapshot.whose.pinned()
            || (held.retention() == target.retention
                && held.model() == Some((target.provider, target.model.clone()))
                && held.effort_now() == target.effort
                && held.checkpoints() == target.checkpoints))
}

/// What a warm request's timing is spread by, per conversation, so that conversations started together do not send theirs in the same instant: a conversation is warmed up to this much before its lifetime's nine tenths, never after.
const JITTER_SPAN: Duration = Duration::from_secs(10);

/// What a retry's wait is spread by, per conversation.
const RETRY_JITTER: Duration = Duration::from_secs(5);

/// A fixed share of `span`, from none to nearly all of it, that depends only on whose conversation it is and the model it asks, so that it is the same each time for one conversation and differs between conversations.
fn jitter(whose: &Whose, model: &str, span: Duration) -> Duration {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    whose.label().hash(&mut hasher);
    model.hash(&mut hasher);
    span.mul_f64((hasher.finish() % 1000) as f64 / 1000.0)
}

/// Warms the entries of `snapshot` for the conversation `shared`, which live `ttl` and cost what `pricing` says, until warming no longer pays or is no longer wanted; `flags` tell it when it was stopped, and `served` is where each warm request that is answered is noted as the latest to have kept the entries alive.
///
/// Before each warm request it checks that the conversation is still there, open and with warming on, and, for the main agent's, with the same model, cache lifetime, effort and checkpoint setting; that the last real request of this conversation is no older than the horizon (an hour while a turn runs, half an hour while the conversation waits for the reader); that the entry can still be read, as [`alive`] says; that the expected saving is at least [`MINIMUM_SAVING`]; and that the process's warm requests have not cost the [`Budget`] of the hour already.
///
/// A subagent's conversation is inside a running turn for as long as it is kept, so it is warmed as a running one. A conversation inside a running turn is warmed at most [`pings_worth`] times in a row, since more cost more than the miss they prevent; one that waits for the reader is warmed with the chance [`idle_chance`] gives, and at most [`MAX_IDLE_PINGS`] times in one idle period.
///
/// A warm request that fails with a failure that may pass is tried again up to [`RETRIES`] times, a wait of [`RETRY_AFTER`] and the conversation's jitter apart, or what the provider asked for when that is longer, while the entry lives. One that is answered is saved with the conversation as what warming cost, and charged to the subagent's meter when the conversation is a subagent's. When the warmer is stopped while a request is on its way, that request is left to end, so that what it cost is counted, and nothing is sent after it.
async fn keep_warm(
    shared: Weak<Shared>,
    snapshot: Snapshot,
    ttl: Duration,
    pricing: Pricing,
    flags: Arc<Flags>,
    served: Arc<Mutex<Vec<Served>>>,
) {
    let Some(base) = warm_delay(ttl) else {
        return;
    };
    let target = &snapshot.target;
    let spread = JITTER_SPAN.min(base / 10);
    let delay = base - jitter(&snapshot.whose, &target.model, spread);
    let retry_spread = RETRY_JITTER.min(base / 20);
    let worth = pings_worth(&pricing, target.retention);
    let estimate = pricing.cost(
        &Tokens {
            cache_read: snapshot.prompt_tokens,
            ..Tokens::default()
        },
        target.retention,
    );
    let mut last = snapshot.started;
    let mut pings = 0u32;
    let mut failures = 0u32;
    let mut retry: Option<Instant> = None;
    loop {
        let due = retry.take().unwrap_or(last + delay);
        tokio::time::sleep_until(due).await;
        let Some(held) = shared.upgrade() else {
            return;
        };
        if flags.cancelled() || !wanted(&held, &snapshot) || !alive(Instant::now(), last, ttl) {
            return;
        }
        let running = snapshot.whose.is_subagent() || held.warmer.turn_running();
        let horizon = if running {
            RUNNING_HORIZON
        } else {
            IDLE_HORIZON
        };
        if due > snapshot.started + horizon {
            return;
        }
        let continuation = if running {
            if pings >= worth {
                return;
            }
            1.0
        } else {
            if held.warmer.idle_pings() >= MAX_IDLE_PINGS {
                return;
            }
            held.warmer.idle_chance(due, delay, snapshot.started)
        };
        let saving = expected_saving(
            &pricing,
            target.retention,
            snapshot.prompt_tokens,
            continuation,
        );
        if saving < MINIMUM_SAVING {
            return;
        }
        let budget = held.warm_budget();
        if !budget.admit(Instant::now(), estimate) {
            return;
        }
        drop(held);
        flags.inflight.store(true, Ordering::SeqCst);
        if flags.cancelled() {
            flags.inflight.store(false, Ordering::SeqCst);
            return;
        }
        let pinging = Pinging {
            whose: snapshot.whose.clone(),
            reason: if running { REASON_TURN } else { REASON_IDLE },
            ping: pings + 1,
        };
        let sent = Instant::now();
        let request = PINGING.scope(pinging, snapshot.model.warm(snapshot.request()));
        let answered = match &snapshot.billing {
            Some(billing) => billing.scope(request).await,
            None => request.await,
        };
        flags.inflight.store(false, Ordering::SeqCst);
        let tokens = match answered {
            Ok(Some(tokens)) => tokens,
            Err(error) if !flags.cancelled() && error.is_transient() && failures < RETRIES => {
                failures += 1;
                let wait = (RETRY_AFTER + jitter(&snapshot.whose, &target.model, retry_spread))
                    .max(error.retry_after().unwrap_or_default());
                retry = Some(Instant::now() + wait);
                continue;
            }
            _ => return,
        };
        failures = 0;
        pings += 1;
        last = sent;
        Served::refresh(
            &served,
            snapshot.target.provider,
            &snapshot.target.model,
            sent,
        );
        let cost = pricing.cost(&tokens, target.retention);
        if cost > estimate {
            budget.add(Instant::now(), cost - estimate);
        }
        if let Some(held) = shared.upgrade() {
            if !running {
                held.warmer.count_idle_ping();
            }
            let spent = held.warmer.spend(tokens, cost);
            held.save_fact(SPENT_FACT, &serde_json::to_value(spent).unwrap_or_default());
        }
        if flags.cancelled() {
            return;
        }
    }
}

/// The model a conversation's loop asks: it passes every request on to the model it wraps, and keeps the last one it sent warm in the warmer it holds.
///
/// Summaries, which write nothing to the cache, are not kept warm. The main agent's conversation and the plan model's share the conversation's warmer, since only one of them asks at a time; each subagent's conversation has a warmer of its own, which ends with it.
pub(crate) struct Recorder {
    /// The model requests go to.
    pub(crate) inner: Arc<dyn ChatModel>,
    /// The conversation the turn is in.
    pub(crate) shared: Arc<Shared>,
    /// The provider and model the requests go to.
    pub(crate) provider: Provider,
    /// The model id.
    pub(crate) model: String,
    /// Whether the turn gave the agent the checkpoint and rewind tools.
    pub(crate) checkpoints: bool,
    /// Whose conversation it is.
    pub(crate) whose: Whose,
    /// What keeps the conversation's last request warm.
    pub(crate) warmer: Arc<Warmer>,
}

impl Recorder {
    /// Notes that the request sent at `started`, answered with a prompt of `prompt_tokens` tokens, wrote or read the entries of this model's cache, which live as long as the retention in use says, counted from `started`, as the provider counts them; nothing when the model has no such cache or the prompt was not counted.
    fn served(&self, prompt_tokens: u64, started: Instant) {
        let ttl = omc_providers::cache_ttl(self.provider, &self.model, self.retention());
        if let Some(ttl) = ttl.filter(|_| prompt_tokens > 0) {
            self.warmer.served(Served {
                at: started,
                ttl,
                provider: self.provider,
                model: self.model.clone(),
            });
        }
    }

    /// Keeps the entries of `request`, sent at `started` and answered with a prompt of `prompt_tokens` tokens, warm when warming is on and pays for this model; stops warming the earlier request's otherwise.
    fn keep(&self, request: &Request<'_>, started: Instant, prompt_tokens: u64) {
        let retention = self.retention();
        let costed = omc_providers::pricing(self.provider, &self.model).zip(
            omc_providers::cache_ttl(self.provider, &self.model, retention),
        );
        let wanted = self.shared.warming()
            && !self.shared.closed()
            && omc_providers::warmable(self.provider, &self.model, request.effort);
        let Some((pricing, ttl)) = costed.filter(|_| wanted && prompt_tokens > 0) else {
            self.warmer.stop();
            return;
        };
        let snapshot = Snapshot {
            model: self.inner.clone(),
            target: Target {
                provider: self.provider,
                model: self.model.clone(),
                retention,
                effort: request.effort,
                checkpoints: self.checkpoints,
            },
            whose: self.whose.clone(),
            system: request.system.to_owned(),
            messages: request.messages.to_vec(),
            tools: request.tools.to_vec(),
            prompt_tokens,
            started,
            billing: omc_agent::Billing::capture(),
        };
        self.warmer
            .start(Arc::downgrade(&self.shared), snapshot, ttl, pricing);
    }

    /// How long its requests' cache entries live: as the conversation's setting says for a model of the conversation's provider, and the default for any other, which the setting does not apply to.
    fn retention(&self) -> Retention {
        let same = self
            .shared
            .model()
            .is_none_or(|(held, _)| held == self.provider);
        if same {
            self.shared.retention()
        } else {
            Retention::default()
        }
    }
}

#[async_trait]
impl ChatModel for Recorder {
    /// Sends `request`, measured as [`crate::measure::chat`] describes, and, once it is answered, keeps it warm; the earlier request is no longer warmed from the moment this one is sent, since this one reads its entries anyway.
    async fn complete(
        &self,
        request: Request<'_>,
        sink: &mut dyn Sink,
    ) -> Result<Reply, ProviderError> {
        self.warmer.stop();
        let started = Instant::now();
        let reply = crate::measure::chat(
            self.provider,
            &self.model,
            self.inner.complete(request, sink),
        )
        .await?;
        let prompt_tokens = reply.tokens.map_or(0, |tokens| tokens.context());
        self.served(prompt_tokens, started);
        self.keep(&request, started, prompt_tokens);
        Ok(reply)
    }

    /// Sends `request` without writing to the cache, and does not keep it warm.
    async fn complete_uncached(
        &self,
        request: Request<'_>,
        sink: &mut dyn Sink,
    ) -> Result<Reply, ProviderError> {
        self.inner.complete_uncached(request, sink).await
    }

    /// Warms `request` with the wrapped model.
    async fn warm(&self, request: Request<'_>) -> Result<Option<Tokens>, ProviderError> {
        self.inner.warm(request).await
    }

    /// Stops warming the last request, which the reduced history no longer starts with: the next request writes the part that changed at once, and warming the old one would keep an entry nothing reads. The wrapped model is told too.
    fn reduced(&self) {
        self.warmer.stop();
        self.inner.reduced();
    }

    /// What the wrapped model charges.
    fn pricing(&self) -> Option<(omc_providers::Pricing, Retention)> {
        self.inner.pricing()
    }

    /// Whether the next request of this conversation finds its cache entries gone: the last request, real or warm, that was answered is older than the entries live, or went to another model.
    fn cache_cold(&self) -> bool {
        omc_providers::cache_ttl(self.provider, &self.model, self.retention()).is_some()
            && self.warmer.cold(Instant::now(), self.provider, &self.model)
    }
}

/// Wraps the model of each subagent conversation in a [`Recorder`] of its own, so that the conversation's last request is kept warm for as long as its turn runs, whichever tool or subagent it waits on.
pub(crate) struct Watcher {
    /// The conversation the subagents belong to.
    pub(crate) shared: Arc<Shared>,
    /// The provider that serves the conversation's own model, which a model named without a provider is of.
    pub(crate) provider: Provider,
}

impl omc_agent::Watch for Watcher {
    /// `model` in a recorder with a warmer of its own, when the model `who` asks can be told apart as a provider and an id; unchanged otherwise.
    fn watch(&self, model: Arc<dyn ChatModel>, who: &Subagent) -> Arc<dyn ChatModel> {
        if who.model.is_empty() {
            return model;
        }
        let (provider, id) = crate::picker::provider_named(&who.model)
            .unwrap_or((self.provider, who.model.as_str()));
        Arc::new(Recorder {
            inner: model,
            shared: self.shared.clone(),
            provider,
            model: id.to_owned(),
            checkpoints: false,
            whose: Whose::Subagent(who.clone()),
            warmer: Arc::new(Warmer::default()),
        })
    }
}

#[cfg(test)]
/// Tests for warming the cache.
mod tests {
    use super::*;
    use crate::settings::Mode;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The prices of Claude Opus 5.5.
    fn opus() -> Pricing {
        omc_providers::pricing(Provider::Claude, "claude-opus-5-5").unwrap()
    }

    /// Entries are warmed at nine tenths of their life, keeping a margin before short ones expire.
    #[test]
    fn warms_before_expiry() {
        assert_eq!(
            warm_delay(Duration::from_secs(300)),
            Some(Duration::from_secs(270))
        );
        assert_eq!(
            warm_delay(Duration::from_secs(50)),
            Some(Duration::from_secs(40))
        );
        assert_eq!(warm_delay(Duration::from_secs(5)), None);
    }

    /// While a turn runs, a large prompt is worth warming; while idle, only a larger one is, and a small one never.
    #[test]
    fn saving_weighs_the_chance_of_a_next_request() {
        let price = opus();
        let running = expected_saving(&price, Retention::Short, 100_000, 1.0);
        assert!((running - (0.5 - 0.02 - 0.02)).abs() < 1e-9);
        assert!(
            expected_saving(&price, Retention::Short, 100_000, IDLE_CONTINUATION) > MINIMUM_SAVING
        );
        assert!(
            expected_saving(&price, Retention::Short, 20_000, IDLE_CONTINUATION) < MINIMUM_SAVING
        );
        assert!(
            expected_saving(&price, Retention::Long, 100_000, 1.0)
                > expected_saving(&price, Retention::Short, 100_000, 1.0)
        );
    }

    /// A model that answers with a prompt of a fixed size and counts the warm requests it gets.
    struct Counting {
        /// How many tokens each prompt holds.
        tokens: u64,
        /// How many warm requests came.
        warms: AtomicUsize,
    }

    #[async_trait]
    impl ChatModel for Counting {
        /// Answers with nothing but usage.
        async fn complete(&self, _: Request<'_>, _: &mut dyn Sink) -> Result<Reply, ProviderError> {
            Ok(Reply {
                tokens: Some(Tokens {
                    cache_read: self.tokens,
                    ..Tokens::default()
                }),
                ..Reply::default()
            })
        }

        /// Counts the warm request and reports it as a cache read.
        async fn warm(&self, _: Request<'_>) -> Result<Option<Tokens>, ProviderError> {
            self.warms.fetch_add(1, Ordering::SeqCst);
            Ok(Some(Tokens {
                cache_read: self.tokens,
                ..Tokens::default()
            }))
        }
    }

    /// A sink that drops everything.
    struct Nowhere;

    impl Sink for Nowhere {
        /// Ignores the start of a block.
        fn start(&mut self, _: omc_providers::Part) {}

        /// Ignores a chunk of text.
        fn text(&mut self, _: &str) {}

        /// Ignores a chunk of thinking.
        fn thinking(&mut self, _: &str) {}
    }

    /// Sends one request of a prompt of `tokens` tokens through a recorder on Claude Opus 5.5, with a turn running when `running`, lets `minutes` pass, and returns how many warm requests were sent and the conversation.
    async fn after(tokens: u64, running: bool, minutes: u64) -> (usize, Arc<Shared>) {
        let (out, _events) = tokio::sync::mpsc::unbounded_channel();
        let shared = Shared::new(out);
        shared.open(
            Provider::Claude,
            Vec::new(),
            "claude-opus-5-5".into(),
            Mode::Yolo,
        );
        let model = Arc::new(Counting {
            tokens,
            warms: AtomicUsize::new(0),
        });
        let recorder = Recorder {
            inner: model.clone(),
            shared: shared.clone(),
            provider: Provider::Claude,
            model: "claude-opus-5-5".into(),
            checkpoints: false,
            whose: Whose::Main,
            warmer: shared.warmer.clone(),
        };
        let turn = running.then(|| shared.warmer.running());
        let messages = [Message::User("hi".into())];
        let request = Request {
            system: "s",
            messages: &messages,
            tools: &[],
            effort: shared.effort_now(),
        };
        recorder.complete(request, &mut Nowhere).await.unwrap();
        tokio::time::sleep(Duration::from_secs(minutes * 60)).await;
        drop(turn);
        (model.warms.load(Ordering::SeqCst), shared)
    }

    /// While a turn runs, a large prompt is warmed every four and a half minutes, for an hour at most.
    #[tokio::test(start_paused = true)]
    async fn running_turns_are_warmed_for_an_hour() {
        let (warms, _) = after(100_000, true, 20).await;
        assert_eq!(warms, 4);
        let (warms, shared) = after(100_000, true, 120).await;
        assert_eq!(warms, 13);
        let spent = shared.warmer.with(|state| state.spent);
        assert_eq!(spent.warms, 13);
        assert_eq!(spent.tokens.cache_read, 13 * 100_000);
    }

    /// While idle, a large prompt is warmed for half an hour at most, and a small one not at all.
    #[tokio::test(start_paused = true)]
    async fn idle_warming_is_shorter_and_needs_a_larger_prompt() {
        assert_eq!(after(100_000, false, 120).await.0, 6);
        assert_eq!(after(20_000, false, 120).await.0, 0);
    }

    /// Turning warming off, or another model, stops it.
    #[tokio::test(start_paused = true)]
    async fn warming_follows_the_settings() {
        let (out, _events) = tokio::sync::mpsc::unbounded_channel();
        let shared = Shared::new(out);
        shared.open(
            Provider::Claude,
            Vec::new(),
            "claude-opus-5-5".into(),
            Mode::Yolo,
        );
        shared.set_warming(false);
        let model = Arc::new(Counting {
            tokens: 100_000,
            warms: AtomicUsize::new(0),
        });
        let recorder = Recorder {
            inner: model.clone(),
            shared: shared.clone(),
            provider: Provider::Claude,
            model: "claude-opus-5-5".into(),
            checkpoints: false,
            whose: Whose::Main,
            warmer: shared.warmer.clone(),
        };
        let _turn = shared.warmer.running();
        let messages = [Message::User("hi".into())];
        let request = Request {
            system: "s",
            messages: &messages,
            tools: &[],
            effort: shared.effort_now(),
        };
        recorder.complete(request, &mut Nowhere).await.unwrap();
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert_eq!(model.warms.load(Ordering::SeqCst), 0);
        shared.set_warming(true);
        recorder.complete(request, &mut Nowhere).await.unwrap();
        tokio::time::sleep(Duration::from_secs(300)).await;
        assert_eq!(model.warms.load(Ordering::SeqCst), 1);
        shared.set_model("claude-sonnet-5-5");
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert_eq!(model.warms.load(Ordering::SeqCst), 1);
    }

    /// A conversation on Claude Opus 5.5 with a turn running, a recorder for it and the model behind that, which answers with a prompt of 100,000 tokens.
    fn warming_turn() -> (Arc<Shared>, Running, Recorder, Arc<Counting>) {
        let (out, _events) = tokio::sync::mpsc::unbounded_channel();
        let shared = Shared::new(out);
        shared.open(
            Provider::Claude,
            Vec::new(),
            "claude-opus-5-5".into(),
            Mode::Yolo,
        );
        let model = Arc::new(Counting {
            tokens: 100_000,
            warms: AtomicUsize::new(0),
        });
        let recorder = Recorder {
            inner: model.clone(),
            shared: shared.clone(),
            provider: Provider::Claude,
            model: "claude-opus-5-5".into(),
            checkpoints: false,
            whose: Whose::Main,
            warmer: shared.warmer.clone(),
        };
        let turn = shared.warmer.running();
        (shared, turn, recorder, model)
    }

    /// Another effort, or turning the checkpoint tools on or off, stops warming a request sent with the earlier setting, even when the warmer is not told.
    #[tokio::test(start_paused = true)]
    async fn warming_follows_effort_and_checkpoints() {
        for change in ["effort", "checkpoints"] {
            let (shared, _turn, recorder, model) = warming_turn();
            let messages = [Message::User("hi".into())];
            let request = Request {
                system: "s",
                messages: &messages,
                tools: &[],
                effort: shared.effort_now(),
            };
            recorder.complete(request, &mut Nowhere).await.unwrap();
            let other = omc_providers::efforts(Provider::Claude, "claude-opus-5-5")
                .into_iter()
                .find(|effort| Some(*effort) != shared.effort_now());
            shared.change_quietly(|effort, checkpoints| match change {
                "effort" => *effort = other,
                _ => *checkpoints = true,
            });
            tokio::time::sleep(Duration::from_secs(600)).await;
            assert_eq!(model.warms.load(Ordering::SeqCst), 0, "{change}");
        }
    }

    /// A model that answers its first request at once and takes ten minutes over each later one, counting the warm requests it gets meanwhile.
    struct Slow {
        /// How many requests came.
        asked: AtomicUsize,
        /// How many warm requests came.
        warms: AtomicUsize,
    }

    #[async_trait]
    impl ChatModel for Slow {
        /// Answers with usage only, at once the first time and after ten minutes afterwards.
        async fn complete(&self, _: Request<'_>, _: &mut dyn Sink) -> Result<Reply, ProviderError> {
            if self.asked.fetch_add(1, Ordering::SeqCst) > 0 {
                tokio::time::sleep(Duration::from_secs(600)).await;
            }
            Ok(Reply {
                tokens: Some(Tokens {
                    cache_read: 100_000,
                    ..Tokens::default()
                }),
                ..Reply::default()
            })
        }

        /// Counts the warm request.
        async fn warm(&self, _: Request<'_>) -> Result<Option<Tokens>, ProviderError> {
            self.warms.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }
    }

    /// No warm request is sent while a later request is on its way, since that request reads the entries itself.
    #[tokio::test(start_paused = true)]
    async fn nothing_is_warmed_while_a_request_is_on_its_way() {
        let (shared, _turn, _, _) = warming_turn();
        let model = Arc::new(Slow {
            asked: AtomicUsize::new(0),
            warms: AtomicUsize::new(0),
        });
        let recorder = Recorder {
            inner: model.clone(),
            shared: shared.clone(),
            provider: Provider::Claude,
            model: "claude-opus-5-5".into(),
            checkpoints: false,
            whose: Whose::Main,
            warmer: shared.warmer.clone(),
        };
        let messages = [Message::User("hi".into())];
        let request = Request {
            system: "s",
            messages: &messages,
            tools: &[],
            effort: shared.effort_now(),
        };
        recorder.complete(request, &mut Nowhere).await.unwrap();
        recorder.complete(request, &mut Nowhere).await.unwrap();
        assert_eq!(model.warms.load(Ordering::SeqCst), 0);
    }

    /// A recorder of `whose` conversation over `inner`, which keeps its last request warm in `warmer`.
    fn recorder_of(
        shared: &Arc<Shared>,
        inner: Arc<dyn ChatModel>,
        model: &str,
        whose: Whose,
        warmer: Arc<Warmer>,
    ) -> Recorder {
        Recorder {
            inner,
            shared: shared.clone(),
            provider: Provider::Claude,
            model: model.into(),
            checkpoints: false,
            whose,
            warmer,
        }
    }

    /// A subagent named `id`, of the kind `task`.
    fn subagent(id: &str, model: &str) -> Subagent {
        Subagent {
            id: id.into(),
            kind: "task".into(),
            model: model.into(),
        }
    }

    /// Sends one request of 100,000 tokens through `recorder` with no effort asked.
    async fn send(recorder: &Recorder) {
        let messages = [Message::User("hi".into())];
        let request = Request {
            system: "s",
            messages: &messages,
            tools: &[],
            effort: None,
        };
        recorder.complete(request, &mut Nowhere).await.unwrap();
    }

    /// A conversation on Claude Opus 5.5, open, with no turn running.
    fn conversation() -> Arc<Shared> {
        let (out, _events) = tokio::sync::mpsc::unbounded_channel();
        let shared = Shared::new(out);
        shared.open(
            Provider::Claude,
            Vec::new(),
            "claude-opus-5-5".into(),
            Mode::Yolo,
        );
        shared
    }

    /// A model that counts its warm requests and answers a prompt of 100,000 tokens.
    fn counting() -> Arc<Counting> {
        Arc::new(Counting {
            tokens: 100_000,
            warms: AtomicUsize::new(0),
        })
    }

    /// A warm request costs the read price and a miss the write price less it, so warm requests pay for as many in a row as the one is of the other: eleven where a read costs a tenth of the input price and a write a quarter more, twenty-four where a read costs a twentieth.
    #[test]
    fn warm_requests_are_worth_the_miss_they_prevent() {
        let sonnet = omc_providers::pricing(Provider::Claude, "claude-sonnet-4-5").unwrap();
        assert_eq!(pings_worth(&sonnet, Retention::Short), 11);
        assert_eq!(pings_worth(&opus(), Retention::Short), 24);
        let free = Pricing {
            cache_read: 0.0,
            ..sonnet
        };
        assert_eq!(pings_worth(&free, Retention::Short), u32::MAX);
        let ttl = Duration::from_secs(300);
        let delay = warm_delay(ttl).unwrap();
        assert!(delay * 11 < RUNNING_HORIZON && delay * 13 <= RUNNING_HORIZON);
    }

    /// While a turn runs a conversation is warmed no more often than warming costs less than a miss, whatever the horizon.
    #[tokio::test(start_paused = true)]
    async fn warming_stops_when_it_costs_more_than_a_miss() {
        let shared = conversation();
        let model = counting();
        let recorder = recorder_of(
            &shared,
            model.clone(),
            "claude-sonnet-4-5",
            Whose::Subagent(subagent("1", "claude-sonnet-4-5")),
            Arc::new(Warmer::default()),
        );
        send(&recorder).await;
        tokio::time::sleep(Duration::from_secs(120 * 60)).await;
        assert_eq!(model.warms.load(Ordering::SeqCst), 11);
    }

    /// A subagent's conversation is warmed while the conversation's own turn is not running, as one inside a running turn; the main agent's is not touched.
    #[tokio::test(start_paused = true)]
    async fn a_subagent_is_warmed_while_its_turn_runs() {
        let shared = conversation();
        let model = counting();
        let recorder = recorder_of(
            &shared,
            model.clone(),
            "claude-sonnet-5-5",
            Whose::Subagent(subagent("1", "claude-sonnet-5-5")),
            Arc::new(Warmer::default()),
        );
        send(&recorder).await;
        assert!(recorder.warmer.armed() && !shared.warmer.armed());
        tokio::time::sleep(Duration::from_secs(20 * 60)).await;
        assert_eq!(model.warms.load(Ordering::SeqCst), 4);
        let spent = shared.warmer.with(|state| state.spent);
        assert_eq!(spent.warms, 4);
    }

    /// A subagent's request does not stop the warming of the main agent's last request, which waits for the subagent.
    #[tokio::test(start_paused = true)]
    async fn a_subagent_does_not_stop_the_main_agents_warming() {
        let (shared, _turn, main, model) = warming_turn();
        send_main(&shared, &main).await;
        let sub = recorder_of(
            &shared,
            model.clone(),
            "claude-sonnet-5-5",
            Whose::Subagent(subagent("1", "claude-sonnet-5-5")),
            Arc::new(Warmer::default()),
        );
        send(&sub).await;
        assert!(shared.warmer.armed() && sub.warmer.armed());
        tokio::time::sleep(Duration::from_secs(280)).await;
        assert_eq!(model.warms.load(Ordering::SeqCst), 2);
    }

    /// When a subagent's turn ends, its conversation is no longer warmed.
    #[tokio::test(start_paused = true)]
    async fn a_finished_subagent_is_not_warmed() {
        let shared = conversation();
        let model = counting();
        let recorder = recorder_of(
            &shared,
            model.clone(),
            "claude-sonnet-5-5",
            Whose::Subagent(subagent("1", "claude-sonnet-5-5")),
            Arc::new(Warmer::default()),
        );
        send(&recorder).await;
        drop(recorder);
        tokio::time::sleep(Duration::from_secs(20 * 60)).await;
        assert_eq!(model.warms.load(Ordering::SeqCst), 0);
    }

    /// The plan model's requests are warmed although the conversation's own model is another.
    #[tokio::test(start_paused = true)]
    async fn the_plan_models_conversation_is_warmed() {
        let (shared, _turn, _, model) = warming_turn();
        let plan = recorder_of(
            &shared,
            model.clone(),
            "claude-sonnet-5-5",
            Whose::Plan,
            shared.warmer.clone(),
        );
        send(&plan).await;
        tokio::time::sleep(Duration::from_secs(280)).await;
        assert_eq!(model.warms.load(Ordering::SeqCst), 1);
    }

    /// What the watcher wraps a subagent's model in keeps its requests warm; a subagent with no model named is left as it is.
    #[tokio::test(start_paused = true)]
    async fn the_watcher_wraps_a_subagents_model() {
        let shared = conversation();
        let model = counting();
        let watcher = Watcher {
            shared: shared.clone(),
            provider: Provider::Claude,
        };
        let inner: Arc<dyn ChatModel> = model.clone();
        let bare = omc_agent::Watch::watch(&watcher, inner.clone(), &subagent("1", ""));
        assert!(Arc::ptr_eq(&bare, &inner));
        let wrapped = omc_agent::Watch::watch(&watcher, inner, &subagent("2", "claude-sonnet-5-5"));
        let messages = [Message::User("hi".into())];
        let request = Request {
            system: "s",
            messages: &messages,
            tools: &[],
            effort: None,
        };
        wrapped.complete(request, &mut Nowhere).await.unwrap();
        tokio::time::sleep(Duration::from_secs(280)).await;
        assert_eq!(model.warms.load(Ordering::SeqCst), 1);
        drop(wrapped);
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert_eq!(model.warms.load(Ordering::SeqCst), 1);
    }

    /// A conversation that has had no request answered is not cold; one with warming off is cold once its entry has outlived its lifetime, less the margin the warmer keeps, and not before.
    #[tokio::test(start_paused = true)]
    async fn the_cache_is_cold_once_the_entry_has_expired() {
        let shared = conversation();
        shared.set_warming(false);
        let recorder = recorder_of(
            &shared,
            counting(),
            "claude-opus-5-5",
            Whose::Main,
            shared.warmer.clone(),
        );
        assert!(!recorder.cache_cold());
        send(&recorder).await;
        assert!(!recorder.cache_cold());
        tokio::time::sleep(Duration::from_secs(290)).await;
        assert!(!recorder.cache_cold());
        tokio::time::sleep(Duration::from_secs(9)).await;
        assert!(recorder.cache_cold());
        send(&recorder).await;
        assert!(!recorder.cache_cold());
    }

    /// Warm requests keep the cache from going cold, as they keep the entry alive.
    #[tokio::test(start_paused = true)]
    async fn warm_requests_keep_the_cache_from_going_cold() {
        let (shared, _turn, recorder, model) = warming_turn();
        send_main(&shared, &recorder).await;
        tokio::time::sleep(Duration::from_secs(20 * 60)).await;
        assert_eq!(model.warms.load(Ordering::SeqCst), 4);
        assert!(!recorder.cache_cold());
    }

    /// After a change of model the first request is cold: the entries belong to the model that wrote them, for the conversation's own model and for the plan model, which share a warmer; an unchanged model is not cold.
    #[tokio::test(start_paused = true)]
    async fn a_change_of_model_makes_the_cache_cold() {
        let shared = conversation();
        shared.set_warming(false);
        let main = recorder_of(
            &shared,
            counting(),
            "claude-opus-5-5",
            Whose::Main,
            shared.warmer.clone(),
        );
        send(&main).await;
        let other = recorder_of(
            &shared,
            counting(),
            "claude-sonnet-5-5",
            Whose::Main,
            shared.warmer.clone(),
        );
        assert!(!main.cache_cold());
        assert!(other.cache_cold());
        send(&other).await;
        assert!(!other.cache_cold());
        assert!(!main.cache_cold());
    }

    /// Plan mode switched on and off in turns does not make either model look cold: each is judged by its own latest request, so an entry that is alive is not given up for a reduction.
    #[tokio::test(start_paused = true)]
    async fn alternating_models_keep_their_own_entries() {
        let shared = conversation();
        let main = recorder_of(
            &shared,
            counting(),
            "claude-opus-5-5",
            Whose::Main,
            shared.warmer.clone(),
        );
        let plan = recorder_of(
            &shared,
            counting(),
            "claude-sonnet-5-5",
            Whose::Plan,
            shared.warmer.clone(),
        );
        shared.set_warming(false);
        for _ in 0..3 {
            send(&main).await;
            tokio::time::sleep(Duration::from_secs(100)).await;
            send(&plan).await;
            tokio::time::sleep(Duration::from_secs(100)).await;
            assert!(!main.cache_cold());
            assert!(!plan.cache_cold());
        }
        tokio::time::sleep(Duration::from_secs(250)).await;
        assert!(main.cache_cold() && plan.cache_cold());
    }

    /// The life of an entry is counted from when the request was sent, as the provider counts it, not from when it was answered: a request that takes ten minutes leaves the cache cold when it ends.
    #[tokio::test(start_paused = true)]
    async fn the_entry_lives_from_the_request_not_the_answer() {
        let shared = conversation();
        shared.set_warming(false);
        let model = Arc::new(Slow {
            asked: AtomicUsize::new(0),
            warms: AtomicUsize::new(0),
        });
        let recorder = recorder_of(
            &shared,
            model,
            "claude-opus-5-5",
            Whose::Main,
            shared.warmer.clone(),
        );
        send(&recorder).await;
        assert!(!recorder.cache_cold());
        send(&recorder).await;
        assert!(recorder.cache_cold());
    }

    /// A subagent's conversation has its own entry: it is cold when its own last request is old, whatever the main agent's is, and the main agent's is not cold because a subagent's is.
    #[tokio::test(start_paused = true)]
    async fn a_subagents_cache_goes_cold_on_its_own() {
        let shared = conversation();
        shared.set_warming(false);
        let main = recorder_of(
            &shared,
            counting(),
            "claude-opus-5-5",
            Whose::Main,
            shared.warmer.clone(),
        );
        let sub = recorder_of(
            &shared,
            counting(),
            "claude-sonnet-5-5",
            Whose::Subagent(subagent("1", "claude-sonnet-5-5")),
            Arc::new(Warmer::default()),
        );
        send(&sub).await;
        tokio::time::sleep(Duration::from_secs(200)).await;
        send(&main).await;
        tokio::time::sleep(Duration::from_secs(150)).await;
        assert!(sub.cache_cold());
        assert!(!main.cache_cold());
    }

    /// A new conversation opened in place of the old one starts with no entry.
    #[tokio::test(start_paused = true)]
    async fn a_reset_forgets_the_entry() {
        let shared = conversation();
        shared.set_warming(false);
        let recorder = recorder_of(
            &shared,
            counting(),
            "claude-opus-5-5",
            Whose::Main,
            shared.warmer.clone(),
        );
        send(&recorder).await;
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert!(recorder.cache_cold());
        shared.warmer.reset();
        assert!(!recorder.cache_cold());
    }

    /// A model that records what each warm request it gets is for.
    struct Noting {
        /// What the warm requests were for, in order.
        seen: Mutex<Vec<Pinging>>,
    }

    #[async_trait]
    impl ChatModel for Noting {
        /// Answers with a prompt of 100,000 tokens.
        async fn complete(&self, _: Request<'_>, _: &mut dyn Sink) -> Result<Reply, ProviderError> {
            Ok(Reply {
                tokens: Some(Tokens {
                    cache_read: 100_000,
                    ..Tokens::default()
                }),
                ..Reply::default()
            })
        }

        /// Records what the request is for.
        async fn warm(&self, _: Request<'_>) -> Result<Option<Tokens>, ProviderError> {
            self.seen.lock().unwrap().extend(pinging());
            Ok(Some(Tokens {
                cache_read: 100_000,
                ..Tokens::default()
            }))
        }
    }

    /// A warm request says which conversation it keeps warm, why it is sent and which one it is, and the subagent it belongs to.
    #[tokio::test(start_paused = true)]
    async fn warm_requests_say_whose_they_are() {
        let shared = conversation();
        let model = Arc::new(Noting {
            seen: Mutex::new(Vec::new()),
        });
        let recorder = recorder_of(
            &shared,
            model.clone(),
            "claude-sonnet-5-5",
            Whose::Subagent(subagent("7", "claude-sonnet-5-5")),
            Arc::new(Warmer::default()),
        );
        send(&recorder).await;
        tokio::time::sleep(Duration::from_secs(560)).await;
        let seen = model.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!((seen[0].reason, seen[0].ping), (REASON_TURN, 1));
        assert_eq!(seen[1].ping, 2);
        assert_eq!(seen[0].whose.label(), "7");
        assert_eq!(
            seen[0].whose.subagent().map(|who| who.kind.as_str()),
            Some("task")
        );
        assert!(pinging().is_none());
    }

    /// An idle conversation's warm requests say so.
    #[tokio::test(start_paused = true)]
    async fn idle_warm_requests_say_why() {
        let shared = conversation();
        let model = Arc::new(Noting {
            seen: Mutex::new(Vec::new()),
        });
        let recorder = recorder_of(
            &shared,
            model.clone(),
            "claude-opus-5-5",
            Whose::Main,
            shared.warmer.clone(),
        );
        let messages = [Message::User("hi".into())];
        let request = Request {
            system: "s",
            messages: &messages,
            tools: &[],
            effort: shared.effort_now(),
        };
        recorder.complete(request, &mut Nowhere).await.unwrap();
        tokio::time::sleep(Duration::from_secs(280)).await;
        let seen = model.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            (seen[0].reason, seen[0].whose.label()),
            (REASON_IDLE, "main")
        );
    }

    /// A conversation that was closed is not warmed, and a request sent after it starts no warming.
    #[tokio::test(start_paused = true)]
    async fn a_closed_conversation_is_not_warmed() {
        let (shared, _turn, recorder, model) = warming_turn();
        send_main(&shared, &recorder).await;
        shared.close();
        assert!(!shared.warmer.armed());
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert_eq!(model.warms.load(Ordering::SeqCst), 0);
        send_main(&shared, &recorder).await;
        assert!(!shared.warmer.armed());
        shared.open(
            Provider::Claude,
            Vec::new(),
            "claude-opus-5-5".into(),
            Mode::Yolo,
        );
        assert!(!shared.closed());
    }

    /// A closed conversation whose warmer was not stopped, as when something else still holds its state, sends nothing either.
    #[tokio::test(start_paused = true)]
    async fn a_closed_flag_alone_ends_warming() {
        let (shared, _turn, recorder, model) = warming_turn();
        send_main(&shared, &recorder).await;
        shared.mark_closed();
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert_eq!(model.warms.load(Ordering::SeqCst), 0);
    }

    /// A reduction of the history stops warming the request before it, which the next request no longer starts with.
    #[tokio::test(start_paused = true)]
    async fn a_reduction_stops_warming_the_stale_request() {
        let (shared, _turn, recorder, model) = warming_turn();
        send_main(&shared, &recorder).await;
        assert!(shared.warmer.armed());
        recorder.reduced();
        assert!(!shared.warmer.armed());
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert_eq!(model.warms.load(Ordering::SeqCst), 0);
        send_main(&shared, &recorder).await;
        tokio::time::sleep(Duration::from_secs(280)).await;
        assert_eq!(model.warms.load(Ordering::SeqCst), 1);
    }

    /// A model whose first warm request fails and whose later ones are answered.
    struct Flaky {
        /// How many warm requests came.
        warms: AtomicUsize,
    }

    #[async_trait]
    impl ChatModel for Flaky {
        /// Answers with a prompt of 100,000 tokens.
        async fn complete(&self, _: Request<'_>, _: &mut dyn Sink) -> Result<Reply, ProviderError> {
            Ok(Reply {
                tokens: Some(Tokens {
                    cache_read: 100_000,
                    ..Tokens::default()
                }),
                ..Reply::default()
            })
        }

        /// Fails the first time and answers afterwards.
        async fn warm(&self, _: Request<'_>) -> Result<Option<Tokens>, ProviderError> {
            if self.warms.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(ProviderError::Stream("overloaded".into()));
            }
            Ok(Some(Tokens {
                cache_read: 100_000,
                ..Tokens::default()
            }))
        }
    }

    /// A warm request that fails is tried again before the entry expires, and warming goes on after it is answered.
    #[tokio::test(start_paused = true)]
    async fn a_failed_warm_request_is_tried_again() {
        let shared = conversation();
        let model = Arc::new(Flaky {
            warms: AtomicUsize::new(0),
        });
        let recorder = recorder_of(
            &shared,
            model.clone(),
            "claude-sonnet-5-5",
            Whose::Subagent(subagent("1", "claude-sonnet-5-5")),
            Arc::new(Warmer::default()),
        );
        send(&recorder).await;
        tokio::time::sleep(Duration::from_secs(290)).await;
        assert_eq!(model.warms.load(Ordering::SeqCst), 2);
        assert_eq!(shared.warmer.with(|state| state.spent.warms), 1);
        tokio::time::sleep(Duration::from_secs(280)).await;
        assert_eq!(model.warms.load(Ordering::SeqCst), 3);
    }

    /// A timer that fires late still warms while the entry can be read, and not once it may be gone.
    #[test]
    fn a_late_timer_warms_while_the_entry_lives() {
        let last = Instant::now();
        let ttl = Duration::from_secs(300);
        assert!(alive(last + Duration::from_secs(270), last, ttl));
        assert!(alive(last + Duration::from_secs(290), last, ttl));
        assert!(alive(last + Duration::from_secs(298), last, ttl));
        assert!(!alive(last + Duration::from_secs(299), last, ttl));
        assert!(!alive(last + Duration::from_secs(400), last, ttl));
    }

    /// Until three idle periods have ended the chance is the default; after that it is what they show about the periods still going.
    #[test]
    fn the_idle_chance_follows_the_conversations_history() {
        let minutes = |count: &[u64]| -> Vec<Duration> {
            count.iter().map(|n| Duration::from_secs(n * 60)).collect()
        };
        let (elapsed, interval) = (Duration::from_secs(270), Duration::from_secs(270));
        assert_eq!(idle_chance(&[], elapsed, interval), IDLE_CONTINUATION);
        assert_eq!(
            idle_chance(&minutes(&[40, 40]), elapsed, interval),
            IDLE_CONTINUATION
        );
        let away = idle_chance(&minutes(&[40, 50, 90]), elapsed, interval);
        assert!((away - 0.45 / 6.0).abs() < 1e-9);
        let quick = idle_chance(&minutes(&[5, 5, 5, 5]), elapsed, interval);
        assert!((quick - 4.45 / 7.0).abs() < 1e-9);
        let late = idle_chance(&minutes(&[1, 2, 3]), elapsed, interval);
        assert!((late - IDLE_CONTINUATION).abs() < 1e-9);
        assert!(
            expected_saving(&opus(), Retention::Short, 100_000, away) < MINIMUM_SAVING,
            "a reader who stays away is not worth warming for"
        );
        assert!(
            expected_saving(&opus(), Retention::Short, 100_000, quick) > MINIMUM_SAVING,
            "a reader who comes back at once is"
        );
    }

    /// How long each idle period lasted is remembered when the next turn starts, and the idle warm requests are counted afresh.
    #[tokio::test(start_paused = true)]
    async fn idle_periods_are_remembered() {
        let warmer = Arc::new(Warmer::default());
        warmer.reader_spoke();
        drop(warmer.running());
        tokio::time::sleep(Duration::from_secs(6 * 60)).await;
        warmer.count_idle_ping();
        warmer.reader_spoke();
        let turn = warmer.running();
        assert_eq!(
            warmer.with(|state| state.gaps.clone()),
            vec![Duration::from_secs(6 * 60)]
        );
        assert_eq!(warmer.idle_pings(), 0);
        let again = warmer.running();
        assert_eq!(warmer.with(|state| state.gaps.len()), 1);
        drop((turn, again));
        for _ in 0..MAX_GAPS + 3 {
            tokio::time::sleep(Duration::from_secs(60)).await;
            warmer.reader_spoke();
            drop(warmer.running());
        }
        assert_eq!(warmer.with(|state| state.gaps.len()), MAX_GAPS);
    }

    /// A conversation whose reader always stays away longer than the horizon stops being warmed while idle, and one whose reader comes back at once goes on.
    #[tokio::test(start_paused = true)]
    async fn idle_warming_follows_when_the_reader_comes_back() {
        let away = conversation();
        for _ in 0..4 {
            away.warmer.reader_spoke();
            drop(away.warmer.running());
            tokio::time::sleep(Duration::from_secs(40 * 60)).await;
        }
        let model = counting();
        let recorder = recorder_of(
            &away,
            model.clone(),
            "claude-opus-5-5",
            Whose::Main,
            away.warmer.clone(),
        );
        away.warmer.reader_spoke();
        let turn = away.warmer.running();
        send_main(&away, &recorder).await;
        drop(turn);
        tokio::time::sleep(Duration::from_secs(30 * 60)).await;
        assert_eq!(model.warms.load(Ordering::SeqCst), 0);

        let back = conversation();
        for _ in 0..4 {
            back.warmer.reader_spoke();
            drop(back.warmer.running());
            tokio::time::sleep(Duration::from_secs(6 * 60)).await;
        }
        let model = counting();
        let recorder = recorder_of(
            &back,
            model.clone(),
            "claude-opus-5-5",
            Whose::Main,
            back.warmer.clone(),
        );
        back.warmer.reader_spoke();
        let turn = back.warmer.running();
        send_main(&back, &recorder).await;
        drop(turn);
        tokio::time::sleep(Duration::from_secs(30 * 60)).await;
        assert!(model.warms.load(Ordering::SeqCst) > 0);
    }

    /// Sends one request through the main agent's `recorder` of `shared`, with the conversation's effort.
    async fn send_main(shared: &Arc<Shared>, recorder: &Recorder) {
        let messages = [Message::User("hi".into())];
        let request = Request {
            system: "s",
            messages: &messages,
            tools: &[],
            effort: shared.effort_now(),
        };
        recorder.complete(request, &mut Nowhere).await.unwrap();
    }

    /// No more than [`MAX_IDLE_PINGS`] warm requests are sent in one idle period.
    #[tokio::test(start_paused = true)]
    async fn idle_warm_requests_are_capped() {
        let shared = conversation();
        let model = counting();
        let recorder = recorder_of(
            &shared,
            model.clone(),
            "claude-opus-5-5",
            Whose::Main,
            shared.warmer.clone(),
        );
        shared
            .warmer
            .with(|state| state.idle_pings = MAX_IDLE_PINGS);
        send_main(&shared, &recorder).await;
        tokio::time::sleep(Duration::from_secs(30 * 60)).await;
        assert_eq!(model.warms.load(Ordering::SeqCst), 0);
    }

    /// Which models can be warmed: a Claude model that thinks within a token budget cannot, since its request with no output would have to change the budget, which the cache is keyed on; those that think adaptively, and any model asked not to think, can.
    #[test]
    fn budgeted_thinking_cannot_be_warmed() {
        for (model, effort, warmable) in [
            ("claude-sonnet-5-5", Some(Effort::High), true),
            ("claude-opus-5-5", Some(Effort::High), true),
            ("claude-sonnet-4-5", Some(Effort::High), false),
            ("claude-opus-4-5", Some(Effort::High), false),
            ("claude-sonnet-4-5", None, true),
        ] {
            assert_eq!(
                omc_providers::warmable(Provider::Claude, model, effort),
                warmable,
                "{model} at {effort:?}"
            );
        }
    }

    /// Opening a conversation forgets what warming cost the one before and how its idle periods went; what a saved conversation says it cost is taken back, and nothing that cannot be read.
    #[tokio::test(start_paused = true)]
    async fn opening_a_conversation_starts_warming_afresh() {
        let shared = conversation();
        shared.warmer.reader_spoke();
        drop(shared.warmer.running());
        tokio::time::sleep(Duration::from_secs(6 * 60)).await;
        shared.warmer.reader_spoke();
        drop(shared.warmer.running());
        shared.warmer.count_idle_ping();
        shared.warmer.spend(
            Tokens {
                cache_read: 1,
                ..Tokens::default()
            },
            0.5,
        );
        assert_eq!(shared.warmer.with(|state| state.gaps.len()), 1);
        shared.open(
            Provider::Claude,
            Vec::new(),
            "claude-opus-5-5".into(),
            Mode::Yolo,
        );
        shared.warmer.with(|state| {
            assert!(state.gaps.is_empty() && state.idle_since.is_none());
            assert_eq!((state.idle_pings, state.spent), (0, Spent::default()));
        });
        shared
            .warmer
            .restore(Some(serde_json::json!({ "warms": 3, "dollars": 0.5 })));
        assert_eq!(shared.warmer.with(|state| state.spent.warms), 3);
        shared.warmer.restore(Some(serde_json::json!("garbage")));
        assert_eq!(shared.warmer.with(|state| state.spent), Spent::default());
        shared.warmer.restore(None);
        assert_eq!(shared.warmer.with(|state| state.spent), Spent::default());
    }

    /// A model whose warm request takes thirty seconds and counts how many started and how many ended.
    struct Lingering {
        /// How many warm requests started.
        started: AtomicUsize,
        /// How many warm requests ended.
        finished: AtomicUsize,
    }

    #[async_trait]
    impl ChatModel for Lingering {
        /// Answers with a prompt of 100,000 tokens.
        async fn complete(&self, _: Request<'_>, _: &mut dyn Sink) -> Result<Reply, ProviderError> {
            Ok(Reply {
                tokens: Some(Tokens {
                    cache_read: 100_000,
                    ..Tokens::default()
                }),
                ..Reply::default()
            })
        }

        /// Takes thirty seconds to answer.
        async fn warm(&self, _: Request<'_>) -> Result<Option<Tokens>, ProviderError> {
            self.started.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_secs(30)).await;
            self.finished.fetch_add(1, Ordering::SeqCst);
            Ok(Some(Tokens {
                cache_read: 100_000,
                ..Tokens::default()
            }))
        }
    }

    /// A warm request on its way when the warmer is stopped is left to end, and counted, and sends nothing after it.
    #[tokio::test(start_paused = true)]
    async fn a_warm_request_on_its_way_is_left_to_end() {
        let shared = conversation();
        let model = Arc::new(Lingering {
            started: AtomicUsize::new(0),
            finished: AtomicUsize::new(0),
        });
        let recorder = recorder_of(
            &shared,
            model.clone(),
            "claude-sonnet-5-5",
            Whose::Subagent(subagent("1", "claude-sonnet-5-5")),
            Arc::new(Warmer::default()),
        );
        send(&recorder).await;
        tokio::time::sleep(Duration::from_secs(272)).await;
        assert_eq!(model.started.load(Ordering::SeqCst), 1);
        assert_eq!(model.finished.load(Ordering::SeqCst), 0);
        recorder.reduced();
        tokio::time::sleep(Duration::from_secs(40)).await;
        assert_eq!(model.finished.load(Ordering::SeqCst), 1);
        assert_eq!(shared.warmer.with(|state| state.spent.warms), 1);
        tokio::time::sleep(Duration::from_secs(20 * 60)).await;
        assert_eq!(model.started.load(Ordering::SeqCst), 1);
    }

    /// A warmer stopped while it waits for its next warm request sends none.
    #[tokio::test(start_paused = true)]
    async fn a_waiting_warmer_stops_at_once() {
        let (shared, _turn, recorder, model) = warming_turn();
        send_main(&shared, &recorder).await;
        shared.warmer.stop();
        tokio::time::sleep(Duration::from_secs(20 * 60)).await;
        assert_eq!(model.warms.load(Ordering::SeqCst), 0);
    }

    /// Only a turn the reader started ends an idle period as evidence of when the reader comes back; one crab starts itself leaves the period going, and the one after the reader's counts the whole of it.
    #[tokio::test(start_paused = true)]
    async fn only_the_readers_turns_end_an_idle_period() {
        let warmer = Arc::new(Warmer::default());
        warmer.reader_spoke();
        drop(warmer.running());
        tokio::time::sleep(Duration::from_secs(6 * 60)).await;
        let crab = warmer.running();
        assert!(warmer.with(|state| state.gaps.is_empty()));
        tokio::time::sleep(Duration::from_secs(60)).await;
        drop(crab);
        let since = warmer.with(|state| state.idle_since).unwrap();
        assert_eq!(since.elapsed(), Duration::from_secs(7 * 60));
        tokio::time::sleep(Duration::from_secs(60)).await;
        warmer.reader_spoke();
        drop(warmer.running());
        assert_eq!(
            warmer.with(|state| state.gaps.clone()),
            vec![Duration::from_secs(8 * 60)]
        );
    }

    /// A model whose warm requests fail with the status it was given and which counts them.
    struct Refusing {
        /// The status line of the failure.
        status: &'static str,
        /// How many warm requests came.
        warms: AtomicUsize,
    }

    #[async_trait]
    impl ChatModel for Refusing {
        /// Answers with a prompt of 100,000 tokens.
        async fn complete(&self, _: Request<'_>, _: &mut dyn Sink) -> Result<Reply, ProviderError> {
            Ok(Reply {
                tokens: Some(Tokens {
                    cache_read: 100_000,
                    ..Tokens::default()
                }),
                ..Reply::default()
            })
        }

        /// Fails with the status.
        async fn warm(&self, _: Request<'_>) -> Result<Option<Tokens>, ProviderError> {
            self.warms.fetch_add(1, Ordering::SeqCst);
            Err(ProviderError::Status {
                status: self.status.into(),
                body: String::new(),
                retry_after: None,
            })
        }
    }

    /// Warm requests refused for good, as with a bad key or a request the provider will not take, are not tried again; ones refused for a rate limit or a failing server are, twice.
    #[tokio::test(start_paused = true)]
    async fn only_failures_that_may_pass_are_tried_again() {
        for (status, expected) in [
            ("400 Bad Request", 1),
            ("401 Unauthorized", 1),
            ("403 Forbidden", 1),
            ("429 Too Many Requests", 1 + RETRIES as usize),
            ("503 Service Unavailable", 1 + RETRIES as usize),
        ] {
            let shared = conversation();
            let model = Arc::new(Refusing {
                status,
                warms: AtomicUsize::new(0),
            });
            let recorder = recorder_of(
                &shared,
                model.clone(),
                "claude-sonnet-5-5",
                Whose::Subagent(subagent("1", "claude-sonnet-5-5")),
                Arc::new(Warmer::default()),
            );
            send(&recorder).await;
            tokio::time::sleep(Duration::from_secs(600)).await;
            assert_eq!(model.warms.load(Ordering::SeqCst), expected, "{status}");
        }
    }

    /// A conversation's jitter is the same each time, within its span, and differs between conversations, so subagents started together do not warm in the same instant.
    #[test]
    fn conversations_are_spread_apart() {
        let of = |id: &str| {
            jitter(
                &Whose::Subagent(subagent(id, "claude-sonnet-5-5")),
                "claude-sonnet-5-5",
                JITTER_SPAN,
            )
        };
        let spread: Vec<Duration> = (1..=10).map(|n| of(&n.to_string())).collect();
        assert!(spread.iter().all(|jitter| *jitter < JITTER_SPAN));
        assert_eq!(of("3"), of("3"));
        let mut distinct = spread.clone();
        distinct.sort();
        distinct.dedup();
        assert!(distinct.len() >= 6, "{spread:?}");
    }

    /// A budget counts what is charged inside its window, refuses what would pass the cap, and lets charges go as the window moves on.
    #[test]
    fn the_budget_caps_a_window() {
        let budget = Budget::new(1.0, Duration::from_secs(60 * 60));
        let now = Instant::now();
        let after = |minutes: u64| now + Duration::from_secs(minutes * 60);
        assert!(budget.admit(now, 0.6));
        assert!(!budget.admit(now, 0.6));
        assert!(budget.admit(after(30), 0.4));
        assert!(!budget.admit(after(30), 0.1));
        assert!(!budget.admit(after(61), 0.9));
        assert!(budget.admit(after(91), 0.9));
        budget.add(after(91), 0.1);
        assert!(!budget.admit(after(91), 0.01));
    }

    /// Conversations share one budget by default, and when it is spent their warm requests stop until the window has moved on.
    #[tokio::test(start_paused = true)]
    async fn warming_pauses_when_the_hourly_cap_is_spent() {
        let first = conversation();
        let second = conversation();
        assert!(Arc::ptr_eq(&first.warm_budget(), &second.warm_budget()));
        let shared = conversation();
        let price = omc_providers::pricing(Provider::Claude, "claude-sonnet-5-5").unwrap();
        let one = price.cost(
            &Tokens {
                cache_read: 100_000,
                ..Tokens::default()
            },
            Retention::Short,
        );
        shared.set_warm_budget(Arc::new(Budget::new(
            one * 2.5,
            Duration::from_secs(60 * 60),
        )));
        let model = counting();
        let recorder = recorder_of(
            &shared,
            model.clone(),
            "claude-sonnet-5-5",
            Whose::Subagent(subagent("1", "claude-sonnet-5-5")),
            Arc::new(Warmer::default()),
        );
        send(&recorder).await;
        tokio::time::sleep(Duration::from_secs(30 * 60)).await;
        assert_eq!(model.warms.load(Ordering::SeqCst), 2);
        tokio::time::sleep(Duration::from_secs(40 * 60)).await;
        send(&recorder).await;
        tokio::time::sleep(Duration::from_secs(280)).await;
        assert_eq!(model.warms.load(Ordering::SeqCst), 3);
    }
}
