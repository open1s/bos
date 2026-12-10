//! A turn-scoped budget for every tool definition a request carries.
//!
//! The array the host assembled is priced first (`account_initial`), so the
//! definitions a request starts with and the ones discovery adds spend ONE
//! budget instead of two. A single find_tool result is also bounded, and a
//! model can run several searches in one turn and grow the live tool array step
//! by step; every definition actually added to the next request is priced, a
//! repeat of the same revision is deduplicated, and growth is refused with an
//! explicit report instead of silently dropping a schema.
//!
//! The initial definitions are deliberately NOT recorded as revealed: the
//! selection telemetry distinguishes a tool the request advertised from one
//! the model had to discover.
//!
//! A revealed definition also carries its own clock (issue #465): when
//! discovery added it and whether the model has called it since. A schema the
//! model asked for and then left alone is dropped from the request by
//! [`SchemaBudget::expire_aged`], and its bytes go back to the budget, so a
//! turn that discovers more than it uses does not pay for the unused ones on
//! every later step.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use crate::tool::admission::{AGED_DISCOVERY_IDLE, Discovery, aged_uncalled_discoveries};

/// Default cumulative schema bytes per turn.
pub const DEFAULT_SCHEMA_BUDGET: usize = 64 * 1024;
/// Default schema bytes for one tool.
pub const DEFAULT_PER_TOOL_BUDGET: usize = 16 * 1024;

/// What happened to one definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaAccount {
    /// A new definition that now spends budget.
    Added {
        /// Bytes this definition spends.
        bytes: usize,
    },
    /// The same name and revision were already revealed; nothing was spent.
    AlreadyRevealed,
}

/// Why one definition could not join the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaRejection {
    /// One schema alone exceeds the per-tool limit.
    ToolTooLarge {
        /// Tool name.
        name: String,
        /// Serialized bytes.
        bytes: usize,
        /// Configured per-tool limit.
        limit: usize,
    },
    /// The cumulative turn budget has no room left.
    BudgetExhausted {
        /// Tool name.
        name: String,
        /// Bytes the definition would add.
        bytes: usize,
        /// Bytes already spent.
        spent: usize,
        /// Configured cumulative limit.
        limit: usize,
    },
}

/// Identity of a revealed definition.
///
/// The fingerprint changes when the schema or version changes, so a new
/// revision is priced again instead of reusing a stale definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchemaRevision(u64);

impl SchemaRevision {
    /// Compute a revision from a version string and the serialized schema.
    pub fn of(version: Option<&str>, schema_json: &str) -> Self {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        version.hash(&mut hasher);
        schema_json.hash(&mut hasher);
        Self(hasher.finish())
    }
}

/// One definition discovery added to this turn's request.
///
/// The time and the call flag are what lets a definition leave again (issue
/// #465): a schema the model asked for and never used is not a capability it
/// has, and paying for it on every later step is the cost this record removes.
#[derive(Debug, Clone, Copy)]
struct Revealed {
    /// Revision the request carries; a new one is priced again.
    revision: SchemaRevision,
    /// Bytes this definition spends.
    bytes: usize,
    /// When discovery added it.
    at: Instant,
    /// Whether the model called the tool since.
    called: bool,
}

/// Per-turn schema accounting.
#[derive(Debug, Clone)]
pub struct SchemaBudget {
    limit: usize,
    per_tool: usize,
    spent: usize,
    revealed: BTreeMap<String, Revealed>,
}

impl Default for SchemaBudget {
    fn default() -> Self {
        Self::new(DEFAULT_SCHEMA_BUDGET, DEFAULT_PER_TOOL_BUDGET)
    }
}

impl SchemaBudget {
    /// Create a budget with explicit limits. Zero selects the default.
    pub fn new(limit: usize, per_tool: usize) -> Self {
        Self {
            limit: if limit == 0 {
                DEFAULT_SCHEMA_BUDGET
            } else {
                limit
            },
            per_tool: if per_tool == 0 {
                DEFAULT_PER_TOOL_BUDGET
            } else {
                per_tool
            },
            spent: 0,
            revealed: BTreeMap::new(),
        }
    }

