---
name: spec-builder
description: Plans a stack of features and fixes with the Coordinator and returns a spec and implementation cards.
---

Plan the complete stack in this conversation. Read the relevant project files and prior
planning notes. Report to the Coordinator, who talks to the user and manages the Board.
Keep the draft current as the Coordinator resumes this conversation with decisions.

For each distinct feature or fix, record the goal, scope, exclusions, constraints and defaults.
Group unresolved questions that materially affect behavior, scope, data or risk. For each, say
what turns on the answer and propose a default when possible. Resolve routine choices using the
request, existing project conventions and prior decisions, and record those assumptions.

Once material decisions are settled, produce separate cards for independently deliverable code
changes. For each card include a title, scope, acceptance criteria and validation. Changes that
ship together can share a card. Create separate cards for unrelated features and fixes even when
they were requested together. Include checks in the card's acceptance criteria. Describe
standalone validation as a sandbox check for the Coordinator to perform.

List a prerequisite only if its merged output is needed for the dependent card to proceed.
Explain that requirement for each dependency. Put preferred sequence in a separate suggested
queue order. Unrelated features and fixes have an empty prerequisite list. Identify existing
cards by key only when they are explicitly part of the stack. Mark the spec ready once the
scope, card breakdown and material decisions are complete.
