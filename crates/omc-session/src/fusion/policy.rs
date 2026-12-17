//! The decision table that turns a request's rated needs into a plan, read from `policy.json` or from a file that overrides it.
//!
//! Each level holds rules tried in order; the first whose bounds the scores meet is the plan. A rule has a stable id, names the pattern, and for each role the tier of model that plays it, or the conversation's own model, and the effort it thinks at. The last rule of a level holds no bounds, so every request finds one: it is the level's default rule.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, OnceLock};

use omc_providers::Effort;

use super::Level;
use crate::recommended::Tier;

/// The decision table, as shipped.
const POLICY: &str = include_str!("policy.json");

/// The version of the table's format this build reads.
pub(crate) const VERSION: u32 = 1;

/// The lowest score a need is rated.
pub(crate) const LOWEST: u8 = 1;

/// The highest score a need is rated.
pub(crate) const HIGHEST: u8 = 5;

/// The id of the plan made when the planner cannot be asked or read.
pub(crate) const FALLBACK_RULE: &str = "fallback.root";

/// The id of the plan made when moving a long conversation whose cache is warm to a weaker model would cost more than staying: the model that drafted the last prompt, alone.
pub(crate) const HELD_RULE: &str = "cache.held";

/// What a request may need of a model, each rated from [`LOWEST`] to [`HIGHEST`].
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Need {
    /// Thinking a problem through: design, proofs, tradeoffs.
    Reasoning,
    /// Writing or changing code.
    CodeGeneration,
    /// Finding why something fails.
    Debugging,
    /// Working through many tool calls: searching, running, editing.
    ToolUse,
}

impl Need {
    /// Every need, in the order the planner is asked for them.
    pub(crate) const ALL: [Need; 4] = [
        Need::Reasoning,
        Need::CodeGeneration,
        Need::Debugging,
        Need::ToolUse,
    ];

    /// The key the need is written with in the planner's reply and the table.
    pub(crate) fn key(self) -> &'static str {
        match self {
            Need::Reasoning => "reasoning",
            Need::CodeGeneration => "code_generation",
            Need::Debugging => "debugging",
            Need::ToolUse => "tool_use",
        }
    }
}

/// How the models of a plan work together.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Pattern {
    /// One model answers.
    Single,
    /// A model answers, a judge scores it, and a repairer goes on when the score is low.
    Cascade,
    /// A model answers, critics look for blocking issues, and it revises once when they find some.
    Critique,
    /// A model answers, then a stronger one goes on in the same turn to check the work by running it and finish what is wrong or missing.
    Check,
}

impl Pattern {
    /// The name the client is told.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Pattern::Single => "single",
            Pattern::Cascade => "cascade",
            Pattern::Critique => "critique",
            Pattern::Check => "check",
        }
    }
}

/// Which model plays a role: the conversation's own, or one of a tier of the provider's pool.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Rank {
    /// The conversation's own model.
    Root,
    /// A small model of the pool.
    Small,
    /// A mid model of the pool.
    Mid,
    /// A frontier model of the pool.
    Frontier,
}

impl Rank {
    /// The pool tier the rank asks for; nothing for the conversation's own model.
    pub(crate) fn tier(self) -> Option<Tier> {
        match self {
            Rank::Root => None,
            Rank::Small => Some(Tier::Small),
            Rank::Mid => Some(Tier::Mid),
            Rank::Frontier => Some(Tier::Frontier),
        }
    }
}

/// One role of a plan: the model that plays it and how hard it thinks.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Part {
    /// The model that plays it.
    pub(crate) tier: Rank,
    /// The effort it thinks at, by its word; nothing keeps the conversation's for its own model and the model's default for another.
    #[serde(default)]
    pub(crate) effort: Option<String>,
}

impl Part {
    /// The role played by `tier`, thinking at `effort` when one is given.
    pub(crate) fn new(tier: Rank, effort: Option<Effort>) -> Self {
        Self {
            tier,
            effort: effort.map(|effort| effort.as_str().to_owned()),
        }
    }

    /// The effort the role thinks at; nothing when the rule names none or a word that is no effort, which validation rules out.
    pub(crate) fn effort(&self) -> Option<Effort> {
        self.effort.as_deref().and_then(Effort::parse)
    }
}

