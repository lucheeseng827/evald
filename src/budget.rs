//! Per-run judge budgets (ROADMAP 5.8): what one eval run's judge calls may spend.
//!
//! A run's [`Budget`] (`budget:` in eval.yaml, or `eval run --max-calls` / `--max-cost-usd`)
//! caps the judge calls it makes and what they cost. [`Spend`] holds the run to it: before each
//! call it holds the call's estimated cost, and lets the call through only if what the run has
//! spent, plus what its calls in flight hold, plus this call stays within the budget. When the
//! reply comes back, the call's hold is replaced by its price. A cached score is free, and
//! counts against nothing.
//!
//! The budget is the run's, across its resumes (`eval run --resume`): a resumed run starts from
//! what it spent before it stopped. A run that stopped at its budget therefore continues only
//! with a higher one.
//!
//! Costs come from evald's price table ([`crate::price`]), the one `evald cost` reads, so
//! a run's spend and its `evald.judge` spans' cost agree. A call is priced by the model the
//! server says answered, or else the model the judge asked for. Its reported token counts are
//! used, or its estimate when the server reported none. A budget with `max_cost_usd` is refused
//! before any call when a judge's model has no price ([`Spend::check_priced`]): a cap that
//! cannot be measured is not a cap.

use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::model::Tokens;
use crate::price::{Basis, PriceTable};

/// What one eval run's judge calls may spend. Each limit is optional; with neither, the run's
/// spend is only recorded.
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    /// The most judge calls the run may make, over every judge and across its resumes. A cached
    /// score is not a call; a call's retries are part of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_calls: Option<u64>,
    /// The most the run's judge calls may cost, in USD, priced by evald's price table. No call is
    /// sent whose estimated cost would take the run past it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_usd: Option<f64>,
}

impl Budget {
    /// `self`, with each limit `over` sets replacing this one's (`--max-calls` and
    /// `--max-cost-usd` over the config's `budget:`).
    pub fn overridden_by(self, over: Budget) -> Budget {
        Budget {
            max_calls: over.max_calls.or(self.max_calls),
            max_cost_usd: over.max_cost_usd.or(self.max_cost_usd),
        }
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if let Some(usd) = self.max_cost_usd {
            anyhow::ensure!(
                usd.is_finite() && usd >= 0.0,
                "budget: max_cost_usd must be a finite amount >= 0 (got {usd})"
            );
        }
        Ok(())
    }

    pub fn is_unlimited(&self) -> bool {
        self.max_calls.is_none() && self.max_cost_usd.is_none()
    }
}

impl std::fmt::Display for Budget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.max_calls, self.max_cost_usd) {
            (None, None) => write!(f, "no limit"),
            (Some(n), None) => write!(f, "max_calls {n}"),
            (None, Some(usd)) => write!(f, "max_cost_usd ${usd:.4}"),
            (Some(n), Some(usd)) => write!(f, "max_calls {n}, max_cost_usd ${usd:.4}"),
        }
    }
}

/// What a run's judge calls have spent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize, Serialize)]
pub struct Spent {
    /// Calls sent, a failed one included.
    pub calls: u64,
    /// Their cost in USD, each priced from its reported token counts, or from its estimate when
    /// the server reported none. A failed call costs nothing here.
    pub cost_usd: f64,
    /// Calls whose model has no price in the table: their cost is not in `cost_usd`.
    #[serde(default)]
    pub unpriced_calls: u64,
}

/// Why a run's budget let no further call through.
#[derive(Debug, Clone, PartialEq)]
pub enum BudgetReached {
    Calls {
        max: u64,
    },
    Cost {
        max_usd: f64,
        /// Spent, plus what the calls in flight held.
        spent_usd: f64,
        /// The estimate of the call that was not sent.
        next_usd: f64,
    },
}

impl std::fmt::Display for BudgetReached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BudgetReached::Calls { max } => write!(f, "the budget's max_calls ({max}) is reached"),
            BudgetReached::Cost {
                max_usd,
                spent_usd,
                next_usd,
            } => write!(
                f,
                "the budget's max_cost_usd (${max_usd:.4}) would be passed: ${spent_usd:.4} is \
                 spent or held by calls in flight, and the next call is estimated at \
                 ${next_usd:.4}"
            ),
        }
    }
}

impl std::error::Error for BudgetReached {}

/// A run's [`Budget`] and what its calls have spent against it.
pub struct Spend {
    budget: Budget,
    table: Arc<PriceTable>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    spent: Spent,
    /// Calls let through whose replies are not yet priced, and what their estimates hold.
    held_calls: u64,
    held_usd: f64,
}

/// A call the budget let through: what it holds until it is settled.
#[derive(Debug)]
#[must_use = "a hold is given back with Spend::settle or Spend::failed"]
pub struct Hold {
    usd: f64,
}

