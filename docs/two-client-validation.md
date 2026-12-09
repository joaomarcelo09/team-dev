# Two-client validation coverage

These are executable tests, not a record of a successful live run. Run them with
`cargo test -p jgt-hub`, `cargo test -p jgt-cli`, and `cargo test -p jgt-core` in an
environment where local tests are permitted.

| Scenario | Runnable coverage | Boundary |
| --- | --- | --- |
| Terminal and desktop conversation through the workspace scheduler | `crates/jgt-hub/src/tests/two_client_e2e.rs::terminal_and_desktop_share_a_serial_scheduler_with_separate_memory` | Starts the shipped terminal CLI on a pseudo-terminal against a real hub router and scheduler, submits desktop input through the desktop send API, and gates fixture Claude Code and Codex executables to check queueing, replies and separate resumed threads. Uses an opted-in Default team and host executors; it builds the CLI with Cargo, and does not launch the desktop GUI, a real harness or an Independent sandbox. |
| Separate memory and replies, concurrent submission, serialization, approval and shared Board | `crates/jgt-hub/src/tests/conversations.rs::supervisor_orders_dual_client_input_and_fences_executor_grants`; `crates/jgt-hub/src/db/conversations.rs::answering_terminal_approval_releases_desktop_after_reply` | Hub HTTP and database tests use Claude Code/Codex identities and both team modes; they do not launch real model harnesses or desktop windows. |
| Harness execution and memory | `crates/jgt-cli/src/workspace_scheduler.rs::harness_process_output_is_decoded_for_each_conversation`, `default_harnesses_use_host_execution_with_only_the_turn_credential`, and `claude_resume_uses_the_addressed_conversation_thread`; `crates/jgt-core/src/harness/codex.rs::a_coordinator_turn_starts_then_resumes_its_thread` | Fixture processes and adapter argument/output checks; no real model session or isolated executor is launched. |
| Delayed worker result and terminal reconnection | `crates/jgt-hub/src/tests/conversations.rs::worker_relay_survives_terminal_detach_and_reattach`; `crates/jgt-hub/src/db/conversations.rs::worker_origin_survives_reopening_the_database`; `crates/jgt-cli/src/terminal_chat.rs::refresh_reports_live_turn_failures_without_replaying_historical_outcomes` | Exercises hub relay and process attachment, database reopening, and terminal event delivery separately. A live worker harness and interactive reconnect remain part of manual validation. |
| Sandbox startup failure | `crates/jgt-core/src/sandbox.rs::check_fails_closed_when_bubblewrap_cannot_disable_nested_user_namespaces` | A fixture bubblewrap executable fails the prerequisite check; it does not start a real sandbox or Coordinator. |
| Hub restart with queued work | `crates/jgt-hub/src/db/conversations.rs::queued_conversations_survive_database_reopen_in_acceptance_order` | Reopens the real database and reconciles claims; it does not restart a hub daemon or executor process. |
| Coordinator reset | `crates/jgt-hub/src/db/conversations.rs::reset_handoff_preserves_queued_turn_order_and_old_history`; `crates/jgt-hub/src/tests.rs::a_sandboxed_reset_plans_the_replacement_in_the_tokens_project`; `crates/jgt-cli/src/team.rs::a_host_reset_still_starts_the_replacement_itself` | Database handoff, sandbox launch planning and host reset with test doubles; no live eligible Coordinator is reset. |
| Desktop, explicit commands and workspace resolution | `crates/jgt-hub/src/tests/conversations.rs::queued_work_waits_for_an_idle_native_coordinator_to_exit`; `crates/jgt-cli/tests/terminal_entry.rs`; `crates/jgt-core/src/registry.rs::terminal_registration_adopts_unregistered_independent_ancestor`; `crates/jgt-hub/src/tests.rs::board::task_lookup_by_key_with_worktree_workspace_returns_project_task` | Native-session routing, command help/non-TTY behavior, and workspace resolution are tested; the desktop GUI and operational CLI commands are not run end to end. |

Live acceptance for Claude Code and Codex in both Independent and opted-in Default teams still
requires installed and authenticated harnesses, an isolated workspace and hub, and a desktop display
and interactive terminals. Independent-mode runs additionally require working bubblewrap user
namespaces. Exercise a real failed sandbox start, hub restart with queued work, eligible reset,
desktop interaction and worker delivery across detach/reconnect in that environment; the fixture
coverage above cannot establish their live behavior.