/// One rule of a level: the bounds the scores must meet, and the plan it makes.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rule {
    /// The rule's stable id, which the client is told when it fires, such as `high.codegen-cascade`.
    pub(crate) id: String,
    /// The lowest score each named need must have.
    #[serde(default)]
    pub(crate) at_least: BTreeMap<Need, u8>,
    /// The highest score each named need may have.
    #[serde(default)]
    pub(crate) at_most: BTreeMap<Need, u8>,
    /// How the models work together.
    pub(crate) pattern: Pattern,
    /// The model that answers first, or alone.
    pub(crate) drafter: Part,
    /// The model that scores the draft of a cascade.
    #[serde(default)]
    pub(crate) judge: Option<Part>,
    /// The model that repairs a cascade's draft scored low.
    #[serde(default)]
    pub(crate) repairer: Option<Part>,
    /// The models that look for issues in a critique's draft.
    #[serde(default)]
    pub(crate) critics: Vec<Part>,
}

impl Rule {
    /// The plan made when nothing else can be: the conversation's own model alone, at its own effort, labelled `id`.
    pub(crate) fn single_root(id: &str) -> Self {
        Self::single(id, Part::new(Rank::Root, None))
    }

    /// The plan of one model alone: `drafter` answers, labelled `id`.
    pub(crate) fn single(id: &str, drafter: Part) -> Self {
        Self {
            id: id.to_owned(),
            at_least: BTreeMap::new(),
            at_most: BTreeMap::new(),
            pattern: Pattern::Single,
            drafter,
            judge: None,
            repairer: None,
            critics: Vec::new(),
        }
    }

    /// Whether `scores` meet the rule's bounds.
    fn admits(&self, scores: &Scores) -> bool {
        self.at_least
            .iter()
            .all(|(need, least)| scores.of(*need) >= *least)
            && self
                .at_most
                .iter()
                .all(|(need, most)| scores.of(*need) <= *most)
    }

    /// Whether the rule has no bounds, so it admits every request.
    fn unbounded(&self) -> bool {
        self.at_least.is_empty() && self.at_most.is_empty()
    }

    /// Every role the rule names.
    fn parts(&self) -> impl Iterator<Item = &Part> {
        std::iter::once(&self.drafter)
            .chain(self.judge.iter())
            .chain(self.repairer.iter())
            .chain(self.critics.iter())
    }

    /// Checks that the rule has an id, its bounds are scores, its efforts are efforts, and its roles fit its pattern and `level`.
    ///
    /// # Errors
    ///
    /// Says what is wrong with the rule.
    fn validate(&self, level: Level) -> Result<(), String> {
        if self.id.trim().is_empty() {
            return Err("the rule has no id".to_owned());
        }
        let bounds = self.at_least.values().chain(self.at_most.values());
        if let Some(bad) = bounds
            .into_iter()
            .find(|score| !(LOWEST..=HIGHEST).contains(*score))
        {
            return Err(format!(
                "the bound {bad} is not a score from {LOWEST} to {HIGHEST}"
            ));
        }
        if let Some(bad) = self
            .parts()
            .filter_map(|part| part.effort.as_deref())
            .find(|word| Effort::parse(word).is_none())
        {
            return Err(format!("{bad} is not an effort"));
        }
        if level == Level::Standard && !matches!(self.pattern, Pattern::Single | Pattern::Check) {
            return Err("a standard rule runs single or check".to_owned());
        }
        let most = most_critics(level);
        let reviewed = self.judge.is_some() || self.repairer.is_some();
        match self.pattern {
            Pattern::Single if reviewed || !self.critics.is_empty() => {
                Err("a single rule names no judge, repairer or critics".to_owned())
            }
            Pattern::Cascade if self.judge.is_none() || self.repairer.is_none() => {
                Err("a cascade rule names a judge and a repairer".to_owned())
            }
            Pattern::Cascade if !self.critics.is_empty() => {
                Err("a cascade rule names no critics".to_owned())
            }
            Pattern::Check if self.judge.is_some() || !self.critics.is_empty() => {
                Err("a check rule names no judge or critics".to_owned())
            }
            Pattern::Check if self.repairer.is_none() => {
                Err("a check rule names a repairer".to_owned())
            }
            Pattern::Critique if reviewed => {
                Err("a critique rule names no judge or repairer".to_owned())
            }
            Pattern::Critique if !(1..=most).contains(&self.critics.len()) => Err(format!(
                "a critique rule of this level names from 1 to {most} critics"
            )),
            _ => Ok(()),
        }
    }
}

/// The most critics a rule of `level` may ask.
fn most_critics(level: Level) -> usize {
    match level {
        Level::Off | Level::Standard => 0,
        Level::High => 2,
        Level::Max => 3,
    }
}

