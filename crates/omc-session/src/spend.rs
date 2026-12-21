//! What the conversation costs: every model request is priced as it is answered, added up for each model, saved with the conversation and told to the client.
//!
//! The requests of the main loop, of the plan model, of subagents, of summaries and of cache warming all count. A model whose prices are not known is counted in tokens only. Prices are the list prices [`omc_providers::pricing`] gives, so a conversation paid for by a subscription is shown what it would have cost at them.
//!
//! A cache miss is a request of the main loop that reads from the prompt cache less of the conversation than the request before it sent, as happens when the entry expired while the conversation waited, or when a compaction rewrote the conversation. What the part that was not read cost beyond reading it is kept as what the miss cost.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use omc_providers::{
    ChatModel, Pricing, Provider, ProviderError, Reply, Request, Retention, Sink, Tokens,
};
use omc_wire::{Event, ModelSpend, Spent, micros};

use crate::shared::Shared;

/// The key what the conversation cost is saved under with it.
pub(crate) const SPENT_FACT: &str = "spent";

/// How many tokens of the conversation a request may leave unread from the cache before it counts as a miss: the end of a prompt that lies behind the last cached block, and the steps in which a provider that caches by itself counts, are not misses.
const MISS_SLACK: u64 = 2048;

/// How many tokens a price is for.
const PER_MILLION: f64 = 1_000_000.0;

/// What the requests sent to one model cost.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Account {
    /// The model, as the client is told it.
    model: String,
    /// How many requests it answered.
    requests: u64,
    /// The tokens they were billed for.
    tokens: Tokens,
    /// Whether the model's prices are known, so that `dollars` says what it cost.
    priced: bool,
    /// What they cost, in US dollars.
    dollars: f64,
    /// How much of that was paid for cache misses, in US dollars.
    missed: f64,
}

impl Account {
    /// The account as the client is told it, with dollars as whole millionths.
    fn told(&self) -> ModelSpend {
        ModelSpend {
            model: self.model.clone(),
            requests: self.requests,
            input: self.tokens.input,
            output: self.tokens.output,
            cache_read: self.tokens.cache_read,
            cache_write: self.tokens.cache_write,
            cost: self.priced.then(|| micros(self.dollars)),
            missed: micros(self.missed),
        }
    }
}

/// The last request of the main loop: what the next one is expected to read from the cache.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Lane {
    /// The model it went to.
    model: String,
    /// How many tokens its prompt held.
    prompt: u64,
}

/// Everything that is kept of what the conversation cost, as it is saved with it.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Books {
    /// What each model cost, in the order they were first asked.
    accounts: Vec<Account>,
    /// The last request of the main loop, when there was one.
    lane: Option<Lane>,
}

impl Books {
    /// The books `saved` with a conversation, or empty ones when none were or they cannot be read.
    fn read(saved: Option<serde_json::Value>) -> Self {
        saved
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default()
    }

    /// The books as the client is told them.
    fn told(&self) -> Spent {
        Spent {
            models: self.accounts.iter().map(Account::told).collect(),
        }
    }

    /// The books as the client is told them, when they hold something.
    fn told_if_any(&self) -> Option<Spent> {
        (!self.accounts.is_empty()).then(|| self.told())
    }
}

/// What the books `saved` with a conversation say it cost, as a client is told it; nothing when it cost nothing.
pub(crate) fn told(saved: Option<serde_json::Value>) -> Option<Spent> {
    Books::read(saved).told_if_any()
}

/// One answered request to add to the books.
pub(crate) struct Bill<'a> {
    /// The model that answered, as the client is told it.
    pub(crate) model: &'a str,
    /// The tokens it was billed for.
    pub(crate) tokens: Tokens,
    /// What the model charges, when that is known.
    pub(crate) pricing: Option<Pricing>,
    /// How long the cache entries the request wrote live.
    pub(crate) retention: Retention,
    /// Whether it is a request of the main loop, whose prompt the next such request is expected to read from the cache.
    pub(crate) main: bool,
}

