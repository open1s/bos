//! On-demand tool discovery: one search tool that reveals schemas in place.

use crate::skills::index::{Query, SearchText, SkillText, compact, term_weights};
use crate::tools::{FunctionTool, ToolRegistry};
use react::llm::LlmTool;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::{Arc, RwLock};

/// The search tool's name.
pub const FIND_TOOL: &str = "find_tool";

/// The description both the definition and the tool carry.
const FIND_DESCRIPTION: &str = "Find a tool you were not given directly, by what you need to do or its name, by a regular expression, or by its exact name. Query and regex return only matching names and descriptions. Pass an exact name to get that tool's full JSON Schema for its arguments and add it to your tool list, then call it directly by name with args matching that schema. Tools already in your list are not returned. Use it before concluding a capability is missing, and before you script the work in bash: a dedicated tool may already exist.";

/// Most matching tools one search lists with their descriptions.
const FIND_LISTED: usize = 10;
/// The largest `limit` argument one search honors.
const FIND_LISTED_MAX: usize = 20;
/// The longest description one result keeps.
const FIND_DESCRIPTION_CHARS: usize = 200;
/// The byte budget for one search result.
const FIND_BUDGET: usize = 4_096;
/// Most names a result lists without describing them.
const FIND_NAMES: usize = 80;

/// The model-facing definition of the search tool.
pub fn find_tool_definition() -> LlmTool {
    LlmTool::function(FIND_TOOL, FIND_DESCRIPTION, find_tool_schema())
}

/// The argument schema of the search tool.
pub fn find_tool_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": {
                "type": "string",
                "description": "What you need to do, in words, or a tool name; returns matching tool names and descriptions ranked by relevance. Use this for intent, purpose, or a name lookup."
            },
            "regex": {
                "type": "string",
                "description": "A case-insensitive regular expression matched against tool names and descriptions; returns only matching names and descriptions. Use this to match tool names or descriptions by pattern."
            },
            "name": {
                "type": "string",
                "description": "An exact tool name; returns just that one, with its full argument schema, and adds it to your tool list."
            },
            "limit": {
                "type": "integer",
                "description": "How many matching tools to list with their descriptions (default 10, max 20)."
            }
        }
    })
}

/// The skill search tool's name.
pub const FIND_SKILL: &str = "find_skill";

/// The description both the definition and the tool carry.
const FIND_SKILL_DESCRIPTION: &str = "Check this before starting work a skill might cover: find a skill by what you need to do or its name, by a regular expression, or by its exact name. Query and regex return only matching names and descriptions; read one with load_skill. Pass an exact name to get that skill's metadata.";

/// Most matching skills one search lists with their descriptions.
const FIND_SKILL_LISTED: usize = 10;
/// The largest `limit` argument one skill search honors.
const FIND_SKILL_LISTED_MAX: usize = 20;
/// Most skill names a result lists without describing them.
const FIND_SKILL_NAMES: usize = 80;
/// The byte budget for one skill search.
const FIND_SKILL_BUDGET: usize = 2_048;

/// The model-facing definition of the skill search.
pub fn find_skill_definition() -> LlmTool {
    LlmTool::function(FIND_SKILL, FIND_SKILL_DESCRIPTION, find_skill_schema())
}

/// The discovery section for the tool array a request actually carries.
pub(crate) fn prompt_block(tools: &[LlmTool]) -> String {
    let tool_search = tools.iter().any(|tool| tool.name == FIND_TOOL);
    let skill_search = tools.iter().any(|tool| tool.name == FIND_SKILL);
    if !tool_search && !skill_search {
        return String::new();
    }
    let mut block = String::from(crate::agent::prompts::DISCOVERY_PRIORITY);
    block.push_str(&match (tool_search, skill_search) {
        (true, true) => format!(" with {FIND_TOOL} or {FIND_SKILL}"),
        (true, false) => format!(" with {FIND_TOOL}"),
        (false, true) => format!(" with {FIND_SKILL}"),
        (false, false) => String::new(),
    });
    if tool_search {
        block.push_str("\n\n");
        block.push_str(crate::agent::prompts::DISCOVERY_GUIDANCE);
    }
    if skill_search {
        block.push_str("\n\n");
        block.push_str(crate::agent::prompts::SKILL_DISCOVERY_GUIDANCE);
    }
    block
}

/// The argument schema of the skill search.
pub fn find_skill_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": {
                "type": "string",
                "description": "What you need to do, in words, or a skill name; returns matching skill names and descriptions ranked by relevance. Use this for intent, purpose, or a name lookup."
            },
            "regex": {
                "type": "string",
                "description": "A case-insensitive regular expression matched against skill names and descriptions; returns only matching names and descriptions. Use this to match skill names or descriptions by pattern."
            },
            "name": {
                "type": "string",
                "description": "An exact skill name; returns just that one with its metadata."
            },
            "limit": {
                "type": "integer",
                "description": "How many matching skills to list with their descriptions (default 10, max 20)."
            }
        }
    })
}

/// One skill a search can offer: what the catalogue used to carry inline.
struct SkillEntry {
    metadata: crate::skills::SkillMetadata,
    dir: String,
}

/// Build the skill search over the agent's base skills and its live overlay.
pub fn find_skill(
    base: Vec<crate::skills::SkillContent>,
    live: Arc<RwLock<Vec<crate::skills::SkillContent>>>,
) -> FunctionTool {
    FunctionTool::new(
        FIND_SKILL,
        FIND_SKILL_DESCRIPTION,
        find_skill_schema(),
        move |args: &Value| {
            let guard = live.read().ok();
            let entries = skill_entries(&base, guard.as_deref().map(Vec::as_slice));
            Ok(search_skills(&entries, args))
        },
    )
}

/// The model-invocable skills, base first with the live overlay on top.
fn skill_entries(
    base: &[crate::skills::SkillContent],
    live: Option<&[crate::skills::SkillContent]>,
) -> Vec<SkillEntry> {
    let mut entries: Vec<SkillEntry> = Vec::new();
    let mut seen = BTreeSet::new();
    for skill in base.iter().chain(live.into_iter().flatten()) {
        if !seen.insert(skill.metadata.name.clone()) || skill.metadata.user_only {
            continue;
        }
        entries.push(SkillEntry {
            metadata: skill.metadata.clone(),
            dir: skill.skill_dir.to_string_lossy().to_string(),
        });
    }
    entries.sort_by(|a, b| a.metadata.name.cmp(&b.metadata.name));
    entries.dedup_by(|a, b| a.metadata.name == b.metadata.name);
    entries
}

pub(super) fn suggested_skill_names(
    base: &[crate::skills::SkillContent],
    live: &[crate::skills::SkillContent],
    query: &str,
) -> Vec<String> {
    let entries = skill_entries(base, Some(live));
    let result = search_skills(&entries, &json!({"query": query, "limit": 5}));
    result["skills"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry["name"].as_str().map(str::to_owned))
        .collect()
}

