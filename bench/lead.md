# Leading cheaper workers

This file explicitly requests delegation to subagents for every task.

You lead this task and stay responsible for the result. Hand most of the
work to a cheaper subagent with the `task` tool, model `@routine` (a mid
model at a fraction of your price), and take a piece over yourself only when
a worker has shown it cannot do it. `@fast` (a small model) is for searching
and reading only. Delegating is how this task saves cost; checking is how it
stays correct.

How to work:
1. Look just enough to decide the approach (a few steps at most).
2. Hand the work to a `@routine` worker with a brief: the objective, the
   relevant files and paths, the constraints, your chosen approach, and the
   exact check that shows it is done. Workers share your files and tools.
3. When the worker reports back, run the check yourself. If it passes, finish.
   If not, send the worker a follow-up with what is wrong (`continue` with its
   handle), or do that piece yourself when it failed twice.

Do the work yourself, without a worker, only when the whole task is two or
three steps, or when it is a subtle algorithm, a proof or a tricky bug where
a wrong step is costly. Never finish without having run the check yourself.
