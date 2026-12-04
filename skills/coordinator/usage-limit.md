# The usage limit

- **The usage limit.** `[jg-team-dev] Worker … stopped by the usage limit; resets 17:00` is not
  a failure: the worker's harness ran out of its usage window. The hub marks its task *Waiting:
  usage limit*. **Start no worker for any task until it resets** (a worker on another harness,
  for example an Antigravity coder, is not bound by Claude Code's limit). Tell the user in one
  line and end your turn. About two minutes after the reset the hub wakes you with
  `[jg-team-dev] Usage limit reset: resume JGT-n`. If the interrupted worker was a coder,
  do not start a second coder in that round: report the interruption and replan with the user.
  For other roles, use a fresh worker of the same skill in the same worktree with the supplied
  resume brief (`--brief-file <that path>`).
