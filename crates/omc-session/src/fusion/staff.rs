//! Staffing a plan: turning each role's tier into a model of the provider's pool, a model the reader pinned to the role's slot, or the conversation's own, with the effort it thinks at; and falling back to one healthy model when a role finds none.

use std::collections::{HashMap, HashSet};

use omc_providers::{Effort, Provider};

use super::policy::{Part, Pattern, Rule};
use crate::recommended::{PoolModel, Tier, split};
use crate::settings::default_effort;

/// The id the client is told for a plan that fell back to one model because a model it named was not healthy.
pub(crate) const DEGRADED_RULE: &str = "health.single";

/// A model a role resolved to.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Seat {
    /// The provider that serves it.
    pub(crate) provider: Provider,
    /// Its id with that provider.
    pub(crate) id: String,
    /// The name the client is told: the id, after the provider's id and a `/` when another provider than the conversation's serves it.
    pub(crate) name: String,
    /// Who makes it, such as `anthropic` or `openai`.
    pub(crate) family: String,
    /// How capable it is.
    pub(crate) tier: Tier,
    /// What it costs against the other models of the pool.
    pub(crate) cost: u32,
    /// The effort it thinks at in its role; nothing when it takes none, or for the conversation's own model when the conversation sets none.
    pub(crate) effort: Option<Effort>,
}

impl Seat {
    /// The model served by `provider` as `id`, named against the conversation's provider `own`, described by its entry of `pool` when it has one, else guessed from its id as a frontier model.
    pub(crate) fn new(provider: Provider, id: String, own: Provider, pool: &[PoolModel]) -> Self {
        let name = if provider == own {
            id.clone()
        } else {
            format!("{}/{id}", provider.def().id)
        };
        let entry = pool.iter().find(|entry| {
            split(&entry.model).is_some_and(|(owner, model)| {
                owner == provider.def().id && model.eq_ignore_ascii_case(&id)
            })
        });
        let (family, tier, cost) = match entry {
            Some(entry) => (entry.family.clone(), entry.tier, entry.cost),
            None => (family_of(provider, &id), Tier::Frontier, 1),
        };
        Self {
            provider,
            id,
            name,
            family,
            tier,
            cost,
            effort: None,
        }
    }

    /// Whether `other` is the same model, whatever effort either thinks at.
    pub(crate) fn same(&self, other: &Seat) -> bool {
        self.provider == other.provider && self.id == other.id
    }

    /// The seat thinking at `wanted` when its model takes it, else at the model's default; without `wanted`, at `kept` when it is given, else at the model's default.
    pub(crate) fn thinking(&self, wanted: Option<Effort>, kept: Option<Effort>) -> Seat {
        let efforts = omc_providers::efforts(self.provider, &self.id);
        let effort = match wanted {
            Some(wanted) if efforts.contains(&wanted) => Some(wanted),
            Some(_) => default_effort(&efforts),
            None => kept.or_else(|| default_effort(&efforts)),
        };
        Seat {
            effort,
            ..self.clone()
        }
    }
}

/// The family of the model `id` of `provider` guessed from its id: `anthropic` for Claude models, `openai` for GPT and o-series models, `google` for Gemini, else the provider's id.
pub(crate) fn family_of(provider: Provider, id: &str) -> String {
    let lower = id.to_ascii_lowercase();
    let reasoning_series =
        lower.starts_with('o') && lower[1..].starts_with(|c: char| c.is_ascii_digit());
    if lower.contains("claude") {
        "anthropic".to_owned()
    } else if lower.contains("gpt") || reasoning_series {
        "openai".to_owned()
    } else if lower.contains("gemini") {
        "google".to_owned()
    } else {
        provider.def().id.to_owned()
    }
}

/// Everything a plan is staffed from.
#[derive(Clone, Debug)]
pub(crate) struct Bench {
    /// The conversation's own model, thinking at the conversation's effort.
    pub(crate) root: Seat,
    /// The provider's pool, best first within each tier, the models that cannot be used left out.
    pub(crate) pool: Vec<Seat>,
    /// The model the reader set for the `routine` slot, which drafts in place of the pool's.
    pub(crate) routine: Option<Seat>,
    /// The model the reader set for the `review` slot, which judges and is the first critic in place of the pool's.
    pub(crate) review: Option<Seat>,
    /// The names of the models that cannot be used now or fail too often.
    pub(crate) sick: HashSet<String>,
    /// The recent error rate of each model that has one, by name.
    pub(crate) errors: HashMap<String, f64>,
}

/// A plan staffed with models.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Crew {
    /// The id of the rule the plan came from, or [`DEGRADED_RULE`].
    pub(crate) rule: String,
    /// How the models work together.
    pub(crate) pattern: Pattern,
    /// The model that answers first, or alone.
    pub(crate) drafter: Seat,
    /// The model that scores a cascade's draft.
    pub(crate) judge: Option<Seat>,
    /// The model that repairs a cascade's draft scored low.
    pub(crate) repairer: Option<Seat>,
    /// The models that look for issues in a critique's draft.
    pub(crate) critics: Vec<Seat>,
}

