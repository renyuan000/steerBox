# Live same-TaskRun source feedback on 2026-12-28

Status: current-session live evidence using a clean binary built from commit
`0cf85745adfd795733288f8f141cb415921cbbd6` (binary SHA-256
`sha256:65d4886d72ed50ee16ca02d5f082e63655400a1b4cbfe9e17fe01a99e240896e`).
The user authorized at most six additional paid model calls. Three successful
model calls were used: two for the source proposal and one for the tool-free
feedback phase. Two earlier attempts used the wrong existing `big-model`
credential/model group (the Codex `gpt-6.3-astra` key, not the `big-model`
provider key); they failed at provider invocation with `MODEL_NOT_SUPPORTED`
before any successful model call. The first failed runtime was not retained;
the second failed event history is preserved under
`.steerbox/p44-live-same-task/failed-codex-key/`. Even if those failed requests
are counted, five provider attempts were made, within the six-call ceiling.
A later offline read-only verification using a clean release binary built from
commit `5b4352a79c741272e3840203e5896e7ed44f94d9` (SHA-256
`sha256:63deed1ad22ffc81697920cd0a1dd2bdd918960a6edf73cd76665a74e2e13dfd`)
also verified the apply chain, feedback claim/model-call/evidence boundary and
current source bytes; it used no model call and before/after hashes of runtime
and workspace were identical.

## Scope and profile

- Existing third-party Chat relay: `provider=relay`, protocol
  `openai-compatible-chat`, model `deepseek-v4.1-flash-1017`, endpoint
  `https://big-model.smart-agi.com`, `reported_token_limit=8192`.
- Credential is referenced only as `env:STEERBOX_TEST_API_KEY`; the value is not
  present in commands, logs, results or this record. Evidence scanning found no
  credential string.
- Synthetic isolated Git workspace containing only `README.md` and
  `src/greeting.rs`; the authorized source was `src/greeting.rs` with pre-apply
  SHA-256 `sha256:9d20e6860ffbf7dbe0ebe5c615ca0de97b211b9a896d0af5c87dc8e5f42ecc9a`.
- The objective and observation reused the prior successful source-proposal
  wording. No private user data was present.

## Live chain

1. `init` with the existing relay template created project
   `p44live-20261228-154339`; `config validate` and `config check-credential`
   passed (credential presence only, no network).
2. `loop preflight-source-proposal --max-iterations 3 --retain-task once`:
   `status=ready`, `max_calls=3`, `task_handoff=true`,
   `authorization_sha256=sha256:f706fc656a8fba37ab9174aa6af12e938bbba2e055b2d75e8c39c1432ffc2c4f`,
   handoff budget `max_attempts=3`, `max_steps=5`, `max_model_calls=4`,
   `max_tool_calls=7`; root workspace ref
   `sha256:ea36c3d705f0a70893d1726e938f2a61d44831574b387c643c8cd3e11d98a89b`.
3. `loop provider-source-proposal` succeeded: `status=proposed`,
   `iterations=2`, `written=false`, `tests_run=false`,
   `task_run_id=task-propose`, `attempt_id=loop-propose:attempt:1`,
   `attempt_status=waiting_human`, `task_run_status=running`, decision SHA-256
   `sha256:6206cdeb06364bc205437ae71070f7f182961074f1f2fe7ca046f4d49ac08c66`.
   The private proposal is `proposal.json` (622 bytes). The workspace source
   remained unchanged.
4. `dev review-source-set-in-task` and `dev apply-source-set-in-task` run as the
   trusted operator of the isolated synthetic workspace: approval digest
   `sha256:a2d2d26c4464ad2e6b70493fbcb4d5b78ca5e4c69c404720da1f6596474eaefb`,
   apply loop `task-propose-source-apply-2`, child Attempt
   `task-propose:attempt:2`, `verification_event_id=step-1:bytes_verified`,
   verification sequence 41, byte verification passed. Source changed from
   `sha256:9d20e686...` to `sha256:920009e5...`; only the unique `"Hello"` line
   became `"Hi"`. This is not a real human approval of user code.
