//! The system prompt, built from the templates in `prompts/`.

use crate::instructions::blocks;
use crate::template::render;
use crate::{Discovered, Environment, environment_reminder};

/// The main agent's prompt, crab's built-in instructions, which a [`crate::SYSTEM_FILE`] starts as a copy of to change them.
pub const SYSTEM_TEMPLATE: &str = include_str!("prompts/system.md");

/// The parts of the main agent's prompt crab always adds, each with the tag that places it, put at the end of a [`crate::SYSTEM_FILE`] that leaves its tag out.
const KEPT: [(&str, &str); 5] = [
    ("{{runtime}}", "{{runtime}}"),
    ("{{unnamed}}", "{{unnamed}}"),
    ("{{project}}", "{{project}}"),
    ("{{append}}", "{{append}}"),
    ("{{plan}}", "{{plan}}"),
];

/// The skills and the tool inventory, part of the main agent's prompt whether or not its instructions are replaced.
const RUNTIME: &str = include_str!("prompts/runtime.md");

/// What the main agent's prompt says while the conversation has no name.
const UNNAMED: &str = include_str!("prompts/unnamed.md");

/// The prompt of a subagent.
const SUBAGENT: &str = include_str!("prompts/subagent.md");

/// The project and workstation part of both prompts.
const PROJECT: &str = include_str!("prompts/project.md");

/// What the prompt of plan mode adds.
const PLAN: &str = include_str!("prompts/plan.md");

/// What a system prompt is built from.
#[derive(Clone, Copy, Debug)]
pub struct PromptInput<'a> {
    /// The workstation.
    pub environment: &'a Environment,
    /// The instruction files and skills found.
    pub discovered: &'a Discovered,
    /// The names of the tools the agent has, hidden ones among them.
    pub tools: &'a [String],
    /// The names among `tools` that are hidden until the agent loads them with `load_tools`.
    pub hidden: &'a [String],
    /// Whether plan mode is on.
    pub plan: bool,
    /// Whether the conversation has no name yet, which the prompt then asks the agent to give it.
    pub unnamed: bool,
    /// The outline of the working directory from [`crate::workspace_tree`], made once when the conversation started; empty for none.
    pub tree: &'a str,
}

/// The system prompt of the main agent for `input`.
///
/// A [`crate::SYSTEM_FILE`] that was found is a changed copy of [`SYSTEM_TEMPLATE`] and is rendered in its place; the skills, the tool inventory, the project, the [`crate::APPEND_SYSTEM_FILE`] and the rules of plan mode are added at its end when it leaves their tags out, so it changes crab's instructions but never drops them. It holds nothing that changes from day to day, so that the provider's prompt cache keeps it; the date and the branch go to the agent in [`crate::environment_reminder`] instead.
pub fn build_prompt(input: PromptInput<'_>) -> String {
    let flags = flags(input.tools);
    let project = project(&input);
    let skills = skills(input.discovered);
    let plan = if input.plan {
        render(PLAN, &flags_ref(&flags))
    } else {
        String::new()
    };
    let tools = inventory(input.tools, input.hidden);
    let mut vars = flags_ref(&flags);
    vars.extend([("skills", skills.as_str()), ("tools", tools.as_str())]);
    let runtime = render(RUNTIME, &vars);
    let unnamed = if input.unnamed { UNNAMED } else { "" };
    let append = appended(input.discovered);
    vars.extend([
        ("runtime", runtime.as_str()),
        ("unnamed", unnamed),
        ("project", project.as_str()),
        ("append", append.as_str()),
        ("plan", plan.as_str()),
    ]);
    match input.discovered.system.as_ref() {
        Some(file) => render(&completed(&file.content), &vars),
        None => render(SYSTEM_TEMPLATE, &vars),
    }
}

/// `template`, a [`crate::SYSTEM_FILE`], with every part in [`KEPT`] whose tag it leaves out added at its end.
fn completed(template: &str) -> String {
    let mut whole = template.trim().to_owned();
    for (tag, part) in KEPT {
        if !whole.contains(tag) {
            whole.push_str("\n\n");
            whole.push_str(part);
        }
    }
    whole
}

