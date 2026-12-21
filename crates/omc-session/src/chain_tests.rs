//! Tests that the wrappers a turn puts around its models let prices, cache state and reductions through.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use omc_agent::Subagent;
use omc_providers::{Message, Tokens};

use super::*;

/// A model that answers with a prompt of 100,000 tokens, says nothing of what it charges and counts the reductions it is told of.
#[derive(Default)]
struct Probe {
    /// How many reductions it was told of.
    reduced: AtomicUsize,
}

#[async_trait]
impl ChatModel for Probe {
    /// Answers with usage only.
    async fn complete(&self, _: Request<'_>, _: &mut dyn Sink) -> Result<Reply, ProviderError> {
        Ok(Reply {
            tokens: Some(Tokens {
                cache_read: 100_000,
                ..Tokens::default()
            }),
            ..Reply::default()
        })
    }

    /// Counts the reduction.
    fn reduced(&self) {
        self.reduced.fetch_add(1, Ordering::SeqCst);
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

/// A conversation on Claude Opus 5.5 that does not warm its cache.
fn conversation() -> Arc<Shared> {
    let (out, _events) = tokio::sync::mpsc::unbounded_channel();
    let shared = Shared::new(out);
    shared.open(
        Provider::Claude,
        Vec::new(),
        "claude-opus-5-5".into(),
        Mode::Yolo,
    );
    shared.set_warming(false);
    shared
}

/// A recorder of `whose` conversation over `inner`, asking the model `id` of Claude.
fn recording(
    shared: &Arc<Shared>,
    inner: Arc<dyn ChatModel>,
    id: &str,
    whose: Whose,
    warmer: Arc<crate::warmer::Warmer>,
) -> Arc<Recorder> {
    Arc::new(Recorder {
        inner,
        shared: shared.clone(),
        provider: Provider::Claude,
        model: id.into(),
        checkpoints: false,
        whose,
        warmer,
    })
}

/// Asks `model` once.
async fn ask(model: &dyn ChatModel) {
    let messages = [Message::User("hi".into())];
    let request = Request {
        system: "s",
        messages: &messages,
        tools: &[],
        effort: None,
    };
    model.complete(request, &mut Nowhere).await.unwrap();
}

/// The chains of the main agent, the plan model and a subagent, built as a turn builds them, hand the loop the catalogue prices of the model its next request goes to, say when its cache is cold and pass on that the history was reduced.
#[tokio::test(start_paused = true)]
async fn the_loops_models_pass_prices_cold_caches_and_reductions_through() {
    let shared = conversation();
    let opus = omc_providers::pricing(Provider::Claude, "claude-opus-5-5").unwrap();
    let sonnet = omc_providers::pricing(Provider::Claude, "claude-sonnet-5-5").unwrap();
    let main_probe = Arc::new(Probe::default());
    let plan_probe = Arc::new(Probe::default());
    let timed: Arc<dyn ChatModel> = Arc::new(Timed {
        inner: main_probe.clone(),
        until: std::time::Instant::now() + Duration::from_secs(3600),
    });
    let main = recording(
        &shared,
        metered(timed, &shared, Provider::Claude, "claude-opus-5-5", true),
        "claude-opus-5-5",
        Whose::Main,
        shared.warmer.clone(),
    );
    let plan = recording(
        &shared,
        Arc::new(Metered {
            inner: metered(
                plan_probe.clone(),
                &shared,
                Provider::Claude,
                "claude-sonnet-5-5",
                false,
            ),
            shared: shared.clone(),
        }),
        "claude-sonnet-5-5",
        Whose::Plan,
        shared.warmer.clone(),
    );
    let planning = Arc::new(AtomicBool::new(false));
    let switch = Switch {
        main: main.clone(),
        plan: plan.clone(),
        effort: None,
        planning: {
            let planning = planning.clone();
            Arc::new(move || planning.load(Ordering::SeqCst))
        },
    };
    assert_eq!(main.pricing().map(|(prices, _)| prices), Some(opus));
    assert_eq!(switch.pricing().map(|(prices, _)| prices), Some(opus));
    planning.store(true, Ordering::SeqCst);
    assert_eq!(switch.pricing().map(|(prices, _)| prices), Some(sonnet));
    planning.store(false, Ordering::SeqCst);

    assert!(!switch.cache_cold());
    ask(&switch).await;
    assert!(!switch.cache_cold());
    tokio::time::sleep(Duration::from_secs(400)).await;
    assert!(switch.cache_cold());
    assert!(main.cache_cold());

    switch.reduced();
    assert_eq!(main_probe.reduced.load(Ordering::SeqCst), 1);
    assert_eq!(plan_probe.reduced.load(Ordering::SeqCst), 1);

    let sub_probe = Arc::new(Probe::default());
    let watcher = Watcher {
        shared: shared.clone(),
        provider: Provider::Claude,
    };
    let sub = omc_agent::Watch::watch(
        &watcher,
        metered(
            sub_probe.clone(),
            &shared,
            Provider::Claude,
            "claude-sonnet-5-5",
            false,
        ),
        &Subagent {
            id: "1".into(),
            kind: "task".into(),
            model: "claude-sonnet-5-5".into(),
        },
    );
    assert_eq!(sub.pricing().map(|(prices, _)| prices), Some(sonnet));
    assert!(!sub.cache_cold());
    ask(sub.as_ref()).await;
    tokio::time::sleep(Duration::from_secs(400)).await;
    assert!(sub.cache_cold());
    sub.reduced();
    assert_eq!(sub_probe.reduced.load(Ordering::SeqCst), 1);
}
