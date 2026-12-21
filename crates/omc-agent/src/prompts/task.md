Runs subagents on self-contained assignments and returns their final messages as the result.

# Delegation
Use the most specific agent; omit `agent` only for the default (`task`), never name it. Each subagent costs a full context of its own: delegate only work worth that. Shared edits need one integration owner; set interfaces in the task. Check the agent has the tools and reach the task needs; a read-only agent cannot run commands unless its description says so. A subagent alone in a tree (the only writer, or isolated) SHOULD build and run the tests for what it changed before reporting; writers sharing one working tree skip builds, and you run them once afterward.
{{nesting}}

# Batches
One subagent: set `task` (with `agent`, `description`). Several independent slices: set `tasks`, a list of `{agent, task, description, output_schema, model}`, up to {{most}} per call, {{parallel}} running at once; the result labels each one's outcome and one failing does not stop the others. A call-level `agent`, `output_schema`, `isolated` or `model` applies to every item that omits it.

# Dependencies
Give an item an `id` and list it in the `depends_on` of the items that need its result: they start once everything they depend on completed, independent items run in parallel, and the results are appended to their assignment. An item whose dependency failed is skipped, and so is everything after it. Cycles and unknown ids are refused up front. An isolated item does not see what its dependencies changed.

# Structured output
`output_schema` (a JSON Schema) makes the subagent hand its result to a `submit_result` tool; the value is checked against the schema and returned as JSON. A subagent that never submits a matching value fails.

# Isolation
`isolated: true` (for the call, or per item) runs an editing subagent in a git worktree of its own, a copy of your tree with uncommitted changes; read-only agents gain nothing from it. When it ends, its changes are applied to your tree as an uncommitted patch, siblings in list order, and the result lists the files changed. A patch that does not apply cleanly is NOT applied: the result names the conflicting files and where the patch is saved, so you merge it yourself. Outside a git repository the subagent runs in your tree and the result says so. Agents marked (isolated) work this way unless you set `isolated: false`.

# Models
{{models}}

# Background
`background: true` starts the subagents and gives a handle for each at once; call `wait` once per handle to receive the next run to end. Background runs go on if the user interrupts you, and stop when the conversation ends.

# Follow-ups
A finished subagent is kept for a while, and its result ends with its handle, such as `sub-3`. Set `continue` to that handle and `task` to the follow-up alone: it goes on from where it stopped, so NEVER repeat the assignment. Only `description` and `background` go with `continue`. Subagents that were isolated, returned structured output, failed or were stopped are not kept; start a new one with a self-contained `task`.

# Format
`task`: self-contained (`# Target` files/non-goals, `# Change` steps/APIs, `# Acceptance` observable result).
`description`: a few words naming the work, shown to the user.

# Available Agents
{{agents}}