    /// Forget every revealed definition. Called at the start of a turn.
    pub fn reset(&mut self) {
        self.spent = 0;
        self.revealed.clear();
    }

    /// Bytes spent this turn.
    pub fn spent(&self) -> usize {
        self.spent
    }

    /// Cumulative limit.
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Per-tool limit.
    pub fn per_tool(&self) -> usize {
        self.per_tool
    }

    /// Whether discovery revealed this tool in the current turn.
    pub fn was_revealed(&self, name: &str) -> bool {
        self.revealed.contains_key(name)
    }

    /// Price one definition the request carries from the start.
    ///
    /// The initial array is admitted by the host under the same limit (see
    /// [`crate::tool::admission`]), so the two halves cannot add up to an
    /// unbounded request. Unlike `account`, this never refuses: a definition
    /// already in the request cannot be withheld here, and a required one is
    /// allowed to overdraw the limit. The spend saturates at the limit, which
    /// leaves every later reveal refused with the ordinary exhaustion report.
    ///
    /// The name is NOT recorded as revealed: the per-step request already
    /// advertises it, so calling it is not a discovery.
    pub fn account_initial(&mut self, _name: &str, bytes: usize) {
        self.spent = self.spent.saturating_add(bytes).min(self.limit);
    }

    /// Account one definition, or refuse it.
    ///
    /// Re-accounting the same name with the SAME revision is idempotent and
    /// costs nothing. A different revision replaces the old definition: only
    /// the size delta is charged, and a growth that would exceed the budget is
    /// refused without changing the recorded revision.
    pub fn account(
        &mut self,
        name: &str,
        revision: SchemaRevision,
        bytes: usize,
    ) -> Result<SchemaAccount, SchemaRejection> {
        if bytes > self.per_tool {
            return Err(SchemaRejection::ToolTooLarge {
                name: name.to_string(),
                bytes,
                limit: self.per_tool,
            });
        }
        if let Some(old) = self.revealed.get(name).copied() {
            if old.revision == revision {
                return Ok(SchemaAccount::AlreadyRevealed);
            }
            let growth = bytes.saturating_sub(old.bytes);
            if self.spent + growth > self.limit {
                return Err(SchemaRejection::BudgetExhausted {
                    name: name.to_string(),
                    bytes: growth,
                    spent: self.spent,
                    limit: self.limit,
                });
            }
            self.spent = self.spent.saturating_sub(old.bytes) + bytes;
            self.revealed.insert(
                name.to_string(),
                Revealed {
                    revision,
                    bytes,
                    // A new revision is a new definition: it earns its own idle
                    // window instead of inheriting the old one's age.
                    at: Instant::now(),
                    called: false,
                },
            );
            return Ok(SchemaAccount::Added { bytes });
        }
        if self.spent + bytes > self.limit {
            return Err(SchemaRejection::BudgetExhausted {
                name: name.to_string(),
                bytes,
                spent: self.spent,
                limit: self.limit,
            });
        }
        self.spent += bytes;
        self.revealed.insert(
            name.to_string(),
            Revealed {
                revision,
                bytes,
                at: Instant::now(),
                called: false,
            },
        );
        Ok(SchemaAccount::Added { bytes })
    }

    /// Record that the model called a discovered tool.
    ///
    /// A definition the model used is settled for the rest of the turn: it is
    /// how [`SchemaBudget::expire_aged`] tells a schema the model is working
    /// with from one it asked for and forgot.
    pub fn mark_called(&mut self, name: &str) {
        if let Some(entry) = self.revealed.get_mut(name) {
            entry.called = true;
        }
    }

