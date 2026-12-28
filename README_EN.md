# steerBox

[README.md](./README.md) | [简体中文](./README_CN.md)

Practice Harness Engineering through four professional agent directions in a safe, steered environment: software development, continuous operations, security assessment and vulnerability research, and security operations.

## Positioning

`steerBox` is currently a `learning-first` Harness Engineering project.

Its core question is not simply whether an agent can do work, but how to combine the following into a durable harness:

- long-running execution
- constraint control
- feedback loops
- human-steerable operation and optional takeover
- auditable behavior
- traceable decision and execution flows

## Four Professional Directions

### 1. Software Development Agents

Current focus:

- long-running automated software development
- code management
- test execution
- refactoring
- development workflow control
- continuous feedback and correction

### 2. Continuous Operations Agents

Current focus:

- service health, availability, performance, capacity, and cost
- deployment and change observation
- incident diagnosis, recovery orchestration, and recovery verification
- hybrid-cloud resource governance

### 3. Security Assessment and Vulnerability Research Agents

Current focus:

- authorized security review and attack-surface analysis
- vulnerability research and controlled PoC simulation
- authorized penetration testing and attack-path validation
- remediation verification with evidence

### 4. Security Operations Agents

Current focus:

- continuously ingest and correlate logs, alerts, assets, and threat intelligence
- investigate vulnerabilities, backdoors, malware, and APT-related signals
- orchestrate controlled validation and risk-based response
- allow users to inspect, approve, pause, resume, or take over long-running investigations

Notes:

- automation tied to high-impact security actions should default to controlled, auditable, traceable, and interruptible execution
- scenarios that require active response should choose between unattended, passive oversight, active approval, or manual takeover according to risk

## Core Principles

- `safe`
- `steered`
- `auditable`
- `traceable`
- `human-steerable`
- `long-running`
- `feedback-driven`

## Current Status