5. `loop preflight-source-feedback` accepted the closed apply receipt and returned
   `status=ready`, `max_calls=1`, `source_files=0`,
   `source_binding=metadata_only`, feedback Attempt
   `task-propose:attempt:3`, feedback Loop
   `task-propose-source-feedback-3`, apply result SHA-256
   `sha256:56cd7e6872c6dadba8864e697db93b13ca1cdf3901c47df0ccf3dbfd77f702a0`.
6. `loop provider-source-feedback` completed with `decision=complete_loop`,
   `iterations=1`, `tools_used=false`, `source_inspected=false`,
   `task_run_status=succeeded`, `attempt_status=succeeded`,
   `verification_status=not_run`, `loop_status=completed`. The feedback call
   proposed no action. The root TaskRun has exactly one `task_run_started` and
   one `task_run_succeeded`; the three Attempts are:
   proposal `waiting_human`, apply `succeeded/passed`, feedback
   `succeeded/not_run`. The completed loops are the proposal loop, the
   deterministic apply loop and the feedback loop.

## Model usage

- 3 successful model calls, all finish reason `stop`: input 3156, output 872,
  reasoning 460, reported total 4028 tokens; tool calls 2 (source proposal
  read/propose), no feedback tool calls.
- No fallback, correction, retry or additional model call was enabled. The
  feedback prompt carried only closed metadata and caller observation; no
  source bytes or tools.

## Independent read-only verification

After commit `5b4352a`, `dev verify-source-in-task` was run against the retained
runtime backup and current workspace with the original proposal selector and
`--apply-result`. It returned `status=verified`, `bytes_verified=true`,
`tests_run=false`, `root_task_status=succeeded`, apply loop
`task-propose-source-apply-2`, apply Attempt `task-propose:attempt:2`, feedback
Attempt `task-propose:attempt:3`, feedback loop
`task-propose-source-feedback-3`, approval `sha256:a2d2d26c...`, verification
event `step-1:bytes_verified` at sequence 41, and
`source_binding=verified_model_proposal`. The verifier recomputed the apply
approval digest, independently re-derived the proposal source, checked the
unique apply chain/policy/step/approval evidence, current workspace bytes, and
the feedback phase: source_feedback claim, unique feedback Attempt/model call,
complete_loop/no-action, step/loop/attempt evidence and root success. Runtime and
workspace file hashes were identical before and after; no approval was consumed
and no model was called. Evidence:
`.steerbox/p44-live-same-task/evidence/verify-in-task.json`,
`verify-runtime-before.sha256`, `verify-runtime-after.sha256`,
`verify-workspace-before.sha256`, `verify-workspace-after.sha256` and
`verify-binary.sha256`. The verifier validates the durable event chain; it does
not recompute `prompt_hash` from rendered prompt bytes, prove the real model
identity or reconcile billing.

## What this establishes

This is the first live same-TaskRun source feedback evidence: a real
third-party Chat model, through the retained TaskRun path, proposed a bounded
source change; the isolated operator reviewed and applied it as a child
Attempt; the same root TaskRun then ran one tool-free metadata-only feedback
model call and completed. It demonstrates actual initialization, third-party
relay configuration, install/use of the clean binary, real model calls and the
proposal → review → apply → feedback state machine without a separate TaskRun.

It does **not** establish prompt-byte/hash integrity, real provider identity or
billing for the feedback call, a second source proposal, production
continuation/resume, functional tests (`tests_run=false`),
a real human approval, general source/Bash development, cross-provider fallback,
Messages/Responses native tools or SSE, billing reconciliation, or full P1-P4 /
Phase 1 acceptance.

## Evidence

- Live evidence root: `.steerbox/p44-live-same-task/evidence/`
  - `final-summary.json`, `status.json`, `status-proposal.json`,
    `status-apply.json`, `status-feedback.json`, `events-list.json`;
  - `preflight-proposal.json`, `proposal-run.json`, `proposal.json`,
    `review.json`, `apply.json`, `feedback-preflight.json`, `feedback-run.json`;
  - `final-runtime/` (copy of the final event/model-call/state directory);
  - `binary.sha256`, `source-commit.txt`, `workspace-after.diff`;
  - `verify-in-task.json`, `verify-*.sha256`, `verify-binary.sha256`.
- Isolated workspace: `.steerbox/p44-live-same-task/workspace/` (synthetic Git
  workspace; after image only `M src/greeting.rs`).
- Clean release build log: `.steerbox/p44-live-build.log`.