impl Spend {
    /// A run held to `budget`, having spent `before` (a resumed run's earlier spend), priced by
    /// the process's price table.
    pub fn new(budget: Budget, before: Spent) -> Spend {
        Spend::priced_by(budget, before, crate::price::current())
    }

    pub fn priced_by(budget: Budget, before: Spent, table: Arc<PriceTable>) -> Spend {
        Spend {
            budget,
            table,
            state: Mutex::new(State {
                spent: before,
                ..State::default()
            }),
        }
    }

    pub fn budget(&self) -> Budget {
        self.budget
    }

    pub fn spent(&self) -> Spent {
        self.state.lock().expect("spend").spent
    }

    /// Refuse a `max_cost_usd` budget, before any call, when one of `models` has no price: the
    /// run could not tell when it reached the cap.
    pub fn check_priced<J: AsRef<str>, M: AsRef<str>>(
        &self,
        models: impl IntoIterator<Item = (J, M)>,
    ) -> anyhow::Result<()> {
        if self.budget.max_cost_usd.is_none() {
            return Ok(());
        }
        for (judge, model) in models {
            let (judge, model) = (judge.as_ref(), model.as_ref());
            anyhow::ensure!(
                self.table.lookup(model).is_some(),
                "budget: max_cost_usd cannot be checked: judge {judge:?}'s model {model:?} has no \
                 price in evald's price table (version {}). Give it one with --price-table, or \
                 bound the run with max_calls",
                self.table.version
            );
        }
        Ok(())
    }

    /// USD for one call of `input` and `output` tokens, by the first of `models` the table
    /// prices.
    pub fn price(&self, models: &[&str], input: u64, output: u64) -> Option<f64> {
        let price = models.iter().find_map(|m| self.table.lookup(m))?.1;
        let tokens = Tokens {
            prompt: Some(input),
            completion: Some(output),
            ..Tokens::default()
        };
        Some(crate::price::price_tokens(price, &tokens, Basis::default()))
    }

    /// Let one call of `model`, estimated at `estimate` (input, output) tokens, through, or say
    /// which limit it would pass.
    pub fn hold(&self, model: &str, estimate: (u64, u64)) -> Result<Hold, BudgetReached> {
        let usd = self.price(&[model], estimate.0, estimate.1).unwrap_or(0.0);
        let mut s = self.state.lock().expect("spend");
        if let Some(max) = self.budget.max_calls {
            if s.spent.calls + s.held_calls >= max {
                return Err(BudgetReached::Calls { max });
            }
        }
        if let Some(max_usd) = self.budget.max_cost_usd {
            let spent_usd = s.spent.cost_usd + s.held_usd;
            // A hair of slack for float sums: a call that lands the run exactly on the cap fits.
            if spent_usd + usd > max_usd + 1e-12 {
                return Err(BudgetReached::Cost {
                    max_usd,
                    spent_usd,
                    next_usd: usd,
                });
            }
        }
        s.held_calls += 1;
        s.held_usd += usd;
        Ok(Hold { usd })
    }

    /// A call that came back: its hold is replaced by its price, by the first of `models` the
    /// table knows (the model that answered, then the one asked for), from `usage` or else the
    /// call's `estimate`.
    pub fn settle(
        &self,
        hold: Hold,
        models: &[&str],
        usage: Option<(u64, u64)>,
        estimate: (u64, u64),
    ) {
        let (input, output) = usage.unwrap_or(estimate);
        let usd = self.price(models, input, output);
        let mut s = self.state.lock().expect("spend");
        s.release(&hold);
        s.spent.calls += 1;
        match usd {
            Some(usd) => s.spent.cost_usd += usd,
            None => s.spent.unpriced_calls += 1,
        }
    }

    /// A call that failed: it was sent, so it counts as a call, and no reply came back to price.
    pub fn failed(&self, hold: Hold) {
        let mut s = self.state.lock().expect("spend");
        s.release(&hold);
        s.spent.calls += 1;
    }
}

