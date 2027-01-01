//! Per-turn selection over the filtered MCP tools a host has already provided.
//! Only the next model request sees a new selection. No remote call happens here.
use std::{cmp::Reverse, path::Path, sync::Mutex};

use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    Action,
    tools::{AgentTool, ToolContext, ToolOutcome, ToolPlan, openai_schemas},
    turn::threads::estimate_tokens,
    util::{cut, lock},
};

const MAX_ACTIVE: usize = 16;
const MAX_PAGE: usize = 8;

/// When to offer a local search function in place of the full MCP catalog.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ToolSearch {
    /// Defer more than 16 tools or schemas over 10% of the model's context.
    #[default]
    Auto,
    /// Defer even a single tool. No search function if the catalog is empty.
    Always,
    /// Give the model all the tools up front.
    Off,
}

struct Entry<'a> {
    tool: &'a dyn AgentTool,
    name: String,
    description: String,
    weight: u64,
}

impl Entry<'_> {
    fn score(&self, query: &str, terms: &[&str]) -> usize {
        if query == "*" {
            return 1;
        }
        if self.name == query {
            return usize::MAX;
        }
        // Prefer tools matching more terms, then matches in the alias (which
        // includes the server name), then matches in the description.
        let mut hits = 0;
        let mut names = 0;
        for term in terms {
            if self.name.contains(term) {
                hits += 1;
                names += 1;
            } else if self.description.contains(term) {
                hits += 1;
            }
        }
        hits * (terms.len() + 1) + names
    }
}

#[derive(Default)]
struct Selection {
    /// The tools that are loaded, the latest found first: the last of them goes first when room is short.
    recent: Vec<usize>,
    /// The same tools in the order the model is sent them.
    sent: Vec<usize>,
    changed: bool,
}

pub(crate) struct Search<'a> {
    catalog: Vec<Entry<'a>>,
    budget: u64,
    selection: Mutex<Selection>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    query: String,
    limit: Option<usize>,
    #[serde(default)]
    offset: usize,
}

impl<'a> Search<'a> {
    pub fn new(mode: ToolSearch, tools: &[&'a dyn AgentTool], window: u64) -> Result<Option<Self>> {
        if mode == ToolSearch::Off {
            return Ok(None);
        }
        let mut catalog = Vec::new();
        let mut total = 0;
        for &tool in tools {
            if !tool.deferrable() {
                continue;
            }
            // As it is sent to the model, and so as the turn counts the tools it sends.
            let weight = estimate_tokens(&[openai_schemas(&[tool])]);
            total += weight;
            catalog.push(Entry {
                tool,
                name: tool.name().to_lowercase(),
                description: tool.description().to_lowercase(),
                weight,
            });
        }
        if catalog.is_empty() || (mode == ToolSearch::Auto && catalog.len() <= MAX_ACTIVE && total <= window / 10) {
            return Ok(None);
        }
        ensure!(!tools.iter().any(|t| t.name() == "search_tools"), "search_tools is reserved during MCP tool search");
        Ok(Some(Self { catalog, budget: window / 5, selection: Mutex::default() }))
    }

    /// Apply changes only between batches. Guessed names in the same response
    /// as a search cannot bypass discovery or the original tool's approval.
    pub fn take_update(&self) -> Option<Vec<&'a dyn AgentTool>> {
        let mut state = lock(&self.selection);
        std::mem::take(&mut state.changed).then(|| state.sent.iter().map(|&i| self.catalog[i].tool).collect())
    }

    fn find(&self, args: &Value) -> Result<String> {
        let Query { query, limit, offset } = serde_json::from_value(args.clone())?;
        let limit = limit.unwrap_or(4);
        ensure!((1..=MAX_PAGE).contains(&limit), "limit must be 1 to {MAX_PAGE}");
        ensure!((1..=128).contains(&query.chars().count()), "query must be 1 to 128 characters");
        let query = query.trim().to_lowercase();
        let terms: Vec<_> = query.split(|c: char| !c.is_alphanumeric()).filter(|s| !s.is_empty()).collect();
        ensure!(query == "*" || !terms.is_empty(), "Use keywords, a tool alias or *");
        let mut matches = Vec::new();
        for (i, entry) in self.catalog.iter().enumerate() {
            let score = entry.score(&query, &terms);
            if score > 0 {
                matches.push((Reverse(score), entry.tool.name(), i));
            }
        }
        matches.sort_unstable();
        let total = matches.len();
        let mut selected = Vec::new();
        let mut omitted = Vec::new();
        let mut left = self.budget;
        for &(_, name, i) in matches.iter().skip(offset).take(limit) {
            let weight = self.catalog[i].weight;
            if weight > left {
                omitted.push(name);
                continue;
            }
            selected.push(i);
            left -= weight;
        }
        let loaded: Vec<_> = selected
            .iter()
            .map(|&i| {
                let tool = self.catalog[i].tool;
                json!({"name":tool.name(),"description":cut(tool.description(),160)})
            })
            .collect();
        let mut state = lock(&self.selection);
        // Recent matches have priority. Keep previous tools while they fit.
        for &i in &state.recent {
            let weight = self.catalog[i].weight;
            if selected.len() < MAX_ACTIVE && weight <= left && !selected.contains(&i) {
                selected.push(i);
                left -= weight;
            }
        }
        // A tool that stays keeps its place, and the new ones follow. The same tools are then the
        // same request, and a server keeps what it cached of the request up to the first new tool.
        let mut sent: Vec<_> = state.sent.iter().copied().filter(|i| selected.contains(i)).collect();
        sent.extend(selected.iter().copied().filter(|i| !state.sent.contains(i)));
        state.changed |= state.sent != sent;
        state.sent = sent;
        state.recent = selected;
        let next = offset.saturating_add(limit);
        Ok(json!({"loaded":loaded,"total_matches":total,
            "next_offset":(next<total).then_some(next),"over_schema_budget":omitted})
        .to_string())
    }
}