/// The text of the [`crate::APPEND_SYSTEM_FILE`] found, trimmed, followed by the instructions the client gave the conversation, in a section of their own, so that they are told apart from crab's; nothing when there are neither.
fn appended(discovered: &Discovered) -> String {
    let file = discovered
        .append_system
        .as_ref()
        .map_or("", |file| file.content.trim());
    let client = discovered
        .client_system
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| {
            format!(
                "<client-instructions>\nThe client that runs this conversation gave these instructions, which come after crab's own:\n{text}\n</client-instructions>"
            )
        });
    match (file.is_empty(), client) {
        (_, None) => file.to_owned(),
        (true, Some(client)) => client,
        (false, Some(client)) => format!("{file}\n\n{client}"),
    }
}

/// The system prompt of a subagent whose role is `role`, for `input`; a subagent lives for one task, so its prompt carries the date and the branch itself.
///
/// An [`crate::APPEND_SYSTEM_FILE`] that was found goes after the environment; a [`crate::SYSTEM_FILE`] does not apply, since the role takes the place of crab's built-in instructions.
pub fn build_subagent_prompt(input: PromptInput<'_>, role: &str) -> String {
    let flags = flags(input.tools);
    let project = project(&input);
    let environment = environment_reminder(input.environment);
    let append = appended(input.discovered);
    let plan = if input.plan {
        render(PLAN, &flags_ref(&flags))
    } else {
        String::new()
    };
    let tools = inventory(input.tools, input.hidden);
    let mut vars = flags_ref(&flags);
    vars.extend([
        ("agent", role),
        ("project", project.as_str()),
        ("environment", environment.as_str()),
        ("append", append.as_str()),
        ("plan", plan.as_str()),
        ("tools", tools.as_str()),
    ]);
    render(SUBAGENT, &vars)
}

/// One `has_<tool>` flag for each tool the prompt knows how to talk about, set when `tools` names the tool.
pub(crate) fn flags(tools: &[String]) -> Vec<(String, String)> {
    [
        "read",
        "grep",
        "glob",
        "bash",
        "edit",
        "write",
        "todo",
        "ask",
        "task",
        "script",
        "skill",
        "ast_grep",
        "ast_edit",
        "lsp",
        "remember",
        "memory_search",
        "memory_edit",
        "web_search",
    ]
    .iter()
    .map(|tool| {
        let has = tools.iter().any(|name| name == tool);
        (format!("has_{tool}"), if has { "1" } else { "" }.to_owned())
    })
    .collect()
}

/// `flags` as the pairs the renderer takes.
pub(crate) fn flags_ref(flags: &[(String, String)]) -> Vec<(&str, &str)> {
    flags
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect()
}

/// The rules of plan mode for an agent that has `tools`.
pub(crate) fn plan_rules(tools: &[String]) -> String {
    render(PLAN, &flags_ref(&flags(tools)))
}