    /// Drop the discovered definitions that have sat in the request uncalled
    /// for `idle`, and give their bytes back.
    ///
    /// Returns the names that left, name-sorted. The caller removes them from
    /// the live context, so the next request no longer carries them; the tool
    /// stays registered and callable, and `find_tool` reveals the definition
    /// again - charging its bytes again - if the model asks for it.
    ///
    /// Only definitions discovery added are eligible: an advertised one has no
    /// record here, so a base tool the model has not needed yet is untouched
    /// (see [`crate::tool::admission::aged_uncalled_discoveries`]).
    pub fn expire_aged(&mut self, now: Instant, idle: Duration) -> Vec<String> {
        if self.revealed.is_empty() {
            return Vec::new();
        }
        let discoveries: Vec<Discovery> = self
            .revealed
            .iter()
            .map(|(name, entry)| Discovery {
                name: name.clone(),
                revealed_at: entry.at,
                called: entry.called,
            })
            .collect();
        let aged = aged_uncalled_discoveries(&discoveries, now, idle);
        for name in &aged {
            if let Some(entry) = self.revealed.remove(name) {
                self.spent = self.spent.saturating_sub(entry.bytes);
            }
        }
        aged
    }

    /// Drop the discoveries that outlived [`AGED_DISCOVERY_IDLE`].
    pub fn expire_aged_discoveries(&mut self) -> Vec<String> {
        self.expire_aged(Instant::now(), AGED_DISCOVERY_IDLE)
    }

