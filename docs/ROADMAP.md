# Roadmap (living document)

Milestones are capability targets, not release-date promises.

## Orca capability baseline

Use these workflows to track progress toward the published Orca feature set.
Validate the workflows from the interfaces developers and product teams use
directly. [Orca feature reference](https://github.com/stablyai/orca/blob/72241142f1f88813950622a3bab4aca934ae8d19/README.md#features)

| Workflow | Available in Kojora | Remaining work |
| --- | --- | --- |
| Triage and handoff | Searchable task list across bots with status filters and run details | GitHub and Linear issue intake, Slack requests, review assignment, and linking a tested PR back to its request |
| Agent sessions | Codex and Claude Code adapters with isolated profiles and live output | Resumable chat, interactive terminals, and switching between chat and terminal with context intact |
| Parallel and remote work | Detached worktrees, local Worker reconnect, and bounded parallel admission | Task decomposition and coordination, authenticated SSH and cloud Worker control, and recovery across restarts |
| Review and delivery | Read-only diff preview and central check results | Line annotations, feedback to an agent, and explicit commit, push, PR, and failed-check workflows |
| Workspace tools | Native Studio and headless execution commands | Split workspaces, editor and browser tooling, file and artifact previews, and full CLI control |
| Automation and extensions | Configured local check hooks | Scheduled and event-driven bots, mobile notifications and review, provider usage visibility, and an extension workflow |

## Bootstrap (current)

- [x] Public-facing project vision and basic architecture sketch
- [x] Rust workspace, minimal CLI, deterministic scheduling example
- [x] Experimental local process runner with private logs and lifecycle events (not an agent adapter)
- [ ] Confirm plugin boundaries with an ADR and conformance tests
- [ ] Decide durable events, IDs and storage migration strategy

## M1 — Headless single-host runtime

- [x] Bootstrap Codex CLI adapter (one-shot read-only, no live credential test)
- [ ] Validate a real provider CLI end-to-end and define permissions beyond read-only
- [x] Local cancellable process execution with logged Unix process-group shutdown (experimental)
- [ ] Crash-safe independent worker supervision and orphan reconciliation
- [x] Local durable Bot/Task/Run/Session metadata and interrupted-run markers (experimental)
- [ ] True resumable sessions and robust crash/process reconciliation
- [x] Isolate configured provider profiles and verify exclusive use with local fixtures
- [x] Private versioned Unix-domain Worker control API (experimental)
- [ ] Structured event subscription and remote control API

## M2 — Resource-aware orchestration

- [x] Per-process Unix CPU/virtual memory ceilings with single-task admission
- [ ] Aggregate process-tree RSS/CPU telemetry and resource budgets
- [x] Experimental task admission by parallel slots and resource reservations
- [x] Durable serial local-check queue and operator-configured post-edit hooks
- [x] Conservative exclusive admission between queued checks and agents
- [ ] Actual cgroup process-tree RSS/CPU accounting and fair queue scheduling
- [ ] Production-grade multiple agent sessions, fair queued scheduling and Git worktree isolation
- [ ] Safe pause/resume where agent adapters support it
- [ ] Real memory, CPU and completion-time benchmarks

## M3 — Bot-first desktop experience

- [x] Native Rust Bot-first Studio GUI (local read-only Codex MVP)
- [x] Task → Run → Session identifiers with bounded live stdout/stderr viewer
- [x] Opt-in isolated Git worktree edit runs and bounded diff preview (experimental)
- [x] Native GUI stop action with Task-ID matching and persisted Cancelled status
- [ ] Integrated terminal and artifact browsing
- [ ] Remote Linux worker control from local macOS desktop
- [ ] macOS GUI automation as a separately permissioned worker plugin

## M4 — Plugin ecosystem

- [ ] Versioned contracts for scheduler, executor, validator, storage and tools
- [ ] Rust/WASM/IPC extension strategy with conformance suites
- [ ] Fine-grained plugin permissions and reliable installation/removal
- [ ] Bundled optional skills for planning, testing and performance

## M5 — Verified self-improvement

- [ ] Automated reproducible performance regression detection
- [ ] Issue -> proposal -> isolated implementation -> benchmark -> PR
- [ ] Stable/candidate Factory separation with human-approved promotion
- [ ] Publish benchmark methodology and results in CI