/// What the part of a prompt that an earlier request of `earlier` tokens had cached, and the request billed `tokens` did not read from the cache, cost beyond reading it, in US dollars at `pricing` for entries that live as `retention` says; nothing when all but [`MISS_SLACK`] tokens of it were read.
fn miss_cost(pricing: &Pricing, retention: Retention, earlier: u64, tokens: &Tokens) -> f64 {
    let unread = earlier
        .min(tokens.context())
        .saturating_sub(tokens.cache_read);
    if unread <= MISS_SLACK {
        return 0.0;
    }
    let written = unread.min(tokens.cache_write);
    let beyond =
        |count: u64, price: f64| count as f64 * (price - pricing.cache_read).max(0.0) / PER_MILLION;
    beyond(written, pricing.cache_write_for(retention)) + beyond(unread - written, pricing.input)
}

/// What the conversation cost so far.
#[derive(Default)]
pub(crate) struct Ledger {
    /// The books.
    books: Mutex<Books>,
}

impl Ledger {
    /// Runs `with` on the books.
    fn with<T>(&self, with: impl FnOnce(&mut Books) -> T) -> T {
        let mut books = self.books.lock().unwrap_or_else(|held| held.into_inner());
        with(&mut books)
    }

    /// Starts from the books `saved` with a conversation, or from nothing when none were or they cannot be read, and returns what the client is told when they hold something.
    pub(crate) fn restore(&self, saved: Option<serde_json::Value>) -> Option<Spent> {
        let books = Books::read(saved);
        self.with(|held| {
            *held = books;
            held.told_if_any()
        })
    }

    /// What the conversation cost so far, as the client is told it; nothing when it cost nothing.
    pub(crate) fn told(&self) -> Option<Spent> {
        self.with(|books| books.told_if_any())
    }

    /// Adds `bill` to the books and returns them as the client is told them and as they are saved.
    fn charge(&self, bill: &Bill<'_>) -> (Spent, serde_json::Value) {
        self.with(|books| {
            let earlier = books
                .lane
                .as_ref()
                .filter(|lane| bill.main && lane.model == bill.model)
                .map(|lane| lane.prompt);
            if bill.main {
                books.lane = Some(Lane {
                    model: bill.model.to_owned(),
                    prompt: bill.tokens.context(),
                });
            }
            let at = books
                .accounts
                .iter()
                .position(|account| account.model == bill.model)
                .unwrap_or_else(|| {
                    books.accounts.push(Account {
                        model: bill.model.to_owned(),
                        ..Account::default()
                    });
                    books.accounts.len() - 1
                });
            let account = &mut books.accounts[at];
            account.requests += 1;
            account.tokens.input += bill.tokens.input;
            account.tokens.output += bill.tokens.output;
            account.tokens.cache_read += bill.tokens.cache_read;
            account.tokens.cache_write += bill.tokens.cache_write;
            if let Some(pricing) = &bill.pricing {
                account.priced = true;
                account.dollars += pricing.cost(&bill.tokens, bill.retention);
                if let Some(earlier) = earlier {
                    account.missed += miss_cost(pricing, bill.retention, earlier, &bill.tokens);
                }
            }
            (
                books.told(),
                serde_json::to_value(&*books).unwrap_or_default(),
            )
        })
    }
}

impl Shared {
    /// Adds the answered request `bill` to what the conversation cost, saves that with the conversation and tells the client.
    pub(crate) fn charge(&self, bill: &Bill<'_>) {
        let (spent, saved) = self.ledger.charge(bill);
        self.save_fact(SPENT_FACT, &saved);
        self.say(Event::Spent(spent));
    }
}

/// A model whose requests are counted toward what the conversation cost: it passes every request on to the model it wraps and charges what the answer was billed.
pub(crate) struct Priced {
    /// The model requests go to.
    inner: Arc<dyn ChatModel>,
    /// The conversation that pays.
    shared: Arc<Shared>,
    /// The model, as the client is told it.
    name: String,
    /// What the model charges, when that is known.
    pricing: Option<Pricing>,
    /// How long the cache entries its requests write live.
    retention: Retention,
    /// Whether its cached requests are those of the main loop.
    main: bool,
    /// The provider that serves it.
    provider: Provider,
    /// The model's id as its provider knows it.
    id: String,
}

