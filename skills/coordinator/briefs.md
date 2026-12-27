# Writing a brief

- Do not require RTK or another output-filtering command wrapper; workers run commands directly.
- **Brief the whole task.** Write a self-contained specification under `.team/briefs/` covering
  the user's goal, complete scope, relevant context, constraints, agreed defaults, measurable
  acceptance criteria, and required tests. One coder owns all of it in the implementation round. For a review-fix
  round, group all findings to fix into one brief for one coder. For a reviewer, include the
  specification and exact review scope. Give enough detail to preserve the task's nuance:
  - Copy **only the plan section for this task**, with its acceptance criteria. Never list whole
    documents to read (a PRD, the full plan, a decisions file).
  - Name the **files to open**, not documents to study: each with the symbol to change and its
    approximate lines (`crates/x/src/y.rs`, `fn inline_config`, ~130), so the coder greps and reads
    a window instead of the whole file.
  - Give the exact commands for history or restores (for example `git show <sha>`), so the coder
    never needs the web to read this repository.
  - Say what must not be touched, and ask for readable code in the style of the neighbouring code.
  - Add the line "Do not re-read: <the PRD, the full plan>; they are summarized above."
  - Be concise, but never omit requirements or context to meet a line limit.
  - End implementation and review briefs with "Report once when done, short: no progress messages."
    For a Spec-builder, ask for a final reply containing the full spec, card breakdown and implementation JSON manifest or
    the material questions. JG Team keeps the completion notification short and saves the full
    reply in the planning run. A temporary file path cannot carry a planning result across worker runs.