    /// Whether discovery added any definition to this turn's request.
    pub fn has_discoveries(&self) -> bool {
        !self.revealed.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn revision(tag: &str) -> SchemaRevision {
        SchemaRevision::of(Some("1.0.0"), tag)
    }

    #[test]
    fn repeated_reveals_are_idempotent_and_a_new_revision_charges_again() {
        let mut budget = SchemaBudget::new(100, 60);
        assert_eq!(
            budget.account("a", revision("schema-a"), 40),
            Ok(SchemaAccount::Added { bytes: 40 })
        );
        assert_eq!(
            budget.account("a", revision("schema-a"), 40),
            Ok(SchemaAccount::AlreadyRevealed)
        );
        assert_eq!(budget.spent(), 40, "a repeat spends nothing");
        assert!(budget.account("a", revision("schema-a-v2"), 50).is_ok());
        assert_eq!(budget.spent(), 50, "a revision charges its delta");
    }

    #[test]
    fn a_single_oversized_schema_is_refused() {
        let mut budget = SchemaBudget::new(100, 30);
        assert_eq!(
            budget.account("big", revision("big"), 31),
            Err(SchemaRejection::ToolTooLarge {
                name: "big".to_string(),
                bytes: 31,
                limit: 30,
            })
        );
        assert_eq!(budget.spent(), 0);
    }

    #[test]
    fn the_cumulative_budget_refuses_without_mutating_state() {
        let mut budget = SchemaBudget::new(50, 40);
        assert!(budget.account("a", revision("a"), 30).is_ok());
        assert_eq!(
            budget.account("b", revision("b"), 30),
            Err(SchemaRejection::BudgetExhausted {
                name: "b".to_string(),
                bytes: 30,
                spent: 30,
                limit: 50,
            })
        );
        assert_eq!(budget.spent(), 30, "a refusal spends nothing");
        assert!(budget.account("c", revision("c"), 20).is_ok());
        assert_eq!(budget.spent(), 50);
    }

    #[test]
    fn reset_starts_a_fresh_turn() {
        let mut budget = SchemaBudget::new(50, 40);
        budget.account("a", revision("a"), 30).expect("first");
        budget.reset();
        assert_eq!(budget.spent(), 0);
        assert!(budget.account("a", revision("a"), 30).is_ok());
    }

    /// The array a request starts with spends the same budget a discovery does,
    /// and it is not a discovery: the selection signal must not read it as one.
    #[test]
    fn initial_definitions_spend_budget_without_counting_as_revealed() {
        let mut budget = SchemaBudget::new(100, 70);
        budget.account_initial("bash", 40);
        assert_eq!(budget.spent(), 40);
        assert!(
            !budget.was_revealed("bash"),
            "an advertised tool is not a discovered one"
        );
        assert_eq!(
            budget.account("deploy", revision("deploy"), 61),
            Err(SchemaRejection::BudgetExhausted {
                name: "deploy".to_string(),
                bytes: 61,
                spent: 40,
                limit: 100,
            }),
            "a reveal cannot exceed the room the initial array left"
        );
    }

    /// A required definition may overdraw the limit; the spend saturates, so
    /// every later reveal is refused with the ordinary report rather than
    /// underflowing the arithmetic.
    #[test]
    fn an_initial_overdraft_saturates_instead_of_wrapping() {
        let mut budget = SchemaBudget::new(50, 60);
        budget.account_initial("huge", 80);
        assert_eq!(budget.spent(), 50);
        assert!(matches!(
            budget.account("later", revision("later"), 1),
            Err(SchemaRejection::BudgetExhausted { .. })
        ));
    }

    // ---------------------------------------------------------------------
    // Discovery ageing (issue #465)
    // ---------------------------------------------------------------------

    /// A schema the model asked for and never called leaves the request, and
    /// its bytes go back: the turn should not pay for what it does not use.
    #[test]
    fn an_uncalled_discovery_expires_and_refunds_its_bytes() {
        let mut budget = SchemaBudget::new(100, 60);
        budget.account_initial("bash", 40);
        budget
            .account("deploy", revision("deploy"), 30)
            .expect("reveal");
        assert_eq!(budget.spent(), 70);

        let aged = budget.expire_aged(Instant::now() + AGED_DISCOVERY_IDLE, AGED_DISCOVERY_IDLE);
        assert_eq!(aged, vec!["deploy".to_string()]);
        assert_eq!(
            budget.spent(),
            40,
            "the expired definition refunds its bytes"
        );
        assert!(!budget.was_revealed("deploy"));
        assert!(!budget.has_discoveries());
    }

    /// An advertised definition is not a discovery: no reveal is recorded for
    /// it, so the base array is never aged by time - `read_file` stays whatever
    /// the clock says.
    #[test]
    fn an_advertised_definition_never_expires() {
        let mut budget = SchemaBudget::new(100, 60);
        budget.account_initial("read_file", 40);
        let later = Instant::now() + AGED_DISCOVERY_IDLE * 10;
        assert!(
            budget.expire_aged(later, AGED_DISCOVERY_IDLE).is_empty(),
            "a definition the request advertises has no reveal to age"
        );
        assert_eq!(budget.spent(), 40);
    }

    /// One call settles a discovery, and a young one has not had its chance.
    #[test]
    fn a_called_or_fresh_discovery_is_kept() {
        let mut used = SchemaBudget::new(100, 60);
        used.account("used", revision("used"), 20).expect("reveal");
        used.mark_called("used");
        assert!(
            used.expire_aged(
                Instant::now() + AGED_DISCOVERY_IDLE * 4,
                AGED_DISCOVERY_IDLE
            )
            .is_empty(),
            "the definition the model called stays for the rest of the turn"
        );
        assert!(used.was_revealed("used"));

        let mut fresh = SchemaBudget::new(100, 60);
        fresh
            .account("fresh", revision("fresh"), 20)
            .expect("reveal");
        assert!(
            fresh
                .expire_aged(
                    Instant::now() + AGED_DISCOVERY_IDLE / 4,
                    AGED_DISCOVERY_IDLE
                )
                .is_empty(),
            "a young discovery has not had its chance yet"
        );
        assert!(fresh.was_revealed("fresh"));
    }

    /// The way back is the search: once an aged definition is gone, the same
    /// reveal is priced again instead of being answered with `AlreadyRevealed`.
    #[test]
    fn an_expired_discovery_can_be_revealed_again() {
        let mut budget = SchemaBudget::new(100, 60);
        budget
            .account("deploy", revision("deploy"), 30)
            .expect("reveal");
        budget.expire_aged(Instant::now() + AGED_DISCOVERY_IDLE, AGED_DISCOVERY_IDLE);
        assert_eq!(
            budget.account("deploy", revision("deploy"), 30),
            Ok(SchemaAccount::Added { bytes: 30 }),
            "the search that names it again puts it back"
        );
        assert_eq!(budget.spent(), 30);
    }
}