/// One skill search: an exact name, a regex, or a ranked query.
fn search_skills(entries: &[SkillEntry], args: &Value) -> Value {
    if let Some(name) = args.get("name").and_then(Value::as_str) {
        return match entries.iter().find(|entry| entry.metadata.name == name) {
            Some(entry) => json!({
                "name": entry.metadata.name,
                "description": entry.metadata.description,
                "version": entry.metadata.version.display(),
                "category": entry.metadata.category.as_str(),
                "tags": entry.metadata.tags,
                "skill_dir": entry.dir,
                "hint": "Call load_skill with this name to read its instructions.",
            }),
            None => {
                let near = near_names(
                    name,
                    entries.iter().map(|entry| entry.metadata.name.as_str()),
                );
                let mut value = json!({
                    "error": format!("No skill named '{name}'. Search by what you need instead."),
                });
                if !near.is_empty() {
                    value["near_names"] = json!(near);
                }
                value
            }
        };
    }

    let pattern = args
        .get("regex")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|pattern| !pattern.is_empty());
    let matcher = match pattern {
        Some(pattern) => match regex::RegexBuilder::new(pattern)
            .case_insensitive(true)
            .build()
        {
            Ok(matcher) => Some(matcher),
            Err(error) => {
                return json!({
                    "error": format!("Invalid regex '{pattern}': {error}"),
                    "hint": "Pass a valid regular expression in regex, or describe the skill in query.",
                });
            }
        },
        None => None,
    };

    let query = args.get("query").and_then(Value::as_str).unwrap_or("");
    if matcher.is_none() && query.trim().is_empty() {
        return json!({
            "error": "find_skill needs a query, a regex, or a name.",
            "hint": "Pass {query: \"what you need to do\"} or {regex: \"pattern\"} to return only matching skills.",
        });
    }

    let mut ranked: Vec<(i64, &SkillEntry)> = match &matcher {
        Some(matcher) => entries
            .iter()
            .filter_map(|entry| {
                let by_name = matcher.is_match(&entry.metadata.name);
                (by_name
                    || matcher.is_match(&entry.metadata.description)
                    || matcher.is_match(entry.metadata.category.as_str())
                    || entry.metadata.tags.iter().any(|tag| matcher.is_match(tag)))
                .then_some((i64::from(by_name), entry))
            })
            .collect(),
        None => {
            let parsed = Query::new(query);
            let documents: Vec<(&SkillEntry, SkillText)> = entries
                .iter()
                .map(|entry| (entry, SkillText::new(&entry.metadata)))
                .collect();
            let texts: Vec<&dyn SearchText> = documents
                .iter()
                .map(|(_, text)| text as &dyn SearchText)
                .collect();
            let weights = term_weights(&parsed, &texts);
            let idf = |term: &str| weights.get(term).copied().unwrap_or(1.0);
            documents
                .iter()
                .filter_map(|(entry, text)| {
                    let value = text.score(&parsed, &idf);
                    (value > 0).then_some((value, *entry))
                })
                .collect()
        }
    };
    ranked.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(a.1.metadata.name.cmp(&b.1.metadata.name))
    });

    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(FIND_SKILL_LISTED)
        .clamp(1, FIND_SKILL_LISTED_MAX);

    let mut listed = Vec::new();
    let mut spent = 0usize;
    for (_, entry) in ranked.iter().take(limit) {
        let description = clip(&entry.metadata.description, FIND_DESCRIPTION_CHARS);
        spent += entry.metadata.name.len() + description.len();
        if spent > FIND_SKILL_BUDGET && !listed.is_empty() {
            break;
        }
        listed.push(json!({
            "name": entry.metadata.name,
            "description": description,
        }));
    }
    let listed_names: Vec<String> = listed
        .iter()
        .filter_map(|value| value.get("name").and_then(Value::as_str))
        .map(str::to_string)
        .collect();
    let names_only: Vec<&str> = ranked
        .iter()
        .map(|(_, entry)| entry.metadata.name.as_str())
        .filter(|name| !listed_names.iter().any(|listed| listed == name))
        .take(FIND_SKILL_NAMES)
        .collect();

    json!({
        "total": entries.len(),
        "matched": ranked.len(),
        "skills": listed,
        "other_names": names_only,
        "hint": "Call load_skill with one of these names to read its instructions.",
    })
}

/// The registered names a reader's near miss resembles, sorted and bounded.
fn near_names<'a>(requested: &str, names: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let needle = requested.trim().to_ascii_lowercase();
    if needle.len() <= 2 {
        return Vec::new();
    }
    let mut near: Vec<&'a str> = names
        .filter(|candidate| {
            let candidate = candidate.to_ascii_lowercase();
            candidate.contains(&needle) || needle.contains(candidate.as_str())
        })
        .collect();
    near.sort();
    near.truncate(8);
    near
}

/// The host's withheld-name policy, snapshotted when the search was built.
#[derive(Clone, Default)]
pub struct Withheld {
    exact: Arc<Vec<String>>,
    prefixes: Arc<Vec<String>>,
    /// Definitions the initial request left out to stay inside the schema
    /// budget. The host writes this where it derives the array, so the search
    /// and the array are two readings of one decision.
    budget: Arc<RwLock<BTreeSet<String>>>,
}

impl Withheld {
    /// Snapshot a host's withheld names and name prefixes.
    pub fn new(exact: Vec<String>, prefixes: Vec<String>) -> Self {
        Self {
            exact: Arc::new(exact),
            prefixes: Arc::new(prefixes),
            budget: Arc::new(RwLock::new(BTreeSet::new())),
        }
    }

    /// Attach the set the byte budget writes its withheld names into.
    pub fn with_budget(mut self, set: Arc<RwLock<BTreeSet<String>>>) -> Self {
        self.budget = set;
        self
    }

    fn matches(&self, name: &str) -> bool {
        self.exact.iter().any(|exact| exact == name)
            || self
                .prefixes
                .iter()
                .any(|prefix| name.starts_with(prefix.as_str()))
            || self
                .budget
                .read()
                .map(|set| set.contains(name))
                .unwrap_or(false)
    }
}

/// What the search may offer: the tools the request does NOT carry.
struct Catalogue<'a> {
    registry: Option<&'a ToolRegistry>,
    live: Option<&'a ToolRegistry>,
    withheld: Withheld,
}

/// What an exact-name lookup found.
enum Lookup {
    /// Withheld from the request; the caller asks for its schema explicitly.
    Withheld(ToolEntry),
    /// Registered, but already in the model's own tool list.
    Advertised(ToolEntry),
    /// Not registered at all.
    Missing,
}