impl Bench {
    /// The conversation's own model.
    fn root(&self) -> &Seat {
        &self.root
    }

    /// Whether `seat` can be used and does not fail too often.
    pub(crate) fn healthy(&self, seat: &Seat) -> bool {
        !self.sick.contains(&seat.name)
    }

    /// The model that plays `part`: the conversation's own for the root, else `pin` when it is given and healthy, else the first healthy model of the pool of the part's tier; at the part's effort, the conversation's own keeping its effort when the part names none. Nothing when no healthy model fits.
    fn pick(&self, part: &Part, pin: Option<&Seat>) -> Option<Seat> {
        let root = self.root();
        let found = match part.tier.tier() {
            None => Some(root).filter(|root| self.healthy(root)),
            Some(tier) => pin.filter(|pin| self.healthy(pin)).or_else(|| {
                self.pool
                    .iter()
                    .find(|seat| seat.tier == tier && self.healthy(seat))
            }),
        }?;
        let kept = found.same(root).then_some(root.effort).flatten();
        Some(found.thinking(part.effort(), kept))
    }

    /// The critics of a draft by `drafter` for `parts`: the `review` slot's model first when the reader set one, then for each part the healthy model of the pool or the conversation's own that is not yet a critic, preferring a family other than the drafter's, then a tier nearest the part's, then the cheapest; the drafter only when no other model is healthy.
    fn critics(&self, parts: &[Part], drafter: &Seat) -> Vec<Seat> {
        let root = self.root();
        let mut chosen: Vec<Seat> = Vec::new();
        for part in parts {
            let taken =
                |seat: &Seat| seat.same(drafter) || chosen.iter().any(|kept| kept.same(seat));
            let pinned = self
                .review
                .as_ref()
                .filter(|pin| chosen.is_empty() && self.healthy(pin) && !taken(pin));
            let wanted = part.tier.tier().unwrap_or(root.tier);
            let found = pinned.or_else(|| {
                self.pool
                    .iter()
                    .chain(std::iter::once(root))
                    .filter(|seat| self.healthy(seat) && !taken(seat))
                    .min_by_key(|seat| {
                        (
                            seat.family == drafter.family,
                            (seat.tier as i32 - wanted as i32).abs(),
                            seat.cost,
                        )
                    })
            });
            if let Some(found) = found {
                let kept = found.same(root).then_some(root.effort).flatten();
                chosen.push(found.thinking(part.effort(), kept));
            }
        }
        if chosen.is_empty()
            && let Some(part) = parts.first()
        {
            chosen.push(drafter.thinking(part.effort(), drafter.effort));
        }
        chosen
    }

    /// The one model a plan falls back to: the conversation's own when it is healthy, else the healthy model of the highest tier with the lowest recent error rate, then the lowest cost; the conversation's own when none is healthy.
    pub(crate) fn ranked(&self) -> Seat {
        let root = self.root();
        if self.healthy(root) {
            return root.clone();
        }
        let rate = |seat: &Seat| self.errors.get(&seat.name).copied().unwrap_or(0.0);
        self.pool
            .iter()
            .chain(self.routine.iter())
            .chain(self.review.iter())
            .filter(|seat| self.healthy(seat))
            .min_by(|one, other| {
                other
                    .tier
                    .cmp(&one.tier)
                    .then(rate(one).total_cmp(&rate(other)))
                    .then(one.cost.cmp(&other.cost))
            })
            .map_or_else(|| root.clone(), |seat| seat.thinking(None, None))
    }

    /// `rule` staffed from the bench; one model alone, as [`Bench::ranked`] picks it, when a role the rule names finds no healthy model.
    pub(crate) fn staff(&self, rule: &Rule) -> Crew {
        let staffed = self.try_staff(rule);
        staffed.unwrap_or_else(|| Crew {
            rule: DEGRADED_RULE.to_owned(),
            pattern: Pattern::Single,
            drafter: self.ranked(),
            judge: None,
            repairer: None,
            critics: Vec::new(),
        })
    }

    /// `rule` staffed from the bench; nothing when a role it names finds no healthy model.
    fn try_staff(&self, rule: &Rule) -> Option<Crew> {
        let drafter = self.pick(&rule.drafter, self.routine.as_ref())?;
        let judge = match &rule.judge {
            Some(part) => Some(self.pick(part, self.review.as_ref())?),
            None => None,
        };
        let repairer = match &rule.repairer {
            Some(part) => Some(self.pick(part, None)?),
            None => None,
        };
        let critics = self.critics(&rule.critics, &drafter);
        if rule.pattern == Pattern::Critique && critics.is_empty() {
            return None;
        }
        Some(Crew {
            rule: rule.id.clone(),
            pattern: rule.pattern,
            drafter,
            judge,
            repairer,
            critics,
        })
    }
}