impl AgentTool for Search<'_> {
    fn name(&self) -> &str {
        "search_tools"
    }

    fn description(&self) -> &str {
        "Find MCP tools by server, name, or description keywords. Use * to browse. Matching tools become callable on the next step. Use a narrow query for tools omitted due to budget."
    }

    fn parameters(&self) -> Value {
        json!({"type":"object","required":["query"],"additionalProperties":false,
        "properties":{
            "query":{"type":"string","minLength":1,"maxLength":128},
            "limit":{"type":"integer","minimum":1,"maximum":MAX_PAGE,"default":4},
            "offset":{"type":"integer","minimum":0,"default":0}
        }})
    }

    fn describe(&self, args: &Value, _: &Path) -> ToolPlan {
        let query = cut(&args["query"].to_string(), 128);
        ToolPlan {
            summary: trf!("Search MCP tools {query}", "搜尋 MCP 工具 {query}"),
            detail: String::new(),
            action: Action::Tool { source: "wnk-harness".into(), name: self.name().into() },
        }
    }

    // A lookup in the tools the host already gave. Each call of a match is asked about as its own tool.
    fn needs_approval(&self) -> bool {
        false
    }

    fn execute(&self, args: &Value, _: &ToolContext<'_>) -> ToolOutcome {
        match self.find(args) {
            Ok(output) => ToolOutcome { output, failed: false },
            Err(error) => ToolOutcome::failed(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Cancel,
        mcp::tests::{open, settings},
    };
    use std::sync::Arc;

    #[test]
    fn filtered_tools_stay_hidden_and_recent_matches_fit_the_window() {
        let dir = crate::test_temp::case();
        let text = settings("catalog") + "disabled_tools = ['private']\n";
        let connection = Arc::new(open(&text, dir.path()).unwrap());
        let tools = connection.agent_tools(&mut Default::default());
        let all: Vec<_> = tools.iter().map(|t| t.as_ref()).collect();
        let small = &all[..2];
        let window = 32768;
        assert!(Search::new(ToolSearch::Off, &all, window).unwrap().is_none());
        assert!(Search::new(ToolSearch::Always, &[], window).unwrap().is_none());
        assert!(Search::new(ToolSearch::Auto, small, window).unwrap().is_none());
        assert!(Search::new(ToolSearch::Always, small, window).unwrap().is_some());
        let ctx = ToolContext { workspace: dir.path(), temp_dir: None, cancel: &Cancel::new(), writer: None };
        let search = Search::new(ToolSearch::Auto, &all, window).unwrap().unwrap();
        let find = |args| -> Value { serde_json::from_str(&search.find(&args).unwrap()).unwrap() };
        assert_eq!(find(json!({"query":"private"}))["total_matches"], 0);
        assert!(search.take_update().is_none());
        let page = find(json!({"query":"*","limit":8}));
        assert_eq!(page["total_matches"], 41);
        assert_eq!(page["next_offset"], 8);
        assert_eq!(search.take_update().unwrap().len(), 8);
        for offset in [8, 16] {
            find(json!({"query":"*","offset":offset,"limit":8}));
            let active = search.take_update().unwrap();
            assert_eq!(active.len(), 16);
            if offset == 16 {
                assert!(!active.iter().any(|t| t.name() == "demo__create_ticket"));
            }
        }
        assert_eq!(find(json!({"query":"DEMO__LOOKUP_33","limit":1}))["loaded"][0]["name"], "demo__lookup_33");
        for args in [json!({"query":""}), json!({"query":"a","offset":-1}), json!({"query":"*","limit":9})] {
            assert!(search.execute(&args, &ctx).failed);
        }
        let tiny = Search::new(ToolSearch::Auto, small, 80).unwrap().unwrap();
        let result: Value = serde_json::from_str(&tiny.find(&json!({"query":"*"})).unwrap()).unwrap();
        assert_eq!(result["over_schema_budget"].as_array().unwrap().len(), 2);
        assert!(tiny.take_update().is_none());
        assert!(!std::fs::read_to_string(dir.path().join("trace")).unwrap().contains("tools/call"));
    }

    #[test]
    fn a_tool_that_stays_keeps_its_place_and_the_same_tools_are_no_change() {
        let dir = crate::test_temp::case();
        let connection = Arc::new(open(&settings("catalog"), dir.path()).unwrap());
        let tools = connection.agent_tools(&mut Default::default());
        let all: Vec<_> = tools.iter().map(|t| t.as_ref()).collect();
        let search = Search::new(ToolSearch::Auto, &all, 32768).unwrap().unwrap();
        let loaded = |name: &str| {
            search.find(&json!({"query":name,"limit":1})).unwrap();
            search.take_update().map(|tools| tools.iter().map(|t| t.name().to_owned()).collect::<Vec<_>>())
        };
        assert_eq!(loaded("demo__lookup_01").unwrap(), ["demo__lookup_01"]);
        assert_eq!(loaded("demo__lookup_02").unwrap(), ["demo__lookup_01", "demo__lookup_02"]);
        // Found again: the model is sent the tools it already has, in the order it has them.
        assert_eq!(loaded("demo__lookup_01"), None);
    }
}