- Phase 1 uses Rust and Cargo. Local slices include EventLog/StateStore, trace/checkpoint/side-effect records, policy-gated read-only tools, fixture models, rule-based model routing and an approved Markdown edit-and-verify workflow.
- The execution strategy selector is an opt-in library API: explicit task features select a policy, selection/adjustment is audited, allocation is capped by existing authorization, and required approval blocks actions. Changes preserve consumed counters and repeat-detection history; they do not grant permissions.
- `ReadOnlyLoopController::start_with_strategy()` and `select_strategy()` enable this policy. Legacy `start()` and the fixture CLI do not select strategies automatically. Verification frequency, collaboration and specialized-domain labels are requirements metadata, not implemented verification scheduling, multi-agent execution or professional-domain runtimes.
- The library now includes an opt-in resolved-provider bridge, separate success/failure call audits, routed fixture/model-adapter fallback with child Attempts and shared budgets, a policy-gated read-only action loop, and scoped memory-candidate retrieval. Chat, Responses and Messages adapters have offline coverage. A single third-party Chat provider has passed live observation, read-only tool-loop and one bounded append-only Markdown edit/verification; Responses/Messages live acceptance remains pending. See the [protocol matrix](./docs/PROVIDER_PROTOCOL_MATRIX.md) for configuration and support boundaries.
- A fixed `empty-sum-v1` repair can be closed with Linux `dev close-empty-sum-recheck`. It rederives the original failure, publication, both builds/tests, consumed approvals and current source under event, approval, model-ledger and present command-history locks, then appends three contiguous terminal events without another model, build, test or approval. The read-only `inspect-empty-sum-recheck` still reports `task_closed=false`; live provider and cross-host recovery acceptance remain pending. See [the terminal-evidence contract](./docs/P13_FAILURE_FEEDBACK_CONTRACT.md#repair-terminal-evidence-and-taskrun-closure-v1).
- Source apply/verify receipts now include closed `model_feedback` metadata. A later bounded source proposal may consume it through `--after-verification`, requiring the feedback path and current digest to match and replacing the observation with metadata-only text; optional `--require-verification-history once` reads the same config's EventLog, binds the feedback to the source patch verification chain, and requires its workspace root to equal the current workspace before adding it to the authorization scope. The check does not reread source bytes; it does not auto-approve, write, test or inherit the previous TaskRun/Attempt, and the full same-run feedback loop remains pending.
- On 2026-12-28 one additionally authorized clean-HEAD source-proposal run proposed a one-line patch in an isolated synthetic workspace using two model calls (one of the three authorized calls was unused). The agent, acting as trusted test operator, reviewed and applied the proposal in a separate loop/task; byte verification passed (`tests_run=false`) and the subsequent feedback-history preflight reported `history_checked=true`. This does not establish the same-TaskRun/Attempt loop, functional tests, generic source/Bash, Responses/Messages live, real fallback or billing. Across both authorizations, six calls were authorized, five used and one unused; see [LIVE_SOURCE_PROPOSAL_2026_12_28.md](./docs/LIVE_SOURCE_PROPOSAL_2026_12_28.md).
- Source-proposal preflight now accepts opt-in `--check-credential once`: it resolves only the selected profile's `env:NAME` reference locally and reports `credentials_checked=true`; it constructs no transport, uses no network, does not validate remote credential authenticity or balance (local env reference and value usability are checked), is not part of the authorization digest, and the run command rejects the flag. Without it, `credentials_checked=false` is unchanged.
- `command listen` reads `UserCommand` JSONL from real OS stdin, validates and submits it to the persistent inbox, and prints payload-free command metadata. On Linux stdin reads use a separate file description; `from_fd` restores shared `O_NONBLOCK` flags on drop. It is a separate-process bridge; both `loop provider` and bounded `loop provider-markdown` can use `--stdin-commands once` to read stdin in the same process. A resident background worker remains unfinished.
- `steerbox status <config.json> [--loop <loop_run_id>]` provides a detached, metadata-only read snapshot of loops, task-run and plan status, active commands and effective approvals. It writes no store, grants no control or recovery authority and does not prove process liveness; reads are sequential and non-atomic, and approval validity is advisory wall-clock metadata. See [the status contract](./docs/RUNTIME_STATUS.md).
- Added explicit `ReadOnlyLoopController::retrieve_project_wiki`: a trusted host supplies its authorized scope, published-page snapshot and current source state; a host-only `retrieve_project_wiki` PolicyGate decision precedes the existing wiki query and citation result. It is not default wiki-first, adds no trusted publication store, no automatic publication/promotion and no prompt injection; after an allowing policy decision a run-bound `wiki_retrieval_requested` records the authorized scope, and controller-path wiki revalidation/stale events bind loop/task_run/attempt and retrieval/policy references, while the direct query remains project-scoped and run-unbound.
- The bounded `loop provider` CLI rejects credential resolution by default; `--credential-source env` explicitly enables profile `auth_ref` values in `env:NAME` form. The explicit foreground effect-upgrade library API requires profile opt-in and a trusted caller-supplied evaluator, permits at most two calls and one adjacent upgrade, and shares task-local count and reported-token budgets. Automatic upgrade is not enabled for the existing one-shot path, CLI, Markdown or Anthropic. See [the contract](./docs/FOREGROUND_EFFECT_UPGRADE_CONTRACT.md).
- Phase 1 is not complete: non-environment credential stores, broader provider/live-write acceptance, generic/live resolved-provider fallback (the restricted one-candidate Markdown provider-failure fallback has synthetic cross-protocol coverage), a model-driven general editing loop, generic file writes/Bash, a connected background control plane, takeover and complete recovery remain unfinished. Memory retrieval does not inject prompts, promote candidates or grant access. See [README_CN.md](./README_CN.md) for current commands and precise boundaries.
- `loop provider-markdown` executes at most one explicitly authorized Markdown edit with same-file link verification; it requires `--authorize-markdown once`, a workspace and existing Markdown paths. This is not a general coding loop; one bounded Chat-protocol append-only live task is recorded, while broader live-write acceptance remains pending. See [the execution CLI contract](./docs/BOUNDED_MARKDOWN_EXECUTION_CLI.md).
- `tool search <query>` searches local registered tool metadata only. A match does not grant permission or trigger a tool; goal restrictions and PolicyGate still apply. Remote MCP discovery and model-driven lazy tool loading are not included.

## Documents

- [Harness Principles](./docs/HARNESS_PRINCIPLES.md)
- [Harness Sources](./docs/HARNESS_SOURCES.md)
- [Architecture Direction](./docs/ARCHITECTURE_DIRECTION.md)
- [Architecture Questions](./docs/ARCHITECTURE_QUESTIONS.md)
- [Documentation Map](./docs/DOCUMENTATION_MAP.md)
- [Agent R&D Roadmap](./docs/AGENT_RND_ROADMAP.md)
- [Continuous Operations Agent Design](./docs/CONTINUOUS_OPERATIONS_AGENT_DESIGN.md)
- [Security Assessment Agent Design](./docs/SECURITY_ASSESSMENT_AGENT_DESIGN.md)
- [Security Operations Agent Design](./docs/SECURITY_OPERATIONS_AGENT_DESIGN.md)
- [Shared Harness Security Model](./docs/SECURITY_MODEL_DISCUSSION.md)
- [Tracks and Supporting Capabilities](./docs/TRACKS_AND_CAPABILITIES.md)
- [Goal and Loop Engineering Discussion](./docs/GOAL_AND_LOOP_ENGINEERING_DISCUSSION.md)
- [Goal Alignment Checkpoints](./docs/GOAL_ALIGNMENT_CHECKS.md)
- [AI Agent Efficiency Engineering](./docs/AI_AGENT_EFFICIENCY_ENGINEERING.md)
- [Plugin and Extension Architecture Discussion](./docs/PLUGIN_AND_EXTENSION_ARCHITECTURE_DISCUSSION.md)
- [Model Prompt and Checkpoint Policy](./docs/MODEL_PROMPT_AND_CHECKPOINT_POLICY.md)
- [Prompt, Checkpoint, and DriftGuard Templates](./docs/PROMPT_CHECKPOINT_TEMPLATES.md)
- [Checkpoint Policy Algorithm](./docs/CHECKPOINT_POLICY_ALGORITHM.md)
- [Side Effect Ledger Discussion](./docs/SIDE_EFFECT_LEDGER_DISCUSSION.md)
- [Drift Guard Discussion](./docs/DRIFT_GUARD_DISCUSSION.md)
- [Reference Frameworks and Observability Notes](./docs/REFERENCE_FRAMEWORKS_AND_OBSERVABILITY.md)
- [Agent Evolution Reading List and Notes](./docs/AGENT_EVOLUTION_READING_LIST.md)
- [Agent Evolution Innovation Synthesis](./docs/AGENT_EVOLUTION_INNOVATION_SYNTHESIS.md)
- [Storage and Recovery Discussion](./docs/STORAGE_AND_RECOVERY_DISCUSSION.md)
