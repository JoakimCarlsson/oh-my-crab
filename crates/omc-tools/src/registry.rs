//! The registry that maps tool names to implementations.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::Value;

use crate::coerce::{coerce, prepare};
use crate::deferral::{MCP_PREFIX, server_of, spec_tokens};
use crate::tools::{
    AstEdit, AstGrep, Bash, DependencyAudit, Edit, Eval, GitHub, Glob, Grep, LOAD_TOOLS, LoadTools,
    Lsp, Read, WebSearch, Write,
};
use crate::{Deferral, Jobs, Languages, Sandbox, Spill, Tool, ToolError, ToolOutput};

/// A set of tools addressable by name.
#[derive(Clone, Default)]
pub struct Registry {
    /// The tools, keyed and ordered by name.
    tools: BTreeMap<&'static str, Arc<dyn Tool>>,
    /// The names of the tools left out of the tool list until the model looks them up with `load_tools`.
    deferred: BTreeSet<&'static str>,
    /// Where tool output too long to show is saved whole: the sandbox's folder for a registry of built-in tools.
    spill: Spill,
}

impl Registry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Where tool output too long to show is saved whole, which anything made from these tools saves its own long output in too.
    pub fn spill(&self) -> &Spill {
        &self.spill
    }

    /// Creates a registry holding every built-in tool, confined to `root`.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Io`] when `root` cannot be canonicalized.
    pub fn builtin(root: impl AsRef<std::path::Path>) -> Result<Self, ToolError> {
        Self::builtin_with(root, None)
    }

    /// Creates a registry holding every built-in tool, confined to `root`, in which `bash` can start background runs in `jobs` when they are given.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Io`] when `root` cannot be canonicalized.
    pub fn builtin_with(
        root: impl AsRef<std::path::Path>,
        jobs: Option<Arc<Jobs>>,
    ) -> Result<Self, ToolError> {
        Self::builtin_in(root, jobs, Languages::default())
    }

    /// Creates a registry holding every built-in tool, confined to `root`, in which `bash` can start background runs in `jobs` when they are given, and `edit` and `write` have the files they write formatted by `languages` and report what it says is wrong with them.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Io`] when `root` cannot be canonicalized.
    pub fn builtin_in(
        root: impl AsRef<std::path::Path>,
        jobs: Option<Arc<Jobs>>,
        languages: Languages,
    ) -> Result<Self, ToolError> {
        Ok(Self::builtin_for(Sandbox::new(root)?, jobs, languages))
    }

    /// Creates a registry holding every built-in tool, confined to `sandbox` and saving long output where it says, in which `bash` can start background runs in `jobs` when they are given, and `edit` and `write` have the files they write formatted by `languages` and report what it says is wrong with them.
    pub fn builtin_for(sandbox: Sandbox, jobs: Option<Arc<Jobs>>, languages: Languages) -> Self {
        let mut registry = Self::new();
        registry.spill = sandbox.spill().clone();
        registry.register(Read::new(sandbox.clone()));
        registry.register(Grep::new(sandbox.clone()));
        registry.register(Glob::new(sandbox.clone()));
        registry.register(AstGrep::new(sandbox.clone()));
        registry.register(match jobs {
            Some(jobs) => Bash::with_jobs(sandbox.clone(), jobs),
            None => Bash::new(sandbox.clone()),
        });
        registry.register(Edit::with_languages(sandbox.clone(), languages.clone()));
        registry.register(AstEdit::new(sandbox.clone()));
        registry.register(Eval::new(sandbox.clone()));
        registry.register(Lsp::new(sandbox.clone(), languages.clone()));
        registry.register(GitHub::new(&sandbox));
        registry.register(DependencyAudit::new(sandbox.clone()));
        registry.register(Write::with_languages(sandbox, languages));
        registry.register(WebSearch::new());
        registry
    }

    /// Adds `tool`, replacing any tool with the same name.
    pub fn register(&mut self, tool: impl Tool + 'static) {
        self.tools.insert(tool.name(), Arc::new(tool));
    }

    /// Adds a tool that is already shared, replacing any tool with the same name.
    pub fn register_shared(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.name(), tool);
    }

    /// Takes the tool called `name` out, when it is registered.
    pub fn remove(&mut self, name: &str) {
        self.tools.remove(name);
    }

    /// Leaves the tools `deferral` names out of the tool list until the model looks them up; they stay registered and run like any other when called.
    ///
    /// When `deferral` is the default, the tool-server tools are left out too, a whole server at a time, the heaviest first and by name among equals, until those still on the list weigh no more than [`crate::MCP_SPEC_BUDGET`] tokens together, as [`Registry::mcp_tokens`] counts them; lighter servers stay on the list.
    ///
    /// [`Registry::fitted`] then gives the registry the `load_tools` tool that names them and hands over their schemas.
    pub fn defer(&mut self, deferral: &Deferral) {
        let mut names: Vec<&'static str> = self
            .tools
            .keys()
            .copied()
            .filter(|name| deferral.defers(name))
            .collect();
        if let Some(budget) = deferral.budget() {
            names.extend(self.servers_over(budget, &names));
        }
        self.deferred.extend(names);
    }

    /// The tool-server tools of the servers to leave out so that the ones still on the tool list, not counting those already left out or in `hidden`, weigh no more than `budget` tokens: whole servers, heaviest first, ties by name.
    fn servers_over(&self, budget: usize, hidden: &[&'static str]) -> Vec<&'static str> {
        let mut servers: BTreeMap<&str, (usize, Vec<&'static str>)> = BTreeMap::new();
        for (name, tool) in &self.tools {
            if name.starts_with(MCP_PREFIX)
                && !self.deferred.contains(name)
                && !hidden.contains(name)
            {
                let own = servers.entry(server_of(name).unwrap_or(name)).or_default();
                own.0 += spec_tokens(tool.as_ref());
                own.1.push(name);
            }
        }
        let mut left: usize = servers.values().map(|own| own.0).sum();
        let mut heaviest: Vec<(&str, (usize, Vec<&'static str>))> = servers.into_iter().collect();
        heaviest.sort_by(|a, b| b.1.0.cmp(&a.1.0).then(a.0.cmp(b.0)));
        let mut over = Vec::new();
        for (_, (weight, tools)) in heaviest {
            if left <= budget {
                break;
            }
            left -= weight;
            over.extend(tools);
        }
        over
    }

    /// The estimated tokens the specifications of the registered tool-server tools take in a request, hidden ones included.
    pub fn mcp_tokens(&self) -> usize {
        self.tools
            .iter()
            .filter(|(name, _)| name.starts_with(MCP_PREFIX))
            .map(|(_, tool)| spec_tokens(tool.as_ref()))
            .sum()
    }

    /// The estimated tokens the specifications of the tools on the tool list take in a request, `load_tools` included: those not left out until looked up.
    pub fn offered_tokens(&self) -> usize {
        self.offered().map(|tool| spec_tokens(tool.as_ref())).sum()
    }

    /// Leaves the tool called `name` out of the tool list until the model looks it up, when it is registered.
    pub fn defer_named(&mut self, name: &str) {
        if let Some((name, _)) = self.tools.get_key_value(name) {
            self.deferred.insert(*name);
        }
    }

    /// Puts the tool called `name` on the tool list again, when it was left out until looked up.
    pub fn offer_named(&mut self, name: &str) {
        self.deferred.remove(name);
    }

    /// Whether the tool called `name` is registered and left out of the tool list until looked up.
    pub fn is_deferred(&self, name: &str) -> bool {
        self.deferred.contains(name) && self.tools.contains_key(name)
    }

    /// The description and schema of the tool called `name` as `load_tools` hands them over, when the tool is registered and left out of the tool list until looked up.
    pub fn hidden_spec(&self, name: &str) -> Option<String> {
        let tool = self
            .tools
            .get(name)
            .filter(|_| self.deferred.contains(name))?;
        Some(crate::spec_text(
            tool.name(),
            tool.description(),
            &tool.schema(),
        ))
    }

    /// Whether any registered tool is left out of the tool list until looked up.
    pub fn has_deferred(&self) -> bool {
        self.deferred
            .iter()
            .any(|name| self.tools.contains_key(name))
    }

    /// Iterates over the tools on the tool list, the ones not left out until looked up, in name order.
    pub fn offered(&self) -> impl Iterator<Item = &Arc<dyn Tool>> {
        self.tools
            .iter()
            .filter(|(name, _)| !self.deferred.contains(*name))
            .map(|(_, tool)| tool)
    }

    /// A registry with only the tools that satisfy `keep`.
    pub fn filtered(&self, keep: impl Fn(&dyn Tool) -> bool) -> Self {
        Self {
            tools: self
                .tools
                .iter()
                .filter(|(_, tool)| keep(tool.as_ref()))
                .map(|(name, tool)| (*name, tool.clone()))
                .collect(),
            deferred: self.deferred.clone(),
            spill: self.spill.clone(),
        }
    }

    /// A registry in which every tool that can start background runs is replaced by a copy that cannot.
    pub fn foreground(&self) -> Self {
        Self {
            tools: self
                .tools
                .iter()
                .map(|(name, tool)| (*name, tool.foreground().unwrap_or_else(|| tool.clone())))
                .collect(),
            deferred: self.deferred.clone(),
            spill: self.spill.clone(),
        }
    }

    /// The same registry with every tool that depends on what else the agent has replaced by its copy made for the tools here, and with a `load_tools` tool naming the tools left out of the tool list when there are any, or without one when there are none.
    pub fn fitted(&self) -> Self {
        let mut fitted = Self {
            tools: self
                .tools
                .iter()
                .map(|(name, tool)| (*name, tool.fitted(self).unwrap_or_else(|| tool.clone())))
                .collect(),
            deferred: self.deferred.clone(),
            spill: self.spill.clone(),
        };
        fitted.remove(LOAD_TOOLS);
        if fitted.has_deferred() {
            let lookup = LoadTools::listing(&fitted);
            fitted.register(lookup);
        }
        fitted
    }

    /// A registry with only the tools that never change anything, and the copies that only look of the tools that change something in some calls only.
    pub fn read_only(&self) -> Self {
        Self {
            tools: self
                .tools
                .iter()
                .filter_map(|(name, tool)| {
                    if tool.read_only() {
                        Some((*name, tool.clone()))
                    } else {
                        tool.looking().map(|looking| (*name, looking))
                    }
                })
                .collect(),
            deferred: self.deferred.clone(),
            spill: self.spill.clone(),
        }
    }

    /// A registry for an agent marked read-only: the tools that never change anything, the read-only copies of the tools that have one for such agents, such as `bash` running only commands that cannot change anything, and the copies that only look of the rest that have one.
    pub fn confined(&self) -> Self {
        Self {
            tools: self
                .tools
                .iter()
                .filter_map(|(name, tool)| {
                    if tool.read_only() {
                        Some((*name, tool.clone()))
                    } else {
                        tool.confined()
                            .or_else(|| tool.looking())
                            .map(|copy| (*name, copy))
                    }
                })
                .collect(),
            deferred: self.deferred.clone(),
            spill: self.spill.clone(),
        }
    }

    /// The names of the registered tools, in name order.
    pub fn names(&self) -> Vec<String> {
        self.tools.keys().map(|name| (*name).to_owned()).collect()
    }

    /// Returns the tool called `name`, if registered.
    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.get(name)
    }

    /// Iterates over the registered tools in name order.
    pub fn iter(&self) -> impl Iterator<Item = &Arc<dyn Tool>> {
        self.tools.values()
    }

    /// Runs the tool called `name` with `args` for the call numbered `id`, after putting the arguments right against the tool's schema and checking them.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Unknown`] when no such tool exists,
    /// [`ToolError::InvalidArguments`] naming every place the arguments break
    /// the schema, or whatever the tool itself fails with.
    pub async fn call_as(
        &self,
        id: &str,
        name: &str,
        args: Value,
    ) -> Result<ToolOutput, ToolError> {
        let (tool, args) = self.prepared(name, args)?;
        tool.call_as(id, args).await
    }

    /// Runs the tool called `name` with `args`, after putting the arguments right against the tool's schema and checking them.
    ///
    /// # Errors
    ///
    /// Same as [`Registry::call_as`].
    pub async fn call(&self, name: &str, args: Value) -> Result<ToolOutput, ToolError> {
        let (tool, args) = self.prepared(name, args)?;
        tool.call(args).await
    }

    /// The tool called `name` and `args` put right against its schema: checked as well, unless the tool checks its arguments itself.
    ///
    /// A caller that shows or approves a call before running it prepares the arguments with this first, so that what is shown and approved is what runs, and then runs the tool with them.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Unknown`] when no such tool exists, and
    /// [`ToolError::InvalidArguments`] when the arguments break the schema.
    pub fn prepared(&self, name: &str, args: Value) -> Result<(&Arc<dyn Tool>, Value), ToolError> {
        let tool = self
            .get(name)
            .ok_or_else(|| ToolError::Unknown(name.to_string()))?;
        let schema = tool.schema();
        let args = if tool.checks_arguments() {
            coerce(&schema, args)
        } else {
            prepare(&schema, args)?
        };
        Ok((tool, args))
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use serde_json::json;

    use super::*;
    use crate::Concurrency;

    /// A tool that echoes its `text` argument.
    struct Echo;

    #[async_trait]
    impl Tool for Echo {
        /// Returns the tool name.
        fn name(&self) -> &'static str {
            "echo"
        }

        /// Returns the tool description.
        fn description(&self) -> &'static str {
            "Echoes text."
        }

        /// Returns an empty object schema.
        fn schema(&self) -> Value {
            json!({ "type": "object" })
        }

        /// Echoes the `text` argument back.
        async fn call(&self, args: Value) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::new(args["text"].as_str().unwrap_or_default()))
        }
    }

    /// Read-only filtering keeps the tools that look and drops those that change things.
    #[test]
    fn read_only_filtering() {
        let registry = Registry::builtin(crate::testutil::scratch("registry-read-only")).unwrap();
        assert_eq!(
            registry.read_only().names(),
            vec![
                "ast_grep",
                "dependency_audit",
                "github",
                "glob",
                "grep",
                "lsp",
                "read",
                "web_search"
            ]
        );
        assert!(registry.read_only().get("lsp").unwrap().read_only());
        assert!(!registry.get("lsp").unwrap().read_only());
        assert_eq!(registry.names().len(), 13);
    }

    /// The tools that only look are shared and the ones that change things exclusive; `lsp` is shared except for the actions that write files.
    #[test]
    fn concurrency_classes() {
        let registry = Registry::builtin(crate::testutil::scratch("registry-concurrency")).unwrap();
        let class = |name: &str, args: Value| registry.get(name).unwrap().concurrency(&args);
        for name in ["read", "grep", "glob", "ast_grep", "web_search"] {
            assert_eq!(class(name, json!({})), Concurrency::Shared, "{name}");
        }
        for name in ["bash", "edit", "write", "ast_edit"] {
            assert_eq!(class(name, json!({})), Concurrency::Exclusive, "{name}");
        }
        assert_eq!(
            class("lsp", json!({"action": "references"})),
            Concurrency::Shared
        );
        assert_eq!(
            class("lsp", json!({"action": "rename", "dry_run": true})),
            Concurrency::Shared
        );
        assert_eq!(
            class("lsp", json!({"action": "rename"})),
            Concurrency::Exclusive
        );
    }

    /// A registered tool runs by name and an unknown name is an error.
    #[tokio::test]
    async fn dispatches_by_name() {
        let mut registry = Registry::new();
        registry.register(Echo);
        let output = registry
            .call("echo", json!({ "text": "hi" }))
            .await
            .unwrap();
        assert_eq!(output.text, "hi");
        let missing = registry.call("nope", json!({})).await;
        assert!(matches!(missing, Err(ToolError::Unknown(_))));
    }

    /// Arguments a model got slightly wrong are put right before a built-in tool sees them, and ones that cannot be put right are turned away naming what is wrong.
    #[tokio::test]
    async fn arguments_are_put_right_or_turned_away() {
        let dir = crate::testutil::scratch("registry-coerce");
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        let registry = Registry::builtin(&dir).unwrap();
        let found = registry
            .call(
                "grep",
                json!({ "pattern": "one", "case_insensitive": "true", "limit": "5", "glob": null }),
            )
            .await
            .unwrap();
        assert!(found.text.contains("a.txt"));
        let Err(ToolError::InvalidArguments(message)) =
            registry.call("grep", json!({ "limit": "lots" })).await
        else {
            panic!("expected the arguments to be turned away");
        };
        assert!(message.contains("args: missing required property `pattern`"));
        assert!(message.contains("args.limit: expected integer, got string"));
    }

    /// A registry of `count` tool-server tools of `bytes` bytes of description each, and the `echo` tool.
    fn served(count: usize, bytes: usize) -> Registry {
        let mut registry = Registry::new();
        registry.register(Echo);
        for name in ["mcp__a__one", "mcp__a__two", "mcp__b__one", "mcp__b__two"]
            .into_iter()
            .take(count)
        {
            registry.register(crate::testutil::Served {
                name,
                description: "d".repeat(bytes),
            });
        }
        registry
    }

    /// Tool-server tools stay on the list while they weigh no more than the budget; over it, whole servers are hidden, the heaviest first and by name among equals, until the rest fits, so that lighter servers stay listed.
    #[test]
    fn the_heaviest_tool_servers_are_hidden_until_the_rest_fits() {
        let mut light = served(2, 9_000);
        light.defer(&Deferral::parse(None));
        assert!(light.mcp_tokens() < crate::MCP_SPEC_BUDGET);
        assert!(!light.has_deferred());
        let mut heavy = served(4, 9_000);
        heavy.defer(&Deferral::parse(None));
        assert!(heavy.mcp_tokens() > crate::MCP_SPEC_BUDGET);
        assert!(heavy.is_deferred("mcp__a__one") && !heavy.is_deferred("mcp__b__two"));
        assert!(!heavy.is_deferred("echo") && !heavy.is_deferred("mcp__b__one"));
        let fitted = heavy.fitted();
        assert!(fitted.get(crate::LOAD_TOOLS).is_some());
        assert!(fitted.offered().any(|tool| tool.name() == "mcp__b__one"));
        let again = {
            let mut once = heavy.clone();
            once.defer(&Deferral::parse(None));
            once.fitted().offered_tokens()
        };
        assert_eq!(again, fitted.offered_tokens());

        let mut uneven = Registry::new();
        for (name, bytes) in [
            ("mcp__big__a", 20_000),
            ("mcp__big__b", 20_000),
            ("mcp__mid__a", 8_000),
            ("mcp__small__a", 1_000),
        ] {
            uneven.register(crate::testutil::Served {
                name,
                description: "d".repeat(bytes),
            });
        }
        uneven.defer(&Deferral::parse(None));
        assert!(uneven.is_deferred("mcp__big__a") && uneven.is_deferred("mcp__big__b"));
        assert!(!uneven.is_deferred("mcp__mid__a") && !uneven.is_deferred("mcp__small__a"));
    }

    /// The variable overrides the weight rule both ways: set to anything, heavy tools stay on the list unless named; named, light ones are hidden.
    #[test]
    fn the_variable_overrides_the_budget_both_ways() {
        for kept in ["default", "none", "", "debug"] {
            let mut heavy = served(4, 9_000);
            heavy.defer(&Deferral::parse(Some(kept)));
            assert!(!heavy.has_deferred(), "{kept}");
        }
        let mut forced = served(2, 100);
        forced.defer(&Deferral::parse(Some("default,mcp__*")));
        assert!(forced.is_deferred("mcp__a__one") && forced.is_deferred("mcp__a__two"));
    }

    /// A tool can be put back on the list after it was hidden.
    #[test]
    fn a_hidden_tool_can_be_offered_again() {
        let mut registry = served(2, 100);
        registry.defer_named("mcp__a__one");
        assert!(registry.is_deferred("mcp__a__one"));
        registry.offer_named("mcp__a__one");
        assert!(!registry.is_deferred("mcp__a__one"));
    }
}
