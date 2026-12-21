The conversation above is what happened after the summary in <previous-summary>. Write one new summary that REPLACES the previous one and covers both. Do not append to it: merge and condense, so that the new summary stays within about 3,000 tokens (12,000 characters) however many times it has been rewritten.

- Keep what still matters from the previous summary and drop what no longer does: finished work becomes one line, resolved errors and settled decisions shrink or go.
- Add the new progress, decisions and context.
- Move finished work from "In progress" to "Done", and bring "Next steps" up to date.
- Keep file paths, function names, commands and error messages exactly as they appear.
- The files read and the files changed are listed for the agent separately; do not list the files that were only read.

Use exactly these sections:

## Goal and constraints
The goals, requirements, constraints and preferences, old and new, or "(none)".

## Decisions
- **Decision**: why it was made.

## Progress
### Done
- [x] What was done, condensed.

### In progress
- [ ] Work under way now.

### Blocked
- What blocks progress now, or "(none)".

## Files changed
- `exact/path`: what was changed in it, or "(none)".

## Open errors
- Errors, failing tests and warnings still unresolved, exactly as they appear, or "(none)".

## Unanswered question
The user's last question or request that has not been answered or done yet, word for word, or "(none)".

## Next steps
1. What should happen next, in order.
