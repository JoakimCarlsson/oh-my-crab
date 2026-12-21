//! The agent loop: call the model, run its tool calls, repeat until it answers.

mod agent;
mod approval;
mod aside;
mod backend;
mod board;
mod cache;
mod ceiling;
mod compaction;
mod cow;
mod crew;
mod fallback;
mod files;
mod gate;
mod hooks;
mod journal;
/// Noticing replies that each make one lookup so that the model is told to batch them.
mod lookup_streak;
mod loop_guard;
mod mailbox;
mod meter;
mod nesting;
mod open_calls;
pub mod permissions;
mod picker;
mod plans;
mod pruning;
mod recall;
mod recovery;
mod report_cap;
mod review;
mod roster;
mod shake;
mod staleness;
mod steering;
mod submit;
mod task;
mod todos;
mod worktree;

pub use agent::{
    AgentError, AgentEvent, Context, Live, compact, resume_turn, run_turn, run_turn_recorded,
    run_turn_steered,
};
pub use approval::{ApprovalRequest, Approvals, Decision, Keeper, Place, Prompter, Standing};
pub use aside::{answer_aside, ask as ask_once, write_handoff};
pub use backend::{Backend, ISOLATION_VARIABLE, isolation_backend};
pub use ceiling::{
    CEILING_ENV, DEFAULT_CEILING, MIN_CEILING, ceiling_in_effect, ceiling_pinned, ceiling_with,
    parse_ceiling,
};
pub use compaction::{COMPACT, context, replayed};
pub use crew::{CREW_MOST, Crew, crew_tools};
pub use fallback::{Fallback, Routing, worth_switching};
pub use hooks::{
    Batched, Chained, CompactTrigger, Compacting, Followed, Forecast, Gate, Hooks,
    MAX_STOP_IN_A_ROW, MAX_STOP_PER_TURN, Permit, Reduction, ReductionKind, Screened,
};
pub use journal::{
    Branch, FIRST_BRANCH, INTERRUPTED, INTERRUPTED_CALL, Journal, JournalError, Lost, Mark, Marked,
    STOPPED, STOPPED_NOTE, Saved, Scribe, Summary, delete_history, history_is_open,
    summarize_history,
};
pub use meter::{Billing, acting_subagent, charge};
pub use nesting::{DEFAULT_DEPTH, DEPTH_VARIABLE, MOST_DEPTH, Nesting, Throttle, max_depth};
pub use picker::{ModelPicker, Models, Picked, Subagent, Watch};
pub use plans::approved_plan;
pub use recall::{RECALL, spec as recall_spec};
pub use review::{Verdict, completion_refused, plan_returned, review_completion, review_plan};
pub use roster::{KEPT_FOR, KEPT_MOST, Roster, SubagentNotice, SubagentState};
pub use steering::Steering;
pub use task::{EventSink, MAX_CONCURRENT, MAX_TASKS, PromptBuilder, Task, TaskSettings};
pub use worktree::{Isolation, LOCK_REASON, Merge, ToolsFor, prune as prune_worktrees};

#[cfg(test)]
mod compaction_tests;
#[cfg(test)]
mod crew_tests;
#[cfg(test)]
mod follow_up_tests;
#[cfg(test)]
mod hooks_tests;
#[cfg(test)]
mod nesting_tests;
#[cfg(test)]
mod recovery_tests;
#[cfg(test)]
mod scheduling_tests;
#[cfg(test)]
mod script_tests;
#[cfg(test)]
mod spend_tests;
#[cfg(test)]
mod steering_tests;
#[cfg(test)]
mod stop_tests;
#[cfg(test)]
mod task_tests;
#[cfg(test)]
mod testkit;
#[cfg(test)]
mod todo_tests;
#[cfg(test)]
mod tool_tests;