impl Priced {
    /// Counts the requests `inner` answers as the model `id` of `provider` toward what the conversation `shared` cost; `main` says the requests that write to the cache are those of the main loop, which are watched for cache misses.
    ///
    /// A model of another provider than the conversation's is named `provider/id` and writes cache entries with the default lifetime, as the conversation's setting applies to its own provider only.
    pub(crate) fn of(
        inner: Arc<dyn ChatModel>,
        shared: Arc<Shared>,
        provider: Provider,
        id: &str,
        main: bool,
    ) -> Self {
        let same = shared.model().is_none_or(|(held, _)| held == provider);
        Self {
            inner,
            name: if same {
                id.to_owned()
            } else {
                format!("{}/{id}", provider.def().id)
            },
            pricing: omc_providers::pricing(provider, id),
            retention: if same {
                shared.retention()
            } else {
                Retention::default()
            },
            shared,
            main,
            provider,
            id: id.to_owned(),
        }
    }

    /// Says whose conversation the request being traced belongs to: the subagent's id and kind for a request made for one, as the spans of a subagent's tool calls do, and, for a warm request, which conversation it keeps warm (`main`, `plan` or the subagent's id), why it is sent (`turn` while a turn runs, `idle` while the conversation waits for the reader) and which of the warm requests since that conversation's last real request it is.
    fn mark_whose(attributes: &mut serde_json::Map<String, serde_json::Value>) {
        let pinging = crate::warmer::pinging();
        let subagent = pinging
            .as_ref()
            .and_then(|pinging| pinging.whose.subagent().cloned())
            .or_else(omc_agent::acting_subagent);
        if let Some(subagent) = subagent {
            attributes.insert("crab.subagent.id".into(), subagent.id.into());
            attributes.insert("crab.subagent.kind".into(), subagent.kind.into());
        }
        if let Some(pinging) = pinging {
            attributes.insert(
                "crab.warm.conversation".into(),
                pinging.whose.label().into(),
            );
            attributes.insert("crab.warm.reason".into(), pinging.reason.into());
            attributes.insert("crab.warm.ping".into(), pinging.ping.into());
        }
    }

    /// Writes one request, sent at `start` for `purpose`, to the conversation's trace as a `chat`
    /// span: its model and provider, the tokens and cost it was billed, how it ended, what the
    /// model wrote, thought and asked to run in `reply`, or the error it failed with.
    fn traced<T>(
        &self,
        start: u64,
        purpose: &str,
        answered: &Result<T, ProviderError>,
        tokens: Option<Tokens>,
        reply: Option<&Reply>,
    ) {
        let stop = reply.map(|reply| reply.stop);
        let mut attributes = serde_json::Map::new();
        attributes.insert("gen_ai.operation.name".into(), "chat".into());
        attributes.insert("gen_ai.provider.name".into(), self.provider.def().id.into());
        attributes.insert("gen_ai.request.model".into(), self.id.clone().into());
        attributes.insert("crab.request.purpose".into(), purpose.into());
        Self::mark_whose(&mut attributes);
        if let Some(tokens) = tokens {
            attributes.insert("gen_ai.usage.input_tokens".into(), tokens.input.into());
            attributes.insert("gen_ai.usage.output_tokens".into(), tokens.output.into());
            attributes.insert(
                "crab.usage.cache_read_tokens".into(),
                tokens.cache_read.into(),
            );
            attributes.insert(
                "crab.usage.cache_write_tokens".into(),
                tokens.cache_write.into(),
            );
            if let Some(pricing) = &self.pricing {
                attributes.insert(
                    "crab.cost.usd".into(),
                    pricing.cost(&tokens, self.retention).into(),
                );
            }
        }
        if let Some(stop) = stop {
            let reason = if stop.is_finished() { "stop" } else { "length" };
            attributes.insert(
                "gen_ai.response.finish_reasons".into(),
                serde_json::json!([reason]),
            );
        }
        if let Some(reply) = reply {
            omc_trace::kept_text(&mut attributes, "crab.reply.text", &reply.text);
            omc_trace::kept_text(&mut attributes, "crab.reply.thinking", &reply.thinking);
            if !reply.tool_calls.is_empty() {
                attributes.insert(
                    "crab.reply.tool_calls".into(),
                    reply
                        .tool_calls
                        .iter()
                        .map(|call| call.name.clone())
                        .collect::<Vec<_>>()
                        .into(),
                );
            }
        }
        let error = answered.as_ref().err().map(ToString::to_string);
        self.shared.trace.record(
            &format!("chat {}", self.id),
            start,
            attributes,
            error.as_deref().map(|message| ("provider_error", message)),
        );
    }