impl Catalogue<'_> {
    fn is_withheld(&self, name: &str, deferred: bool, mcp: bool) -> bool {
        deferred || mcp || self.withheld.matches(name)
    }

    /// Every registered tool as a search ranks it, with whether discovery may
    /// offer it. No argument schema is built: a search over thousands of tools
    /// ranks names, descriptions and metadata only.
    fn scan(&self) -> Vec<(Candidate, bool)> {
        let mut out: Vec<(Candidate, bool)> = Vec::new();
        for registry in [self.registry, self.live].into_iter().flatten() {
            for (name, tool) in registry.iter() {
                let candidate = Candidate::new(name, tool.description(), tool.metadata());
                let withheld = self.is_withheld(name, tool.deferred(), registry.is_mcp_tool(name));
                out.push((candidate, withheld));
            }
            for (name, tool) in registry.async_iter() {
                let candidate = Candidate::new(name, tool.description(), tool.metadata());
                let withheld = self.is_withheld(name, tool.deferred(), registry.is_mcp_tool(name));
                out.push((candidate, withheld));
            }
        }
        out.sort_by(|a, b| a.0.name.cmp(&b.0.name));
        out.dedup_by(|a, b| a.0.name == b.0.name);
        out
    }

    /// The withheld tools a search may offer.
    fn candidates(&self) -> Vec<Candidate> {
        self.scan()
            .into_iter()
            .filter_map(|(candidate, withheld)| withheld.then_some(candidate))
            .collect()
    }

    /// Advertised tools that answer the query, best first.
    fn advertised_matches(&self, query: &str, limit: usize) -> Vec<Candidate> {
        let query = Query::new(query);
        if query.is_empty() || limit == 0 {
            return Vec::new();
        }
        let mut scored: Vec<(i64, Candidate)> = self
            .scan()
            .into_iter()
            .filter_map(|(candidate, withheld)| {
                if withheld {
                    return None;
                }
                let value = candidate.text.score(&query, &|_| 1.0);
                (value > 0).then_some((value, candidate))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.name.cmp(&b.1.name)));
        let mut seen = BTreeSet::new();
        scored.retain(|(_, candidate)| seen.insert(candidate.name.clone()));
        scored.truncate(limit);
        scored.into_iter().map(|(_, candidate)| candidate).collect()
    }

    /// Every withheld tool's name, sorted.
    fn names(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for registry in [self.registry, self.live].into_iter().flatten() {
            for (name, tool) in registry.iter() {
                if self.is_withheld(name, tool.deferred(), registry.is_mcp_tool(name)) {
                    out.push(name.clone());
                }
            }
            for (name, tool) in registry.async_iter() {
                if self.is_withheld(name, tool.deferred(), registry.is_mcp_tool(name)) {
                    out.push(name.clone());
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// The registered name a reader's word refers to, when that is unambiguous.
    fn resolve(&self, requested: &str) -> Option<String> {
        let requested = requested.trim();
        if requested.is_empty() {
            return None;
        }
        let names = self.names();
        if names.iter().any(|name| name == requested) {
            return Some(requested.to_string());
        }
        let mut hit: Option<&String> = None;
        for name in &names {
            if name == requested {
                continue;
            }
            let last = name.rsplit("__").next().unwrap_or(name);
            let mcp_last = name.rsplit('_').next().unwrap_or(name);
            if last != requested && mcp_last != requested {
                continue;
            }
            if hit.is_some() {
                return None;
            }
            hit = Some(name);
        }
        hit.cloned()
    }

    fn get(&self, name: &str) -> Lookup {
        for registry in [self.registry, self.live].into_iter().flatten() {
            let found = registry
                .get(name)
                .map(|tool| {
                    (
                        tool.deferred(),
                        tool.description(),
                        tool.json_schema(),
                        tool.metadata().cloned().unwrap_or_default(),
                    )
                })
                .or_else(|| {
                    registry.get_async(name).map(|tool| {
                        (
                            tool.deferred(),
                            tool.description(),
                            tool.json_schema(),
                            tool.metadata().cloned().unwrap_or_default(),
                        )
                    })
                });
            if let Some((deferred, description, schema, metadata)) = found {
                let entry = ToolEntry {
                    name: name.to_string(),
                    description,
                    schema,
                    metadata,
                };
                return if self.is_withheld(name, deferred, registry.is_mcp_tool(name)) {
                    Lookup::Withheld(entry)
                } else {
                    Lookup::Advertised(entry)
                };
            }
        }
        Lookup::Missing
    }
}

/// Build the search tool over the agent's registry and its live overlay.
pub fn find_tool(
    registry: Option<Arc<ToolRegistry>>,
    live: Arc<RwLock<ToolRegistry>>,
    view: Arc<RwLock<Option<Arc<ToolRegistry>>>>,
    withheld: Withheld,
) -> FunctionTool {
    FunctionTool::new(
        FIND_TOOL,
        FIND_DESCRIPTION,
        find_tool_schema(),
        move |args: &Value| {
            let guard = live.read().ok();
            let current = view.read().ok().and_then(|view| view.clone());
            let base = current.as_deref().or(registry.as_deref());
            let catalogue = Catalogue {
                registry: base,
                live: guard.as_deref(),
                withheld: withheld.clone(),
            };
            Ok(search(&catalogue, args))
        },
    )
}

/// One search: an exact name, a ranked query, or the whole list of names.
fn search(catalogue: &Catalogue<'_>, args: &Value) -> Value {
    if let Some(requested) = args.get("name").and_then(Value::as_str) {
        let canonical = catalogue
            .resolve(requested)
            .unwrap_or_else(|| requested.to_string());
        let name = canonical.as_str();
        return match catalogue.get(name) {
            Lookup::Withheld(entry) => {
                let hint = format!(
                    "Call {name} directly with arguments matching parameters; it is now in your tool list."
                );
                json!({
                    "name": entry.name,
                    "description": entry.description,
                    "parameters": entry.schema,
                    // A declared version is the schema's revision, so a changed
                    // definition is priced again rather than reusing a stale one.
                    "version": entry.metadata.version,
                    // The model keeps calling the surface name; these carry the
                    // authoritative runtime identity alongside it.
                    "capability_id": entry.metadata.capability_id,
                    "capability_version": entry.metadata.capability_version,
                    "provider": entry.metadata.provider,
                    "hint": hint,
                })
            }
            Lookup::Advertised(entry) => {
                let hint = format!(
                    "'{name}' is already in your tool list - call it directly with these arguments."
                );
                json!({
                    "name": entry.name,
                    "description": entry.description,
                    "parameters": entry.schema,
                    "version": entry.metadata.version,
                    "capability_id": entry.metadata.capability_id,
                    "capability_version": entry.metadata.capability_version,
                    "provider": entry.metadata.provider,
                    "hint": hint,
                })
            }
            Lookup::Missing => {
                // A near miss is the second wasted round trip: name what does
                // exist, so the model can correct itself in the same step.
                let names = catalogue.names();
                let near = near_names(requested, names.iter().map(String::as_str));
                if near.is_empty() {
                    json!({
                        "error": format!("No tool named '{requested}'. Search by what you need instead."),
                    })
                } else {
                    json!({
                        "error": format!("No tool named '{requested}'. Search by what you need instead."),
                        "near_names": near,
                    })
                }
            }
        };
    }

    let pattern = args
        .get("regex")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|pattern| !pattern.is_empty());
    let matcher = match pattern {
        Some(pattern) => match regex::RegexBuilder::new(pattern)
            .case_insensitive(true)
            .build()
        {
            Ok(matcher) => Some(matcher),
            Err(error) => {
                return json!({
                    "error": format!("Invalid regex '{pattern}': {error}"),
                    "hint": "Pass a valid regular expression in regex, or describe the tool in query.",
                });
            }
        },
        None => None,
    };

    let query = args.get("query").and_then(Value::as_str).unwrap_or("");
    if matcher.is_none() && query.trim().is_empty() {
        return json!({
            "error": "find_tool needs a query, a regex, or a name.",
            "hint": "Pass {query: \"what you need to do\"} or {regex: \"pattern\"} to return only matching tools.",
        });
    }

    let candidates = catalogue.candidates();
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(FIND_LISTED)
        .clamp(1, FIND_LISTED_MAX);

    let parsed = Query::new(query);
    let mut ranked: Vec<(i64, &Candidate)> = match &matcher {
        Some(matcher) => candidates
            .iter()
            .filter_map(|candidate| {
                let by_name = matcher.is_match(&candidate.name);
                (by_name
                    || matcher.is_match(&candidate.description)
                    || matcher.is_match(&candidate.text.category)
                    || candidate.text.tags.iter().any(|tag| matcher.is_match(tag))
                    || candidate
                        .text
                        .intents
                        .iter()
                        .any(|intent| matcher.is_match(intent)))
                .then_some((i64::from(by_name), candidate))
            })
            .collect(),
        None => {
            let texts: Vec<&dyn SearchText> = candidates
                .iter()
                .map(|candidate| &candidate.text as &dyn SearchText)
                .collect();
            let weights = term_weights(&parsed, &texts);
            let idf = |term: &str| weights.get(term).copied().unwrap_or(1.0);
            candidates
                .iter()
                .filter_map(|candidate| {
                    let value = candidate.text.score(&parsed, &idf);
                    (value > 0).then_some((value, candidate))
                })
                .collect()
        }
    };
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.name.cmp(&b.1.name)));

    let mut listed = Vec::new();
    let mut spent = 0usize;
    for (_, entry) in ranked.iter().take(limit) {
        let description = clip(&entry.description, FIND_DESCRIPTION_CHARS);
        spent += entry.name.len() + description.len();
        if spent > FIND_BUDGET && !listed.is_empty() {
            break;
        }
        listed.push(json!({
            "name": entry.name,
            "description": description,
        }));
    }

    let listed_names: Vec<String> = listed
        .iter()
        .filter_map(|value| value.get("name").and_then(Value::as_str))
        .map(str::to_string)
        .collect();
    let names_only: Vec<&str> = ranked
        .iter()
        .map(|(_, entry)| entry.name.as_str())
        .filter(|name| !listed_names.iter().any(|listed| listed == name))
        .take(FIND_NAMES)
        .collect();

    let advertised = catalogue.advertised_matches(query, limit.min(3));
    let mut result = json!({
        "total": candidates.len(),
        "matched": ranked.len(),
        "tools": listed,
        "other_names": names_only,
        "hint": "Call find_tool with {name: \"<tool>\"} to get a tool's argument schema and add it to your tool list, then call it directly. The same lookup works for any name in other_names.",
    });
    if !advertised.is_empty() {
        result["advertised"] = Value::Array(
            advertised
                .iter()
                .map(|entry| {
                    json!({
                        "name": entry.name,
                        "description": clip(&entry.description, FIND_DESCRIPTION_CHARS),
                        "hint": "Already in your tool list; call it directly.",
                    })
                })
                .collect(),
        );
    }
    if result.to_string().len() > FIND_BUDGET + FIND_BUDGET / 2
        && let Some(object) = result.as_object_mut()
    {
        object.remove("other_names");
    }
    result
}