impl State {
    fn release(&mut self, hold: &Hold) {
        self.held_calls = self.held_calls.saturating_sub(1);
        self.held_usd = (self.held_usd - hold.usd).max(0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One model at $1 per 1M input tokens and $2 per 1M output tokens.
    fn table() -> Arc<PriceTable> {
        Arc::new(
            PriceTable::from_json(
                r#"{"judge-1": {"input_cost_per_token": 0.000001, "output_cost_per_token": 0.000002}}"#,
            )
            .unwrap(),
        )
    }

    fn spend(budget: Budget, before: Spent) -> Spend {
        Spend::priced_by(budget, before, table())
    }

    #[test]
    fn max_calls_counts_calls_in_flight_and_calls_made_before() {
        let s = spend(
            Budget {
                max_calls: Some(3),
                ..Budget::default()
            },
            Spent {
                calls: 1,
                ..Spent::default()
            },
        );
        let a = s.hold("judge-1", (10, 2)).unwrap();
        let b = s.hold("judge-1", (10, 2)).unwrap();
        // Two in flight and one made before: the third call of three.
        assert_eq!(
            s.hold("judge-1", (10, 2)).unwrap_err(),
            BudgetReached::Calls { max: 3 }
        );
        s.settle(a, &["judge-1"], Some((10, 2)), (10, 2));
        s.failed(b);
        assert_eq!(s.spent().calls, 3);
        assert!(s.hold("judge-1", (10, 2)).is_err());
    }

    #[test]
    fn max_cost_holds_each_estimate_and_settles_on_the_reported_usage() {
        let s = spend(
            Budget {
                max_cost_usd: Some(0.01),
                ..Budget::default()
            },
            Spent::default(),
        );
        // 4 000 input + 1 000 output tokens: $0.004 + $0.002 = $0.006.
        let a = s.hold("judge-1", (4_000, 1_000)).unwrap();
        // Another $0.006 would pass $0.01 with the first still in flight.
        match s.hold("judge-1", (4_000, 1_000)).unwrap_err() {
            BudgetReached::Cost {
                spent_usd,
                next_usd,
                ..
            } => {
                assert!((spent_usd - 0.006).abs() < 1e-9 && (next_usd - 0.006).abs() < 1e-9);
            }
            other => panic!("{other:?}"),
        }
        // The reply used fewer tokens than estimated: $0.001 + $0.0002.
        s.settle(a, &["judge-1"], Some((1_000, 100)), (4_000, 1_000));
        assert!((s.spent().cost_usd - 0.0012).abs() < 1e-12);
        // Now it fits; a call landing exactly on the cap fits too.
        let b = s.hold("judge-1", (4_000, 1_000)).unwrap();
        s.settle(b, &["judge-1"], None, (4_000, 1_000));
        assert!((s.spent().cost_usd - 0.0072).abs() < 1e-12);
        let c = s.hold("judge-1", (2_800, 0)).unwrap();
        s.failed(c);
        assert_eq!(s.spent().calls, 3);
    }

    #[test]
    fn a_resumed_run_starts_from_what_it_spent() {
        let s = spend(
            Budget {
                max_cost_usd: Some(1.0),
                ..Budget::default()
            },
            Spent {
                calls: 10,
                cost_usd: 0.999,
                unpriced_calls: 0,
            },
        );
        // $0.999 spent: a $0.002 call would pass $1, a $0.001 one lands on it.
        assert!(matches!(
            s.hold("judge-1", (2_000, 0)),
            Err(BudgetReached::Cost { .. })
        ));
        assert!(s.hold("judge-1", (1_000, 0)).is_ok());
    }

    #[test]
    fn an_unpriced_model_is_counted_apart_and_refused_a_cost_cap() {
        let s = spend(Budget::default(), Spent::default());
        let h = s.hold("my-local-llama", (100, 10)).unwrap();
        s.settle(h, &["my-local-llama"], Some((100, 10)), (100, 10));
        assert_eq!(
            s.spent(),
            Spent {
                calls: 1,
                cost_usd: 0.0,
                unpriced_calls: 1
            }
        );
        // The answering model has no price; the one asked for does.
        let h = s.hold("judge-1", (100, 10)).unwrap();
        s.settle(
            h,
            &["an-unknown-answerer", "judge-1"],
            Some((1_000_000, 0)),
            (0, 0),
        );
        assert!((s.spent().cost_usd - 1.0).abs() < 1e-12);

        assert!(s.check_priced([("tox", "my-local-llama")]).is_ok());
        let capped = spend(
            Budget {
                max_cost_usd: Some(5.0),
                ..Budget::default()
            },
            Spent::default(),
        );
        assert!(capped.check_priced([("tox", "judge-1")]).is_ok());
        let err = capped
            .check_priced([("tox", "judge-1"), ("faith", "my-local-llama")])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("\"faith\"") && err.contains("max_calls"),
            "{err}"
        );
    }

    #[test]
    fn a_budget_parses_overrides_and_validates() {
        let b: Budget = serde_yaml::from_str("max_calls: 50\nmax_cost_usd: 2.5\n").unwrap();
        assert_eq!(b.to_string(), "max_calls 50, max_cost_usd $2.5000");
        assert!(serde_yaml::from_str::<Budget>("max_call: 5\n").is_err());
        let over = b.overridden_by(Budget {
            max_calls: Some(80),
            ..Budget::default()
        });
        assert_eq!((over.max_calls, over.max_cost_usd), (Some(80), Some(2.5)));
        assert!(Budget {
            max_cost_usd: Some(f64::NAN),
            ..Budget::default()
        }
        .validate()
        .is_err());
        assert!(Budget::default().is_unlimited());
    }
}