    /// Charges the conversation for `tokens`, when the provider said what a request was billed, and the subagent run the request was made for, when it was made for one, at the same prices; `main` says it was a request of the main loop.
    fn charge(&self, tokens: Option<Tokens>, main: bool) {
        if let Some(tokens) = tokens {
            omc_agent::charge(
                &tokens,
                self.pricing
                    .as_ref()
                    .map(|pricing| pricing.cost(&tokens, self.retention)),
            );
            self.shared.charge(&Bill {
                model: &self.name,
                tokens,
                pricing: self.pricing,
                retention: self.retention,
                main,
            });
        }
    }
}

#[async_trait]
impl ChatModel for Priced {
    /// Sends `request`, measured as [`crate::measure::chat`] describes, charges what it cost and writes it to the trace.
    async fn complete(
        &self,
        request: Request<'_>,
        sink: &mut dyn Sink,
    ) -> Result<Reply, ProviderError> {
        let start = omc_trace::now_nanos();
        let answered =
            crate::measure::chat(self.provider, &self.id, self.inner.complete(request, sink)).await;
        let tokens = answered.as_ref().ok().and_then(|reply| reply.tokens);
        self.traced(start, "turn", &answered, tokens, answered.as_ref().ok());
        let reply = answered?;
        self.charge(reply.tokens, self.main);
        Ok(reply)
    }

    /// Sends `request` without writing to the cache, charges what it cost and writes it to the trace; it is no request of the main loop, since the next one does not read what it sent.
    async fn complete_uncached(
        &self,
        request: Request<'_>,
        sink: &mut dyn Sink,
    ) -> Result<Reply, ProviderError> {
        let start = omc_trace::now_nanos();
        let answered = self.inner.complete_uncached(request, sink).await;
        let tokens = answered.as_ref().ok().and_then(|reply| reply.tokens);
        self.traced(start, "aside", &answered, tokens, answered.as_ref().ok());
        let reply = answered?;
        self.charge(reply.tokens, false);
        Ok(reply)
    }

    /// Warms `request` with the wrapped model, charges what that cost and writes it to the trace.
    async fn warm(&self, request: Request<'_>) -> Result<Option<Tokens>, ProviderError> {
        let start = omc_trace::now_nanos();
        let answered = self.inner.warm(request).await;
        let tokens = answered.as_ref().ok().copied().flatten();
        self.traced(start, "warm", &answered, tokens, None);
        let tokens = answered?;
        self.charge(tokens, false);
        Ok(tokens)
    }

    /// What the model charges, when that is known, and how long its cache entries live: the catalogue's prices for the model, else what the wrapped model says.
    fn pricing(&self) -> Option<(Pricing, Retention)> {
        self.pricing
            .map(|pricing| (pricing, self.retention))
            .or_else(|| self.inner.pricing())
    }

    /// Tells the wrapped model that the history was reduced.
    fn reduced(&self) {
        self.inner.reduced();
    }

    /// Whether the wrapped model's prompt cache is cold.
    fn cache_cold(&self) -> bool {
        self.inner.cache_cold()
    }
}

/// Tests for adding up what a conversation cost.
#[cfg(test)]
mod tests {
    use super::*;

