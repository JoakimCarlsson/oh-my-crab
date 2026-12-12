//! The decision table that turns a request's rated needs into a plan, read from `policy.json`.
//!
//! Each level holds rules tried in order; the first whose bounds the scores meet is the plan. A rule names the pattern and the role of each model in it, and the last rule of a level holds no bounds, so every request finds one.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use super::Level;

/// The decision table, as shipped.
const POLICY: &str = include_str!("policy.json");

/// The lowest score a need is rated.
pub(crate) const LOWEST: u8 = 1;

/// The highest score a need is rated.
pub(crate) const HIGHEST: u8 = 5;

/// The most critics a rule may ask.
const MOST_CRITICS: usize = 2;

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
    /// A cheap model answers, a judge scores it, and the conversation's model repairs a low score.
    Cascade,
    /// A model answers, critics look for blocking issues, and it revises once when they find some.
    Critique,
}

impl Pattern {
    /// The name the client is told.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Pattern::Single => "single",
            Pattern::Cascade => "cascade",
            Pattern::Critique => "critique",
        }
    }
}

/// A part a model plays, resolved through the slots.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Role {
    /// The conversation's own model.
    Root,
    /// The `routine` slot's model, else the conversation's.
    Cheap,
    /// The `review` slot's model, else the conversation's, scoring a draft.
    Judge,
    /// The `review` slot's model, else the conversation's, looking for issues in a draft.
    Critic,
}

/// One rule of a level: the bounds the scores must meet, and the plan it makes.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rule {
    /// The lowest score each named need must have.
    #[serde(default)]
    pub(crate) at_least: BTreeMap<Need, u8>,
    /// The highest score each named need may have.
    #[serde(default)]
    pub(crate) at_most: BTreeMap<Need, u8>,
    /// How the models work together.
    pub(crate) pattern: Pattern,
    /// The model that answers first, or alone.
    pub(crate) drafter: Role,
    /// The model that scores the draft of a cascade.
    #[serde(default)]
    pub(crate) judge: Option<Role>,
    /// The model that repairs a cascade's draft scored low.
    #[serde(default)]
    pub(crate) repairer: Option<Role>,
    /// The models that look for issues in a critique's draft.
    #[serde(default)]
    pub(crate) critics: Vec<Role>,
}

impl Rule {
    /// The plan made when nothing else can be: the conversation's own model alone.
    pub(crate) fn single_root() -> Self {
        Self {
            at_least: BTreeMap::new(),
            at_most: BTreeMap::new(),
            pattern: Pattern::Single,
            drafter: Role::Root,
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

    /// Checks that the rule's bounds are scores and its roles fit its pattern.
    ///
    /// # Errors
    ///
    /// Says what is wrong with the rule.
    fn validate(&self) -> Result<(), String> {
        let bounds = self.at_least.values().chain(self.at_most.values());
        if let Some(bad) = bounds
            .into_iter()
            .find(|score| !(LOWEST..=HIGHEST).contains(*score))
        {
            return Err(format!(
                "the bound {bad} is not a score from {LOWEST} to {HIGHEST}"
            ));
        }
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
            Pattern::Critique if reviewed => {
                Err("a critique rule names no judge or repairer".to_owned())
            }
            Pattern::Critique if !(1..=MOST_CRITICS).contains(&self.critics.len()) => Err(format!(
                "a critique rule names from 1 to {MOST_CRITICS} critics"
            )),
            _ => Ok(()),
        }
    }
}

/// The table of every level but off.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Policy {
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
    /// Says why `text` is not a valid table: it does not parse, or a level has no rules, a rule is invalid, or a level's last rule has bounds.
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let policy: Policy = serde_json::from_str(text).map_err(|error| error.to_string())?;
        for (name, rules) in [
            ("standard", &policy.standard),
            ("high", &policy.high),
            ("max", &policy.max),
        ] {
            let last = rules
                .last()
                .ok_or_else(|| format!("the level {name} has no rules"))?;
            if !last.unbounded() {
                return Err(format!("the last rule of the level {name} has bounds"));
            }
            for (at, rule) in rules.iter().enumerate() {
                rule.validate()
                    .map_err(|reason| format!("rule {} of the level {name}: {reason}", at + 1))?;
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
}

/// The shipped table, read once; an error when it is not valid, which a test rules out.
pub(crate) fn shipped() -> Result<&'static Policy, &'static str> {
    static READ: OnceLock<Result<Policy, String>> = OnceLock::new();
    READ.get_or_init(|| Policy::parse(POLICY))
        .as_ref()
        .map_err(String::as_str)
}

/// How much a request needs of each [`Need`], as the planner rated it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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
}
