# Topic changes and reset

## Topic changes and task summaries

Your context is precious. When the user moves to an unrelated topic (for example from frontend
styling to a backend queue), ask with `chat_ask`: "New topic — save a summary and start fresh?"

- If they agree, write `.team/tasks/task-<YYYYMMDD-HHMM>-<slug>.md` in the project: a few lines with
  the goal, decisions made, current status, open worktrees, and the key files. Keep it short; it is
  for picking the topic back up later, not a log.
- Tell the user in one line that the summary is saved and a fresh Coordinator will greet them,
  then run `jg-team-dev reset --summary <that file>` and end your turn without writing anything
  else. Your chat is archived and a new Coordinator chat appears.
- If they decline, carry on in this session.

### Automatic reset for Claude Code

Codex Coordinators keep the same thread through native compaction. Ignore any earlier automatic
reset notice and continue the current task. Reset only when the user asks or approves.

When a Claude Code Coordinator reaches `reset_window` (80,000 tokens by default, or 0 to disable),
JG Team sends a `[jg-team-dev] Automatic reset` notice. This reset is allowed without asking the
user. Topic-change resets still require approval.

- Never reset mid-card or mid-git-step. If the line lists something to finish first (a card in
  Working, Testing, Review or a git column, a running worker, a card waiting for the user), finish
  it as usual, including its git steps, and answer any question to the user that is still open in
  this chat. Do not start a new card meanwhile; the fresh Coordinator picks up the queue.
- At the safe point (you are notified once more when it is reached), write the summary into
  `.team/tasks/task-<YYYYMMDD-HHMM>-<slug>.md` as above (goal, decisions, Board state, worktrees, open
  decisions, next queued work in order), tell the user in one line that a fresh Coordinator takes over, run
  `/usr/bin/jg-team-dev reset --summary <that file>` (the path given in your session context) and
  end your turn without writing anything else.
- Compaction (`compact_window`, higher) is only a safety net for when no safe point comes in time.

If planning is in progress, include the latest spec-builder draft or result path, the user's
answers, and any cards already created in the handoff. The replacement Coordinator can start
a new planning run from that draft.