    /// Prices of five dollars for input, twenty-five for output and half a dollar for cache reads per million tokens, with cache writes a quarter more than input.
    fn prices() -> Pricing {
        Pricing {
            input: 5.0,
            output: 25.0,
            cache_read: 0.5,
            cache_write: 6.25,
            cache_write_long: 10.0,
        }
    }

    /// A bill for `tokens` answered by `model`, at [`prices`] when `priced`.
    fn bill(model: &str, tokens: Tokens, priced: bool, main: bool) -> Bill<'_> {
        Bill {
            model,
            tokens,
            pricing: priced.then(prices),
            retention: Retention::Short,
            main,
        }
    }

    /// A request names no subagent and no warming outside both; a warm request names the conversation it keeps warm, why and which one it is, and the subagent's id and kind when it is a subagent's.
    #[tokio::test]
    async fn requests_say_whose_they_are() {
        use crate::warmer::{PINGING, Pinging, REASON_IDLE, REASON_TURN, Whose};
        let attributes = |pinging: Option<Pinging>| async move {
            let mut attributes = serde_json::Map::new();
            match pinging {
                Some(pinging) => {
                    PINGING
                        .scope(pinging, async {
                            Priced::mark_whose(&mut attributes);
                        })
                        .await;
                }
                None => Priced::mark_whose(&mut attributes),
            }
            attributes
        };
        assert!(attributes(None).await.is_empty());
        let main = attributes(Some(Pinging {
            whose: Whose::Main,
            reason: REASON_IDLE,
            ping: 2,
        }))
        .await;
        assert_eq!(main["crab.warm.conversation"], "main");
        assert_eq!(main["crab.warm.reason"], "idle");
        assert_eq!(main["crab.warm.ping"], 2);
        assert!(!main.contains_key("crab.subagent.id"));
        let sub = attributes(Some(Pinging {
            whose: Whose::Subagent(omc_agent::Subagent {
                id: "3.1".into(),
                kind: "scout".into(),
                model: "m".into(),
            }),
            reason: REASON_TURN,
            ping: 1,
        }))
        .await;
        assert_eq!(sub["crab.warm.conversation"], "3.1");
        assert_eq!(sub["crab.subagent.id"], "3.1");
        assert_eq!(sub["crab.subagent.kind"], "scout");
        assert_eq!(sub["crab.warm.reason"], "turn");
    }

    /// Requests add up for each model in the order the models were first asked, and a model without prices is counted in tokens only.
    #[test]
    fn requests_add_up_for_each_model() {
        let ledger = Ledger::default();
        let tokens = Tokens {
            input: 1_000_000,
            output: 100_000,
            cache_read: 2_000_000,
            cache_write: 0,
        };
        ledger.charge(&bill("opus", tokens, true, false));
        ledger.charge(&bill("local", tokens, false, false));
        let (spent, _) = ledger.charge(&bill("opus", tokens, true, false));
        assert_eq!(spent.models.len(), 2);
        let opus = &spent.models[0];
        assert_eq!((opus.model.as_str(), opus.requests), ("opus", 2));
        assert_eq!(opus.cost, Some(17_000_000));
        assert_eq!(opus.cache_read, 4_000_000);
        assert_eq!(opus.missed, 0);
        let local = &spent.models[1];
        assert_eq!((local.cost, local.output), (None, 100_000));
        assert_eq!(spent.cost(), Some(17_000_000));
        assert!(spent.partial());
    }

    /// A request of the main loop that reads the earlier prompt from the cache misses nothing; one that writes it again is charged the difference to reading it as a miss, and requests off the main loop are not watched.
    #[test]
    fn a_prompt_written_again_is_a_cache_miss() {
        let ledger = Ledger::default();
        let first = Tokens {
            input: 10,
            output: 50,
            cache_read: 0,
            cache_write: 100_000,
        };
        let hit = Tokens {
            input: 10,
            output: 50,
            cache_read: 100_000,
            cache_write: 3_990,
        };
        let expired = Tokens {
            input: 10,
            output: 50,
            cache_read: 0,
            cache_write: 110_000,
        };
        ledger.charge(&bill("opus", first, true, true));
        let (spent, _) = ledger.charge(&bill("opus", hit, true, true));
        assert_eq!(spent.missed(), 0);
        let (spent, _) = ledger.charge(&bill("opus", expired, true, false));
        assert_eq!(spent.missed(), 0);
        let (spent, _) = ledger.charge(&bill("opus", expired, true, true));
        assert_eq!(spent.missed(), 598_000);
        let (spent, _) = ledger.charge(&bill("haiku", expired, true, true));
        assert_eq!(spent.models[1].missed, 0);
    }

    /// The books saved with a conversation are taken up again, cents and the last prompt included, and opening a conversation without any starts from nothing.
    #[test]
    fn the_books_survive_being_saved() {
        let ledger = Ledger::default();
        let tokens = Tokens {
            input: 3,
            output: 7,
            cache_read: 0,
            cache_write: 50_000,
        };
        let (spent, saved) = ledger.charge(&bill("opus", tokens, true, true));
        let reopened = Ledger::default();
        assert_eq!(reopened.restore(Some(saved)), Some(spent));
        let (again, _) = reopened.charge(&bill("opus", tokens, true, true));
        assert_eq!(again.models[0].requests, 2);
        assert!(again.missed() > 0);
        assert_eq!(reopened.restore(None), None);
        assert_eq!(reopened.restore(Some(serde_json::json!("nonsense"))), None);
    }

    /// A model that answers every request with `done`, billed a thousand input and a hundred output tokens.
    struct Billed;

    #[async_trait]
    impl ChatModel for Billed {
        /// Answers with a fixed text and what it was billed.
        async fn complete(
            &self,
            _request: Request<'_>,
            _sink: &mut dyn Sink,
        ) -> Result<Reply, ProviderError> {
            Ok(Reply {
                text: "done".to_owned(),
                tokens: Some(Tokens {
                    input: 1000,
                    output: 100,
                    ..Tokens::default()
                }),
                ..Reply::default()
            })
        }
    }

    /// A subagent's requests are counted once in what the conversation cost, at the same prices its result names, so metering a subagent adds nothing to the conversation's totals.
    #[tokio::test]
    async fn a_subagent_is_counted_once_in_the_conversation() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../build/tests/omc-session/spend-subagent");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (out, _events) = tokio::sync::mpsc::unbounded_channel();
        let shared = Shared::new(out);
        let model = "claude-opus-5-5";
        shared.open(
            Provider::Claude,
            vec![model.into()],
            model.into(),
            crate::settings::Mode::Yolo,
        );
        let priced: Arc<dyn ChatModel> = Arc::new(Priced::of(
            Arc::new(Billed),
            shared.clone(),
            Provider::Claude,
            model,
            false,
        ));
        let task = omc_agent::Task::new(omc_agent::TaskSettings {
            model: priced,
            models: omc_agent::Models::default(),
            registry: Arc::new(omc_tools::Registry::builtin(&dir).unwrap()),
            approvals: shared.approvals.clone(),
            events: Arc::new(|_| {}),
            agents: omc_context::builtin_agents(),
            effort: None,
            prompt: Arc::new(|_, _, _, _| "SUB".to_owned()),
            jobs: Arc::new(omc_tools::Jobs::new(|_| {})),
            isolation: None,
            hooks: None,
            nesting: omc_agent::Nesting::default(),
        });
        let done = omc_tools::Tool::call(&task, serde_json::json!({"task": "look"}))
            .await
            .unwrap();
        let spent = shared.ledger.told().unwrap();
        assert_eq!(spent.models.len(), 1);
        assert_eq!(spent.models[0].requests, 1);
        let cost = omc_providers::pricing(Provider::Claude, model)
            .unwrap()
            .cost(
                &Tokens {
                    input: 1000,
                    output: 100,
                    ..Tokens::default()
                },
                shared.retention(),
            );
        assert_eq!(spent.models[0].cost, Some(micros(cost)));
        assert!(
            done.text
                .ends_with(&format!("(Subagent cost: ${cost:.2}.)")),
            "{}",
            done.text
        );
    }
}