/// Shorter than `text`, cut at a character boundary.
fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push('…');
    out
}

/// One withheld tool as an exact-name lookup returns it.
struct ToolEntry {
    name: String,
    description: String,
    schema: Value,
    metadata: react::tool::ToolMetadata,
}

/// One searchable tool without its argument schema: ranking needs only the
/// name, the description and the metadata.
struct Candidate {
    name: String,
    description: String,
    text: ToolText,
}

impl Candidate {
    fn new(name: &str, description: String, metadata: Option<&react::tool::ToolMetadata>) -> Self {
        let text = ToolText::new(name, &description, metadata);
        Self {
            name: name.to_string(),
            description,
            text,
        }
    }
}

/// One tool's lowercased searchable fields, folded once per query.
struct ToolText {
    name: String,
    compact_name: String,
    description: String,
    category: String,
    tags: Vec<String>,
    intents: Vec<String>,
}

impl ToolText {
    fn new(name: &str, description: &str, metadata: Option<&react::tool::ToolMetadata>) -> Self {
        Self {
            compact_name: compact(name),
            name: name.to_lowercase(),
            description: description.to_lowercase(),
            category: metadata
                .and_then(|metadata| metadata.category.as_deref())
                .unwrap_or("")
                .to_lowercase(),
            tags: metadata
                .map(|metadata| metadata.tags.iter().map(|tag| tag.to_lowercase()).collect())
                .unwrap_or_default(),
            intents: metadata
                .map(|metadata| {
                    metadata
                        .intents
                        .iter()
                        .map(|intent| intent.to_lowercase())
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// How well this tool answers `query`, with `idf` damping common terms.
    fn score(&self, query: &Query, idf: &impl Fn(&str) -> f64) -> i64 {
        if query.is_empty() {
            return 0;
        }
        let mut total = 0f64;
        let compact_query = query.compact();
        if self.name == query.normalized()
            || (!compact_query.is_empty() && self.compact_name == compact_query)
        {
            total += 120.0;
        } else if self.name.starts_with(query.normalized())
            || (!compact_query.is_empty() && self.compact_name.starts_with(compact_query))
        {
            total += 60.0;
        }
        for term in query.terms() {
            let weight = idf(term);
            if self.name.contains(term.as_str()) {
                total += 25.0 * weight;
            }
            if self.tags.iter().any(|tag| tag.contains(term.as_str())) {
                total += 18.0 * weight;
            }
            if self
                .intents
                .iter()
                .any(|intent| intent.contains(term.as_str()))
            {
                total += 18.0 * weight;
            }
            if self.category.contains(term.as_str()) {
                total += 12.0 * weight;
            }
            if self.description.contains(term.as_str()) {
                total += 6.0 * weight;
            }
        }
        total.round() as i64
    }
}

impl SearchText for ToolText {
    fn carries(&self, term: &str) -> bool {
        self.name.contains(term)
            || self.compact_name.contains(term)
            || self.description.contains(term)
            || self.category.contains(term)
            || self.tags.iter().any(|tag| tag.contains(term))
            || self.intents.iter().any(|intent| intent.contains(term))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score(query: &str, entry: &ToolEntry) -> i64 {
        ToolText::new(&entry.name, &entry.description, Some(&entry.metadata))
            .score(&Query::new(query), &|_| 1.0)
    }

    fn entry(name: &str, description: &str) -> ToolEntry {
        entry_with_metadata(name, description, react::tool::ToolMetadata::default())
    }

    fn entry_with_metadata(
        name: &str,
        description: &str,
        metadata: react::tool::ToolMetadata,
    ) -> ToolEntry {
        ToolEntry {
            name: name.to_string(),
            description: description.to_string(),
            schema: json!({"type": "object", "properties": {"x": {"type": "string"}}}),
            metadata,
        }
    }

    fn registry_with(tools: &[(&str, &str)]) -> ToolRegistry {
        let mut registry = ToolRegistry::new();
        for (name, description) in tools {
            let tool = FunctionTool::new(
                name,
                description,
                json!({"type": "object", "properties": {"x": {"type": "string"}}}),
                |_| Ok(json!({"ok": true})),
            );
            let name = name.to_string();
            registry.register(Arc::new(tool)).unwrap();
            // A fixture stands for the tools a request does not carry: the
            // search sees those, and only those.
            registry.mark_mcp_tool(&name);
        }
        registry
    }

    fn skill(name: &str, description: &str, user_only: bool) -> crate::skills::SkillContent {
        let mut metadata = crate::skills::SkillMetadata::new(
            name.to_string(),
            description.to_string(),
            std::path::PathBuf::from(format!("/skills/{name}/SKILL.md")),
        );
        metadata.user_only = user_only;
        crate::skills::SkillContent {
            metadata,
            instructions: format!("instructions for {name}"),
            skill_dir: std::path::PathBuf::from(format!("/skills/{name}")),
        }
    }

    /// The discovery block follows the REQUEST's tool array: a search the
    /// request carries is named, one it does not carry is silent, and the
    /// heading is written once even when both searches ride the same request.
    #[test]
    fn the_discovery_block_names_exactly_the_searches_the_request_carries() {
        let tool = |name: &str| LlmTool::function(name, "does a thing", json!({"type": "object"}));

        assert!(
            prompt_block(&[]).is_empty(),
            "an empty array has nothing to search"
        );

        let tools = prompt_block(&[tool(FIND_TOOL)]);
        assert!(tools.starts_with(crate::agent::prompts::DISCOVERY_PRIORITY));
        assert!(
            tools.contains(&format!("with {FIND_TOOL}")),
            "the heading names the search it introduces: {tools}"
        );
        assert!(
            !tools.contains(FIND_SKILL),
            "a search the request does not carry is not named"
        );
        assert!(tools.contains(crate::agent::prompts::DISCOVERY_GUIDANCE));
        assert!(!tools.contains(crate::agent::prompts::SKILL_DISCOVERY_GUIDANCE));
        assert_eq!(
            tools
                .matches(crate::agent::prompts::DISCOVERY_PRIORITY)
                .count(),
            1,
            "one heading, however many paragraphs follow it"
        );

        let skills = prompt_block(&[tool(FIND_SKILL)]);
        assert!(skills.starts_with(crate::agent::prompts::DISCOVERY_PRIORITY));
        assert!(skills.contains(&format!("with {FIND_SKILL}")));
        assert!(!skills.contains(FIND_TOOL));
        assert!(skills.contains(crate::agent::prompts::SKILL_DISCOVERY_GUIDANCE));
        assert!(!skills.contains(crate::agent::prompts::DISCOVERY_GUIDANCE));

        let both = prompt_block(&[tool(FIND_TOOL), tool(FIND_SKILL)]);
        assert!(both.contains(&format!("with {FIND_TOOL} or {FIND_SKILL}")));
        assert!(both.contains(crate::agent::prompts::DISCOVERY_GUIDANCE));
        assert!(both.contains(crate::agent::prompts::SKILL_DISCOVERY_GUIDANCE));
        assert_eq!(
            both.matches(crate::agent::prompts::DISCOVERY_PRIORITY)
                .count(),
            1
        );
    }

    #[test]
    fn a_skill_search_shortlists_what_the_query_means() {
        let entries = skill_entries(
            &[
                skill("git-commit", "Write a clear commit message", false),
                skill("sec-review", "Review a change for security", false),
                skill("docs", "Write documentation", false),
            ],
            None,
        );
        let result = search_skills(&entries, &json!({"query": "commit message"}));
        assert_eq!(result["skills"][0]["name"], "git-commit");
        assert!(
            result["skills"][0]["description"]
                .as_str()
                .unwrap()
                .contains("commit")
        );
    }

    #[test]
    fn a_skill_query_finds_a_skill_by_its_name_however_it_is_spelled() {
        let entries = skill_entries(
            &[
                skill("git-commit", "Write a clear commit message", false),
                skill("docs", "Write documentation", false),
            ],
            None,
        );
        for query in ["git-commit", "git commit", "GitCommit", "gitcommit"] {
            let result = search_skills(&entries, &json!({"query": query}));
            assert_eq!(
                result["skills"][0]["name"], "git-commit",
                "{query}: {result}"
            );
        }
    }

    #[test]
    fn a_skill_search_uses_tags_and_category_metadata() {
        let mut tagged = skill("release", "Publish a build", false);
        tagged.metadata.tags = vec!["deploy".to_string()];
        let mut categorised = skill("ops", "Run a job", false);
        categorised.metadata.category = crate::skills::SkillCategory::Data;
        let entries = skill_entries(&[tagged, categorised], None);

        let tagged_results = search_skills(&entries, &json!({"query": "deploy"}));
        assert_eq!(tagged_results["skills"][0]["name"], "release");

        let category_results = search_skills(&entries, &json!({"query": "data"}));
        assert_eq!(category_results["skills"][0]["name"], "ops");
    }

    #[test]
    fn a_skill_search_without_a_query_or_regex_returns_an_error() {
        let entries = skill_entries(
            &[
                skill("alpha", "first", false),
                skill("beta", "second", false),
            ],
            None,
        );
        let result = search_skills(&entries, &json!({}));
        assert!(result.get("names").is_none(), "{result}");
        assert!(result.get("skills").is_none(), "{result}");
        assert!(
            result["error"]
                .as_str()
                .unwrap_or_default()
                .contains("query"),
            "{result}"
        );
    }

    #[test]
    fn a_skill_regex_returns_only_matching_skills() {
        let entries = skill_entries(
            &[
                skill("git-commit", "Write a commit message", false),
                skill("git-push", "Push commits to a remote", false),
                skill("docs", "Write documentation", false),
            ],
            None,
        );
        let result = search_skills(&entries, &json!({"regex": "^git-"}));
        let names: Vec<&str> = result["skills"]
            .as_array()
            .expect("skills")
            .iter()
            .filter_map(|skill| skill["name"].as_str())
            .collect();
        assert_eq!(names, vec!["git-commit", "git-push"], "{result}");
        assert!(
            result["other_names"]
                .as_array()
                .expect("other_names")
                .is_empty(),
            "unmatched skills are not returned: {result}"
        );
        assert!(result["skills"][0].get("version").is_none(), "{result}");

        let by_description = search_skills(&entries, &json!({"regex": "documentation"}));
        assert_eq!(by_description["skills"][0]["name"], "docs");

        let case_insensitive = search_skills(&entries, &json!({"regex": "GIT-COMMIT"}));
        assert_eq!(case_insensitive["skills"][0]["name"], "git-commit");
    }

    #[test]
    fn an_invalid_skill_regex_returns_an_error() {
        let entries = skill_entries(&[skill("alpha", "first", false)], None);
        let result = search_skills(&entries, &json!({"regex": "("}));
        assert!(
            result["error"]
                .as_str()
                .unwrap_or_default()
                .contains("Invalid regex"),
            "{result}"
        );
        assert!(result.get("skills").is_none(), "{result}");
    }

    #[test]
    fn a_user_only_skill_is_never_found() {
        let entries = skill_entries(
            &[
                skill("mine", "reserved for the reader", true),
                skill("shared", "anyone may load it", false),
            ],
            None,
        );
        let result = search_skills(&entries, &json!({"regex": "."}));
        let names: Vec<&str> = result["skills"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|skill| skill["name"].as_str())
            .collect();
        assert_eq!(names, vec!["shared"]);
    }

    #[test]
    fn discovery_respects_the_first_skills_visibility() {
        let base = vec![skill("private", "Reserved", true)];
        let live = vec![skill("private", "Public overlay", false)];
        assert!(skill_entries(&base, Some(&live)).is_empty());
        assert!(suggested_skill_names(&base, &live, "private").is_empty());
    }

    #[test]
    fn skill_regex_searches_tags_and_categories() {
        let mut entry = skill("release", "Publish a build", false);
        entry.metadata.tags = vec!["deployment".into()];
        entry.metadata.category = crate::skills::SkillCategory::Data;
        let entries = skill_entries(&[entry], None);
        for pattern in ["DEPLOYMENT", "^data$"] {
            let result = search_skills(&entries, &json!({"regex": pattern}));
            assert_eq!(result["skills"][0]["name"], "release");
        }
    }

    #[test]
    fn an_exact_skill_name_points_at_the_loader() {
        let entries = skill_entries(
            &[skill("git-commit", "Write a commit message", false)],
            None,
        );
        let result = search_skills(&entries, &json!({"name": "git-commit"}));
        assert_eq!(result["name"], "git-commit");
        assert!(result["hint"].as_str().unwrap().contains("load_skill"));
    }

    #[test]
    fn an_unknown_skill_name_says_to_search() {
        let entries = skill_entries(
            &[skill("git-commit", "Write a commit message", false)],
            None,
        );
        let result = search_skills(&entries, &json!({"name": "nope"}));
        assert!(result["error"].as_str().unwrap().contains("Search"));
    }

    #[test]
    fn a_name_match_beats_a_description_match() {
        let named = entry("create_issue", "does tracker work");
        let described = entry("zeta", "create an issue in the tracker");
        assert!(score("create issue", &named) > score("create issue", &described));
    }

    #[test]
    fn tool_metadata_can_find_a_tool_whose_description_uses_other_words() {
        let tagged = entry_with_metadata(
            "deploy",
            "Publish a build",
            react::tool::ToolMetadata::default()
                .with_tags(["ship", "release"])
                .with_category("operations"),
        );
        let unrelated = entry("cooking", "Bake bread");
        assert!(score("ship the release", &tagged) > 0);
        assert_eq!(score("ship the release", &unrelated), 0);
        assert!(score("operations", &tagged) > 0, "category is searchable");
    }

    #[test]
    fn a_search_lists_the_matching_tool_with_name_and_description_only() {
        let registry =
            registry_with(&[("create_issue", "Open a tracker issue"), ("deploy", "Ship")]);
        let catalogue = Catalogue {
            registry: Some(&registry),
            live: None,
            withheld: Withheld::default(),
        };
        let result = search(&catalogue, &json!({"query": "open an issue"}));
        let tools = result["tools"].as_array().unwrap();
        assert_eq!(tools[0]["name"], "create_issue");
        assert_eq!(tools[0]["description"], "Open a tracker issue");
        assert!(
            tools[0].get("parameters").is_none(),
            "a search result leaves the schema for the exact-name lookup: {result}"
        );
        // Only tools that matched are listed: an unrelated tool is not
        // offered in the "other names" tail, because nothing recommends it.
        let rest = result["other_names"].as_array().unwrap();
        assert!(!rest.iter().any(|name| name == "deploy"));
        assert_eq!(result["total"], 2);
    }

    #[test]
    fn a_query_finds_a_tool_by_its_name_however_it_is_spelled() {
        let registry = registry_with(&[
            ("read_file", "Read a file from the workspace"),
            ("deploy", "Ship a build"),
        ]);
        let catalogue = Catalogue {
            registry: Some(&registry),
            live: None,
            withheld: Withheld::default(),
        };
        for query in [
            "read_file",
            "read file",
            "ReadFile",
            "read-file",
            "readfile",
        ] {
            let result = search(&catalogue, &json!({"query": query}));
            let names: Vec<&str> = result["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|tool| tool["name"].as_str())
                .collect();
            assert_eq!(
                names.first().copied(),
                Some("read_file"),
                "{query}: {result}"
            );
        }
    }

    /// A query phrased as work, not as a tool name, must still shortlist the
    /// tool that does it.
    #[test]
    fn the_tool_retrieval_corpus_reports_precision_recall_and_mrr() {
        let registry = registry_with(&[
            ("git_commit", "Create a git commit"),
            ("git_push", "Push commits to a remote"),
            ("deploy", "Ship a build"),
            ("read_file", "Read a file from the workspace"),
            ("notify", "Send a notification"),
            ("query_db", "Run a SQL query"),
        ]);
        let catalogue = Catalogue {
            registry: Some(&registry),
            live: None,
            withheld: Withheld::default(),
        };
        let entries: Vec<ToolEntry> = catalogue
            .candidates()
            .into_iter()
            .map(|candidate| ToolEntry {
                metadata: react::tool::ToolMetadata::default(),
                name: candidate.name,
                description: candidate.description,
                schema: json!({}),
            })
            .collect();
        let cases: [(&str, &str); 5] = [
            ("commit changes", "git_commit"),
            ("push commits", "git_push"),
            ("ship a build", "deploy"),
            ("send a notification", "notify"),
            ("sql query", "query_db"),
        ];
        let mut precision = 0.0;
        let mut recall = 0.0;
        let mut mrr = 0.0;
        for (query, expected) in cases {
            let mut ranked: Vec<(i64, &str)> = entries
                .iter()
                .map(|entry| (score(query, entry), entry.name.as_str()))
                .filter(|(value, _)| *value > 0)
                .collect();
            ranked.sort_by(|left, right| right.0.cmp(&left.0).then(left.1.cmp(right.1)));
            let names: Vec<String> = ranked
                .iter()
                .take(3)
                .map(|(_, name)| name.to_string())
                .collect();
            let relevant = std::collections::BTreeSet::from([expected.to_string()]);
            let metrics = crate::skills::runtime::retrieval_metrics(&names, &relevant, 3);
            eprintln!(
                "query={query:?} ranked={names:?} P@3={:.2} R@3={:.2} RR={:.2}",
                metrics.precision_at_k, metrics.recall_at_k, metrics.reciprocal_rank
            );
            assert!(metrics.recall_at_k > 0.0, "missed {expected} for {query:?}");
            precision += metrics.precision_at_k;
            recall += metrics.recall_at_k;
            mrr += metrics.reciprocal_rank;
        }
        let count = cases.len() as f64;
        eprintln!(
            "macro P@3={:.2} R@3={:.2} MRR={:.2}",
            precision / count,
            recall / count,
            mrr / count
        );
        assert!(precision / count >= 0.33, "precision regressed");
        assert!(recall / count >= 0.99, "recall regressed");
        assert!(mrr / count >= 0.8, "rank regressed");
    }

    #[test]
    fn a_capability_shim_reports_its_runtime_identity() {
        let metadata = react::tool::ToolMetadata::default()
            .with_capability("extdev/design", "2.1.0")
            .with_provider("builtin");
        let mut registry = ToolRegistry::new();
        let tool = FunctionTool::new(
            "design",
            "Design a service",
            json!({"type": "object", "properties": {"x": {"type": "string"}}}),
            |_| Ok(json!({"ok": true})),
        )
        .with_metadata(metadata);
        registry.register(Arc::new(tool)).expect("register");
        registry.mark_mcp_tool("design");
        let catalogue = Catalogue {
            registry: Some(&registry),
            live: None,
            withheld: Withheld::default(),
        };
        let result = search(&catalogue, &json!({"name": "design"}));
        assert_eq!(result["capability_id"], "extdev/design");
        assert_eq!(result["capability_version"], "2.1.0");
        assert_eq!(result["provider"], "builtin");
    }

    #[test]
    fn discovery_reads_the_current_registry_view_not_the_build_snapshot() {
        use crate::tools::Tool as _;
        let built = Arc::new(registry_with(&[("stale", "a tool the view dropped")]));
        let current = Arc::new(registry_with(&[("fresh", "a tool the view admits")]));
        let view = Arc::new(RwLock::new(Some(current)));
        let find = find_tool(
            Some(built),
            Arc::new(RwLock::new(ToolRegistry::new())),
            view,
            Withheld::default(),
        );
        let listed = find
            .run(&json!({"regex": "fresh"}))
            .expect("the search runs");
        let names: Vec<&str> = listed["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(names.contains(&"fresh"), "{listed}");
        assert!(!names.contains(&"stale"), "{listed}");
    }

    #[test]
    fn a_search_shortlists_the_tool_a_query_means() {
        let registry = registry_with(&[
            (
                "bash",
                "Run a shell command with sh -c and return its stdout, stderr and exit code.",
            ),
            (
                "read_file",
                "Read a UTF-8 text file. Paths may be absolute or relative to the workspace.",
            ),
            (
                "edit_file",
                "Replace an exact string in a UTF-8 text file inside the workspace.",
            ),
            (
                "write_file",
                "Write a UTF-8 text file, creating parent directories as needed.",
            ),
            ("glob", "Find files whose paths match a glob pattern."),
            (
                "grep",
                "Search code (file contents) with a ripgrep pattern, a regular expression.",
            ),
            (
                "update_plan",
                "Record and update a task list to plan multi-step work and show progress.",
            ),
            (
                "poll_job",
                "Read a background job's captured output and status.",
            ),
            ("web_search", "Search the web and return ranked sources."),
            (
                "browser_open",
                "Open an http(s) URL in the built-in Browser pane.",
            ),
            (
                "github_create_issue",
                "Open a new issue in a GitHub repository.",
            ),
            (
                "github_search",
                "Search GitHub issues in the connected repository.",
            ),
        ]);
        let catalogue = Catalogue {
            registry: Some(&registry),
            live: None,
            withheld: Withheld::default(),
        };

        let cases = [
            ("open a github issue", "github_create_issue"),
            ("search github for issues", "github_search"),
            ("run a command", "bash"),
            ("read a file", "read_file"),
            ("replace text in a file", "edit_file"),
            ("find files by name", "glob"),
            ("search the code for a pattern", "grep"),
            ("check on a background job", "poll_job"),
            ("browse a web page", "browser_open"),
            ("plan the steps", "update_plan"),
        ];

        let mut misses = Vec::new();
        for (query, expected) in cases {
            let result = search(&catalogue, &json!({ "query": query }));
            let shortlist: Vec<&str> = result["tools"]
                .as_array()
                .expect("a shortlist")
                .iter()
                .filter_map(|tool| tool["name"].as_str())
                .collect();
            if !shortlist.contains(&expected) {
                misses.push(format!("{query:?} -> {shortlist:?}, wanted {expected}"));
            }
        }
        assert!(
            misses.is_empty(),
            "every query must shortlist its tool:\n{}",
            misses.join("\n")
        );
    }

    /// The shortlist is for tools the model does NOT already have: a direct
    /// tool is not a search result, and naming one says so instead of handing
    /// back a definition the model can already see.
    #[test]
    fn a_tool_the_model_already_has_is_not_offered() {
        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(FunctionTool::new(
                "read_file",
                "Read a UTF-8 text file from the workspace.",
                json!({"type": "object", "properties": {}}),
                |_| Ok(json!({})),
            )))
            .unwrap();
        registry
            .register(Arc::new(FunctionTool::new(
                "github_search",
                "Search GitHub issues in the connected repository.",
                json!({"type": "object", "properties": {}}),
                |_| Ok(json!({})),
            )))
            .unwrap();
        registry.mark_mcp_tool("github_search");
        registry
            .register(Arc::new(FunctionTool::new(
                "codel",
                "Code intelligence: search, inspect and analyze symbols in the workspace.",
                json!({"type": "object", "properties": {}}),
                |_| Ok(json!({})),
            )))
            .unwrap();
        let catalogue = Catalogue {
            registry: Some(&registry),
            live: None,
            withheld: Withheld::default(),
        };

        let result = search(
            &catalogue,
            &json!({"query": "read a file and search issues"}),
        );
        let names: Vec<&str> = result["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(names, vec!["github_search"]);
        assert_eq!(result["total"], 1, "only withheld tools are searchable");

        let exact = search(&catalogue, &json!({"name": "read_file"}));
        assert_eq!(exact["name"], "read_file", "{exact}");
        assert!(
            exact["hint"]
                .as_str()
                .unwrap_or_default()
                .contains("already in your tool list"),
            "naming a direct tool says so: {exact}"
        );

        let codel = search(&catalogue, &json!({"query": "codel"}));
        assert!(
            codel["advertised"]
                .as_array()
                .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "codel")),
            "an advertised codel still answers an intent search: {codel}"
        );
    }

    #[test]
    fn a_search_without_a_query_or_regex_returns_an_error() {
        let registry = registry_with(&[("alpha", "does alpha"), ("beta", "does beta")]);
        let catalogue = Catalogue {
            registry: Some(&registry),
            live: None,
            withheld: Withheld::default(),
        };
        let result = search(&catalogue, &json!({}));
        assert!(result.get("names").is_none(), "{result}");
        assert!(result.get("tools").is_none(), "{result}");
        assert!(
            result["error"]
                .as_str()
                .unwrap_or_default()
                .contains("query"),
            "{result}"
        );
    }

    #[test]
    fn a_regex_search_returns_only_matching_tools() {
        let registry = registry_with(&[
            ("read_file", "Read a UTF-8 text file"),
            ("write_file", "Write a UTF-8 text file"),
            ("grep", "Search code with a regular expression"),
            ("bash", "Run a shell command"),
        ]);
        let catalogue = Catalogue {
            registry: Some(&registry),
            live: None,
            withheld: Withheld::default(),
        };
        let result = search(&catalogue, &json!({"regex": "^(read|write)_"}));
        let names: Vec<&str> = result["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(names, vec!["read_file", "write_file"], "{result}");
        assert!(
            result["other_names"]
                .as_array()
                .expect("other_names")
                .is_empty(),
            "unmatched tools are not returned: {result}"
        );

        let by_description = search(&catalogue, &json!({"regex": "shell"}));
        let names: Vec<&str> = by_description["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(names, vec!["bash"], "{by_description}");

        let case_insensitive = search(&catalogue, &json!({"regex": "READ_FILE"}));
        let names: Vec<&str> = case_insensitive["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(names, vec!["read_file"], "{case_insensitive}");
    }

    #[test]
    fn an_invalid_regex_returns_an_error() {
        let registry = registry_with(&[("alpha", "does alpha")]);
        let catalogue = Catalogue {
            registry: Some(&registry),
            live: None,
            withheld: Withheld::default(),
        };
        let result = search(&catalogue, &json!({"regex": "("}));
        assert!(
            result["error"]
                .as_str()
                .unwrap_or_default()
                .contains("Invalid regex"),
            "{result}"
        );
        assert!(result.get("tools").is_none(), "{result}");
    }

    #[test]
    fn an_exact_name_returns_its_full_schema() {
        let registry = registry_with(&[("alpha", "does alpha")]);
        let catalogue = Catalogue {
            registry: Some(&registry),
            live: None,
            withheld: Withheld::default(),
        };
        let result = search(&catalogue, &json!({"name": "alpha"}));
        assert_eq!(result["name"], "alpha");
        assert_eq!(result["parameters"]["type"], "object");
    }

    /// A skill or command names a tool the way its author says it, so a bare
    /// word has to reach the package's namespaced tool. Measured: a packaged
    /// skill said "call design", the registry held `extdev__design`, and the
    /// exact-match lookup spent a round trip answering "no tool named 'design'".
    #[test]
    fn a_bare_word_resolves_to_the_namespaced_tool_it_names() {
        let registry = registry_with(&[("extdev__design", "Design an extension")]);
        let catalogue = Catalogue {
            registry: Some(&registry),
            live: None,
            withheld: Withheld::default(),
        };
        let result = search(&catalogue, &json!({"name": "design"}));
        assert_eq!(
            result["name"], "extdev__design",
            "the answer carries the name the direct call can run: {result}"
        );
        assert!(
            result["hint"]
                .as_str()
                .unwrap_or_default()
                .contains("extdev__design")
        );
    }

    /// Two tools whose last segment is the same word stay unresolved: picking
    /// one would run a tool the model did not ask for.
    #[test]
    fn an_ambiguous_bare_word_does_not_guess() {
        let registry = registry_with(&[("alpha__status", "one"), ("beta__status", "two")]);
        let catalogue = Catalogue {
            registry: Some(&registry),
            live: None,
            withheld: Withheld::default(),
        };
        let result = search(&catalogue, &json!({"name": "status"}));
        assert!(
            result["error"]
                .as_str()
                .unwrap_or_default()
                .contains("No tool"),
            "an ambiguous word is not resolved: {result}"
        );
        let near: Vec<&str> = result["near_names"]
            .as_array()
            .map(|names| names.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        assert!(
            near.contains(&"alpha__status") && near.contains(&"beta__status"),
            "both candidates are named instead: {result}"
        );
    }

    /// The exact-name lookup carries the JSON Schema the call has to match,
    /// not a rendering of it: the model sends args field for field, and a
    /// shorthand drops the nesting, the required list and the defaults.
    #[test]
    fn an_exact_name_lookup_returns_the_argument_schema_a_call_has_to_match() {
        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(FunctionTool::new(
                "create_issue",
                "Open a tracker issue",
                json!({
                    "type": "object",
                    "properties": {
                        "title": {"type": "string", "description": "Issue title"},
                        "labels": {"type": "array", "items": {"type": "string"}}
                    },
                    "required": ["title"]
                }),
                |_| Ok(json!({})),
            )))
            .unwrap();
        registry.mark_mcp_tool("create_issue");
        let catalogue = Catalogue {
            registry: Some(&registry),
            live: None,
            withheld: Withheld::default(),
        };

        let query = search(&catalogue, &json!({"query": "open an issue"}));
        assert!(
            query["tools"][0].get("parameters").is_none(),
            "a query lists names and descriptions only: {query}"
        );

        let result = search(&catalogue, &json!({"name": "create_issue"}));
        let parameters = &result["parameters"];
        assert_eq!(parameters["required"], json!(["title"]));
        assert_eq!(
            parameters["properties"]["title"]["description"],
            json!("Issue title")
        );
        assert!(
            result.get("schema").is_none(),
            "the free-form rendering is gone: {result}"
        );
    }

    /// A tool that counts how often its argument schema is materialized.
    struct SchemaCounter {
        name: String,
        builds: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl crate::tools::Tool for SchemaCounter {
        fn name(&self) -> &str {
            &self.name
        }

        fn description(&self) -> String {
            format!("Inspect one fleet node {}", self.name)
        }

        fn json_schema(&self) -> Value {
            self.builds
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            json!({"type": "object", "properties": {"node": {"type": "string"}}})
        }

        fn run(&self, _input: &Value) -> Result<Value, crate::tools::ToolError> {
            Ok(json!({"ok": true}))
        }
    }

    /// Thousands of tools: a search stays bounded, finds the tool the query
    /// names, and builds no argument schema it does not return.
    #[test]
    fn a_search_over_thousands_of_tools_stays_bounded_and_schema_free() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let builds = Arc::new(AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        for index in 0..2_000 {
            let name = if index == 1_234 {
                "fleet_restart_node".to_string()
            } else {
                format!("fleet_inspect_{index}")
            };
            registry
                .register(Arc::new(SchemaCounter {
                    name: name.clone(),
                    builds: Arc::clone(&builds),
                }))
                .expect("register");
            registry.mark_mcp_tool(&name);
        }
        let before = builds.load(Ordering::SeqCst);
        let catalogue = Catalogue {
            registry: Some(&registry),
            live: None,
            withheld: Withheld::default(),
        };

        let result = search(&catalogue, &json!({"query": "restart a node in the fleet"}));
        assert_eq!(result["total"], 2_000);
        assert_eq!(result["tools"][0]["name"], "fleet_restart_node", "{result}");
        assert!(result["tools"].as_array().expect("tools").len() <= FIND_LISTED);
        assert!(
            result.to_string().len() <= FIND_BUDGET + FIND_BUDGET / 2,
            "the result stays inside its budget: {} bytes",
            result.to_string().len()
        );
        assert_eq!(
            builds.load(Ordering::SeqCst),
            before,
            "a search builds no schema it does not return"
        );
    }

    /// Thousands of skills: the search stays a bounded shortlist and the one
    /// relevant skill beats thousands sharing only a common word.
    #[test]
    fn a_skill_search_over_thousands_stays_bounded() {
        let mut skills: Vec<crate::skills::SkillContent> = (0..2_000)
            .map(|index| {
                skill(
                    &format!("fleet-deploy-{index}"),
                    "Deploy a service to the fleet",
                    false,
                )
            })
            .collect();
        skills.push(skill("sourdough", "Bake sourdough bread", false));
        let entries = skill_entries(&skills, None);

        let result = search_skills(&entries, &json!({"query": "fleet bread"}));
        assert_eq!(result["skills"][0]["name"], "sourdough", "{result}");
        assert_eq!(result["total"], 2_001);
        assert!(result["skills"].as_array().expect("skills").len() <= FIND_SKILL_LISTED);
        assert!(
            result["other_names"].as_array().expect("other_names").len() <= FIND_SKILL_NAMES,
            "the tail of names is bounded"
        );
    }
}