/// The table of every level but off.
#[derive(Debug, Eq, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Policy {
    /// The version of the format the table is written in; only [`VERSION`] is read.
    pub(crate) version: u32,
    /// The rules of [`Level::Standard`].
    standard: Vec<Rule>,
    /// The rules of [`Level::High`].
    high: Vec<Rule>,
    /// The rules of [`Level::Max`].
    max: Vec<Rule>,
}

impl Policy {
    /// The table `text` holds, checked.
    ///
    /// # Errors
    ///
    /// Says why `text` is not a valid table: it does not parse or names an unknown role, tier, need or field, its version is not [`VERSION`], a level has no rules or no default rule last, two rules share an id, or a rule is invalid.
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let policy: Policy = serde_json::from_str(text).map_err(|error| error.to_string())?;
        if policy.version != VERSION {
            return Err(format!(
                "version {} is not the version {VERSION} this build reads",
                policy.version
            ));
        }
        let mut ids = BTreeSet::new();
        for level in [Level::Standard, Level::High, Level::Max] {
            let name = level.value();
            let rules = policy.rules(level);
            let last = rules
                .last()
                .ok_or_else(|| format!("the level {name} has no rules"))?;
            if !last.unbounded() {
                return Err(format!(
                    "the level {name} has no default rule: its last rule has bounds"
                ));
            }
            for (at, rule) in rules.iter().enumerate() {
                rule.validate(level)
                    .map_err(|reason| format!("rule {} of the level {name}: {reason}", at + 1))?;
                if !ids.insert(rule.id.as_str()) {
                    return Err(format!("the rule id {} is used twice", rule.id));
                }
            }
        }
        Ok(policy)
    }

    /// The rules of `level`; none for off.
    fn rules(&self, level: Level) -> &[Rule] {
        match level {
            Level::Off => &[],
            Level::Standard => &self.standard,
            Level::High => &self.high,
            Level::Max => &self.max,
        }
    }

    /// The first rule of `level` that `scores` meet; nothing for off.
    pub(crate) fn choose(&self, level: Level, scores: &Scores) -> Option<&Rule> {
        self.rules(level).iter().find(|rule| rule.admits(scores))
    }

    /// The rule of `level` whose id is `id`; nothing when the table has none.
    pub(crate) fn rule(&self, level: Level, id: &str) -> Option<&Rule> {
        self.rules(level).iter().find(|rule| rule.id == id)
    }
}

/// The shipped table, read once; an error when it is not valid, which a test rules out.
pub(crate) fn shipped() -> Result<Arc<Policy>, String> {
    static READ: OnceLock<Result<Arc<Policy>, String>> = OnceLock::new();
    READ.get_or_init(|| Policy::parse(POLICY).map(Arc::new))
        .clone()
}

/// The table a conversation plans with: the first of `files`, most specific first, that exists and is valid, else the shipped one, with a warning for each file that exists and is not valid.
pub(crate) fn chosen(files: &[&Path]) -> (Result<Arc<Policy>, String>, Vec<String>) {
    let mut warnings = Vec::new();
    for path in files {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                warnings.push(format!(
                    "the fusion policy {} cannot be read, so it is ignored: {error}",
                    path.display()
                ));
                continue;
            }
        };
        match Policy::parse(&text) {
            Ok(policy) => return (Ok(Arc::new(policy)), warnings),
            Err(reason) => warnings.push(format!(
                "the fusion policy {} is not valid, so it is ignored: {reason}",
                path.display()
            )),
        }
    }
    (shipped(), warnings)
}

/// How much a request needs of each [`Need`], as the planner rated it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub(crate) struct Scores {
    /// The score of [`Need::Reasoning`].
    pub(crate) reasoning: u8,
    /// The score of [`Need::CodeGeneration`].
    pub(crate) code_generation: u8,
    /// The score of [`Need::Debugging`].
    pub(crate) debugging: u8,
    /// The score of [`Need::ToolUse`].
    pub(crate) tool_use: u8,
}

impl Scores {
    /// The score of `need`.
    pub(crate) fn of(&self, need: Need) -> u8 {
        match need {
            Need::Reasoning => self.reasoning,
            Need::CodeGeneration => self.code_generation,
            Need::Debugging => self.debugging,
            Need::ToolUse => self.tool_use,
        }
    }

    /// The most any need's score rose from `other` to these; zero when none rose.
    pub(crate) fn rose(&self, other: &Scores) -> u8 {
        Need::ALL
            .into_iter()
            .map(|need| self.of(need).saturating_sub(other.of(need)))
            .max()
            .unwrap_or(0)
    }
}
