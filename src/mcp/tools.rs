//! Only names exposed to the model are normalized. The server receives the original name.

use std::{collections::HashSet, path::Path, sync::Arc};

use super::{Connection, Tool};
use crate::{
    Action,
    tools::{AgentTool, ToolContext, ToolOutcome, ToolPlan},
    util::cut,
};
use serde_json::Value;

struct External {
    connection: Arc<Connection>,
    index: usize,
    alias: String,
}

impl External {
    fn tool(&self) -> &Tool {
        &self.connection.tools()[self.index]
    }
}

impl Connection {
    /// Its tools for one turn: hand them to [crate::Engine::start_with]. Reserve native and host
    /// names in `taken` first. The connection stays with whoever else holds it, for the next turn.
    pub fn agent_tools(self: &Arc<Self>, taken: &mut HashSet<String>) -> Vec<Box<dyn AgentTool>> {
        self.tools()
            .iter()
            .enumerate()
            .map(|(index, tool)| {
                let alias = alias(self.name(), &tool.name, taken);
                Box::new(External { connection: self.clone(), index, alias }) as Box<dyn AgentTool>
            })
            .collect()
    }
}

fn alias(server: &str, tool: &str, taken: &mut HashSet<String>) -> String {
    let safe = |name: &str, max: usize| {
        name.chars()
            .take(max)
            .map(|ch| match ch {
                'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' => ch,
                _ => '_',
            })
            .collect::<String>()
    };
    let source = safe(server, 32);
    let base = format!("{source}__{}", safe(tool, 62 - source.len()));
    let mut target = base.clone();
    let mut n = 1;
    while !taken.insert(target.clone()) {
        n += 1;
        let suffix = format!("_{n}");
        target = format!("{}{suffix}", &base[..base.len().min(64 - suffix.len())]);
    }
    target
}

impl AgentTool for External {
    fn name(&self) -> &str {
        &self.alias
    }
    fn description(&self) -> &str {
        &self.tool().description
    }
    fn parameters(&self) -> Value {
        self.tool().schema.clone()
    }

    fn deferrable(&self) -> bool {
        true
    }

    fn describe(&self, args: &Value, _: &Path) -> ToolPlan {
        let source = self.connection.name().to_owned();
        let name = self.tool().name.clone();
        ToolPlan {
            summary: format!("MCP {source} / {name}"),
            detail: cut(&format!("{args:#}"), 2000),
            action: Action::Tool { source, name },
        }
    }

    fn execute(&self, args: &Value, ctx: &ToolContext<'_>) -> ToolOutcome {
        self.execute_with_image(args, ctx).0
    }
    fn execute_with_image(&self, args: &Value, ctx: &ToolContext<'_>) -> (ToolOutcome, Option<Vec<u8>>) {
        self.execute_interactive(args, ctx, true, &mut |_| None)
    }
    fn execute_interactive(
        &self,
        args: &Value,
        ctx: &ToolContext<'_>,
        _: bool,
        interact: &mut dyn FnMut(crate::tools::ToolEvent) -> Option<String>,
    ) -> (ToolOutcome, Option<Vec<u8>>) {
        match self.connection.call_interactive(&self.tool().name, args, ctx.cancel, interact) {
            Ok(result) => result,
            Err(error) => (
                ToolOutcome::failed(format!(
                    "MCP {}: {error}. Check server state before trying again.",
                    self.connection.name()
                )),
                None,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_names_across_tools_servers_and_long_names() {
        let mut taken = HashSet::from(["docs__get".to_owned()]);
        assert_eq!(alias("docs", "get", &mut taken), "docs__get_2");
        assert_eq!(alias("a.b", "test/call", &mut taken), "a_b__test_call");
        assert_eq!(alias("a_b", "test.call", &mut taken), "a_b__test_call_2");
        for _ in 0..12 {
            assert_eq!(alias(&"a".repeat(64), &"b".repeat(90), &mut taken).len(), 64)
        }
    }
}