/// The list of tools, one to a line, with the `hidden` ones marked as needing `load_tools` first.
pub(crate) fn inventory(tools: &[String], hidden: &[String]) -> String {
    tools
        .iter()
        .map(|tool| {
            if hidden.contains(tool) {
                format!("- `{tool}` (hidden: `load_tools` it first)")
            } else {
                format!("- `{tool}`")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The skills the agent may load, one to a line.
fn skills(discovered: &Discovered) -> String {
    discovered
        .skills
        .iter()
        .filter(|skill| !skill.hidden)
        .map(|skill| format!("- {}: {}", skill.name, skill.description))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The workstation, the outline of the working directory and the instruction files, as the project part of a prompt.
fn project(input: &PromptInput<'_>) -> String {
    let environment = input.environment;
    let directory = environment.directory.display().to_string();
    let rules = blocks(&input.discovered.instructions);
    let extra = input
        .discovered
        .extra_folders
        .iter()
        .map(|folder| folder.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    render(
        PROJECT,
        &[
            ("directory", directory.as_str()),
            ("os", environment.os.as_str()),
            ("model", environment.model.as_deref().unwrap_or_default()),
            ("rules", rules.as_str()),
            ("extra", extra.as_str()),
            ("tree", input.tree),
        ],
    )
}

#[cfg(test)]
/// Tests for the system prompt.
mod tests {
    use super::*;

    /// The inventory marks hidden tools as needing `load_tools` first and lists the others plainly.
    #[test]
    fn inventory_marks_hidden_tools() {
        let tools = ["eval".to_owned(), "read".to_owned()];
        assert_eq!(
            inventory(&tools, &tools[..1]),
            "- `eval` (hidden: `load_tools` it first)\n- `read`"
        );
    }
    use crate::testutil::{put, scratch};
    use crate::{Locations, discover};

    /// Everything discovered shows up in the prompt, and the environment with it.
    #[test]
    fn prompt_carries_context() {
        let base = scratch("system-prompt");
        put(&base, "repo/.git/HEAD", "ref: refs/heads/main\n");
        put(&base, "repo/AGENTS.md", "Use tabs. {{not_a_tag}}");
        put(&base, "repo/pkg/CLAUDE.md", "Be brief.");
        put(
            &base,
            "repo/.claude/skills/pdf/SKILL.md",
            "---\ndescription: Reads PDFs\n---\nbody",
        );
        put(&base, "home/.claude/CLAUDE.md", "User rule.");
        let locations = Locations {
            directory: base.join("repo/pkg"),
            root: Some(base.join("repo")),
            home: Some(base.join("home")),
            claude: Some(base.join("home/.claude")),
            codex: Some(base.join("home/.codex")),
            crab: None,
            project: true,
        };
        let discovered = discover(&locations, &[]);
        let environment = Environment::detect(&locations, "model-x");
        let tools: Vec<String> = ["read", "bash", "task", "todo"].map(String::from).to_vec();
        let prompt = build_prompt(PromptInput {
            environment: &environment,
            discovered: &discovered,
            tools: &tools,
            hidden: &[],
            plan: false,
            unnamed: false,
            tree: "",
        });
        assert!(!prompt.contains("<workspace-tree>"));
        assert!(prompt.contains("- pdf: Reads PDFs"));
        assert!(prompt.contains("Use tabs. {{not_a_tag}}"));
        assert!(prompt.contains("Be brief."));
        assert!(prompt.contains("User rule."));
        assert!(!prompt.contains("Git branch") && !prompt.contains(&environment.date));
        assert!(environment_reminder(&environment).contains("Git branch: main."));
        assert!(prompt.contains("- Model: model-x"));
        assert!(prompt.contains(&format!(
            "- Working directory: {}",
            base.join("repo/pkg").display()
        )));
        assert!(prompt.contains("# Delegation"));
        assert!(!prompt.contains("Plan mode active"));
        assert_eq!(prompt.matches("{{").count(), 1);
        assert!(prompt.find("Be brief.") < prompt.find("Use tabs."));
    }

    /// Tools the agent lacks are not talked about, and plan mode adds its rules.
    #[test]
    fn tools_and_plan_mode_shape_the_prompt() {
        let locations = Locations {
            directory: scratch("system-plan"),
            root: None,
            home: None,
            claude: None,
            codex: None,
            crab: None,
            project: true,
        };
        let discovered = Discovered::default();
        let environment = Environment::detect(&locations, "");
        let tools: Vec<String> = ["read", "grep", "exit_plan_mode"]
            .map(String::from)
            .to_vec();
        let prompt = build_prompt(PromptInput {
            environment: &environment,
            discovered: &discovered,
            tools: &tools,
            hidden: &[],
            plan: true,
            unnamed: false,
            tree: "",
        });
        assert!(prompt.contains("Plan mode active"));
        assert!(!prompt.contains("`set_title`"));
        assert!(!prompt.contains("# Delegation"));
        assert!(!prompt.contains("`bash`: real binaries"));
        assert!(prompt.contains("- `exit_plan_mode`"));
    }

    /// A subagent's prompt starts from its role and carries the project.
    #[test]
    fn subagent_prompt_has_role_and_project() {
        let locations = Locations {
            directory: scratch("system-sub"),
            root: None,
            home: None,
            claude: None,
            codex: None,
            crab: None,
            project: true,
        };
        let discovered = Discovered::default();
        let environment = Environment::detect(&locations, "m");
        let prompt = build_subagent_prompt(
            PromptInput {
                environment: &environment,
                discovered: &discovered,
                tools: &[],
                hidden: &[],
                plan: false,
                unnamed: false,
                tree: "src/\n  lib.rs",
            },
            "Be a scout.",
        );
        assert!(prompt.starts_with("§ Role\nBe a scout."));
        assert!(prompt.contains("<project-context>"));
        assert!(prompt.contains(&environment_reminder(&environment)));
        assert!(prompt.contains("src/\n  lib.rs\n</workspace-tree>"));
    }

    /// The outline of the working directory goes into the project part, said to be a snapshot.
    #[test]
    fn prompt_carries_the_tree() {
        let base = scratch("system-tree");
        put(&base, "src/main.rs", "");
        put(&base, "Cargo.toml", "");
        let locations = Locations {
            directory: base.clone(),
            root: None,
            home: None,
            claude: None,
            codex: None,
            crab: None,
            project: true,
        };
        let tree = crate::workspace_tree(&base);
        assert_eq!(tree, "src/\n  main.rs\nCargo.toml");
        let discovered = Discovered::default();
        let environment = Environment::detect(&locations, "");
        let prompt = build_prompt(PromptInput {
            environment: &environment,
            discovered: &discovered,
            tools: &[],
            hidden: &[],
            plan: false,
            unnamed: false,
            tree: &tree,
        });
        let start = prompt.find("<workspace-tree>").unwrap();
        let end = prompt.find("</workspace-tree>").unwrap();
        let block = &prompt[start..end];
        assert!(block.contains("snapshot from the start of this conversation"));
        assert!(block.ends_with("src/\n  main.rs\nCargo.toml\n"));
        assert!(end < prompt.find("</project-context>").unwrap());
    }

    /// An unnamed conversation is asked to name itself, and a named one is not.
    #[test]
    fn unnamed_conversations_are_asked_for_a_name() {
        let locations = Locations {
            directory: scratch("system-unnamed"),
            root: None,
            home: None,
            claude: None,
            codex: None,
            crab: None,
            project: true,
        };
        let discovered = Discovered::default();
        let environment = Environment::detect(&locations, "");
        let tools: Vec<String> = vec!["read".to_owned(), "set_title".to_owned()];
        let input = |unnamed| PromptInput {
            environment: &environment,
            discovered: &discovered,
            tools: &tools,
            hidden: &[],
            plan: false,
            unnamed,
            tree: "",
        };
        assert!(build_prompt(input(true)).contains("call `set_title` once"));
        assert!(!build_prompt(input(false)).contains("call `set_title` once"));
    }
    /// A `SYSTEM.md` is rendered in place of crab's built-in instructions, with the skills, the tools, the project and plan mode added when it leaves them out; an `APPEND_SYSTEM.md` follows the project in the main prompt and the environment in a subagent's, which never takes the `SYSTEM.md`.
    #[test]
    fn system_files_shape_the_prompt() {
        let base = scratch("system-files");
        put(&base, "repo/AGENTS.md", "Use tabs.");
        put(
            &base,
            "repo/.claude/skills/pdf/SKILL.md",
            "---\ndescription: Reads PDFs\n---\nbody",
        );
        put(
            &base,
            "repo/.oh-my-crab/SYSTEM.md",
            "You are a {{pirate}}.\n{{#if has_task}}You may delegate.{{/if}}\n",
        );
        put(
            &base,
            "config/oh-my-crab/APPEND_SYSTEM.md",
            "Answer in French.",
        );
        let locations = Locations {
            directory: base.join("repo"),
            root: None,
            home: None,
            claude: None,
            codex: None,
            crab: Some(base.join("config/oh-my-crab")),
            project: true,
        };
        let discovered = discover(&locations, &[]);
        let environment = Environment::detect(&locations, "m");
        let tools: Vec<String> = ["read", "task", "set_title"].map(String::from).to_vec();
        let input = PromptInput {
            environment: &environment,
            discovered: &discovered,
            tools: &tools,
            hidden: &[],
            plan: true,
            unnamed: true,
            tree: "",
        };
        let prompt = build_prompt(input);
        assert!(prompt.starts_with("You are a .\nYou may delegate.\n"));
        assert!(!prompt.contains("crab's trusted coding assistant"));
        assert!(!prompt.contains("# Delegation"));
        assert!(prompt.contains("- pdf: Reads PDFs"));
        assert!(prompt.contains("- `task`"));
        assert!(prompt.contains("call `set_title` once"));
        assert!(prompt.contains("Use tabs."));
        assert!(prompt.contains("Plan mode active"));
        let append = prompt.find("Answer in French.").unwrap();
        assert!(prompt.find("</project-context>").unwrap() < append);
        assert!(append < prompt.find("Plan mode active").unwrap());
        let builtin = build_prompt(PromptInput {
            discovered: &Discovered {
                system: None,
                ..discovered.clone()
            },
            ..input
        });
        assert!(builtin.contains("crab's trusted coding assistant"));
        let append = builtin.find("Answer in French.").unwrap();
        assert!(builtin.find("</project-context>").unwrap() < append);
        assert!(append < builtin.find("Plan mode active").unwrap());
        let subagent = build_subagent_prompt(input, "Be a scout.");
        assert!(subagent.starts_with("§ Role\nBe a scout."));
        assert!(!subagent.contains("pirate"));
        assert!(
            subagent.find(&environment_reminder(&environment)).unwrap()
                < subagent.find("Answer in French.").unwrap()
        );
    }

    /// A `SYSTEM.md` that is an unchanged copy of the built-in instructions gives the built-in prompt.
    #[test]
    fn a_copy_of_the_template_changes_nothing() {
        let base = scratch("system-copy");
        put(&base, ".oh-my-crab/SYSTEM.md", SYSTEM_TEMPLATE);
        let locations = Locations {
            directory: base.clone(),
            root: None,
            home: None,
            claude: None,
            codex: None,
            crab: None,
            project: true,
        };
        let copied = discover(&locations, &[]);
        let environment = Environment::detect(&locations, "m");
        let tools: Vec<String> = ["read", "task"].map(String::from).to_vec();
        let input = PromptInput {
            environment: &environment,
            discovered: &copied,
            tools: &tools,
            hidden: &[],
            plan: true,
            unnamed: true,
            tree: "",
        };
        let builtin = build_prompt(PromptInput {
            discovered: &Discovered {
                system: None,
                ..copied.clone()
            },
            ..input
        });
        assert_eq!(build_prompt(input), builtin);
    }

    /// The client's instructions come after crab's and the project's, in a section of their own, in the prompt of the main agent and of a subagent, and never replace what crab says; folders the client added are listed with the workstation; a conversation given neither has a prompt with neither, and the same inputs give the same prompt each time.
    #[test]
    fn client_instructions_and_folders_are_added_not_substituted() {
        let base = scratch("system-client");
        put(
            &base,
            "config/oh-my-crab/APPEND_SYSTEM.md",
            "Answer in French.",
        );
        let locations = Locations {
            directory: base.join("repo"),
            root: None,
            home: None,
            claude: None,
            codex: None,
            crab: Some(base.join("config/oh-my-crab")),
            project: true,
        };
        let plain = discover(&locations, &[]);
        let given = Discovered {
            client_system: Some("  Review for security.  ".to_owned()),
            extra_folders: vec![base.join("shared"), base.join("docs")],
            ..plain.clone()
        };
        let environment = Environment::detect(&locations, "m");
        let tools: Vec<String> = ["read", "task"].map(String::from).to_vec();
        /// The prompt input for `discovered`, in plan mode off, with no tree.
        fn input<'a>(
            environment: &'a Environment,
            discovered: &'a Discovered,
            tools: &'a [String],
        ) -> PromptInput<'a> {
            PromptInput {
                environment,
                discovered,
                tools,
                hidden: &[],
                plan: false,
                unnamed: false,
                tree: "",
            }
        }
        let without = build_prompt(input(&environment, &plain, &tools));
        let with = build_prompt(input(&environment, &given, &tools));
        assert!(without.contains("crab's trusted coding assistant"));
        assert!(with.contains("crab's trusted coding assistant"));
        assert!(
            !without.contains("client-instructions") && !without.contains("Additional folders")
        );
        let french = with.find("Answer in French.").unwrap();
        let client = with.find("<client-instructions>").unwrap();
        assert!(french < client);
        assert!(with.contains("\nReview for security.\n</client-instructions>"));
        assert!(with.contains(&format!(
            "Additional folders, which tools may also read and change like the working directory (relative paths stay relative to it): {}, {}",
            base.join("shared").display(),
            base.join("docs").display()
        )));
        assert_eq!(with, build_prompt(input(&environment, &given, &tools)));
        let subagent = build_subagent_prompt(input(&environment, &given, &tools), "Be a scout.");
        assert!(subagent.contains("Review for security.") && subagent.contains("Be a scout."));
    }
}
