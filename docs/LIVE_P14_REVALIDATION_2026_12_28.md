# Live P1-P4 revalidation on 2026-12-28

Status: current-session live evidence. This does not complete P1-P4 joint
acceptance. This record covers the first authorization of at most three paid
model calls; all three were used. A later, separate three-call authorization is
recorded in [LIVE_SOURCE_PROPOSAL_2026_12_28.md](LIVE_SOURCE_PROPOSAL_2026_12_28.md);
it used two and left one unused. A further three-call batch is recorded in
[LIVE_CANCEL_AND_PROTOCOL_REVALIDATION_2026_12_28.md](LIVE_CANCEL_AND_PROTOCOL_REVALIDATION_2026_12_28.md);
it used all three calls. A final conditional two-call Messages retest
authorization is recorded in
[LIVE_MESSAGES_RETEST_2026_12_28.md](LIVE_MESSAGES_RETEST_2026_12_28.md); it used
one call. Cumulatively, the authorization ceiling is eleven calls, nine used,
and two unused; the unused calls remain restricted to the source-proposal batch
and the untriggered conditional retest.

## Source and binary provenance

- Source commit used for the clean build: `218beec8ca8265020af05e93285e461f00438d14`.
- Clean binary: built from a `git archive HEAD` snapshot in an isolated
  directory, release profile, installed copy SHA-256
  `sha256:97bbb460521a1a1daab668c9979db8f4d5eaa9134ae1543c9e6956dccc74f97e`.
- Calls 1 and 2 used a worktree build SHA-256
  `sha256:1ecbd643415a496b0388f4df1af7bcdeda7fed6bcf3b1fcbc048737d92a60493`.
  The only source difference affecting the release build relative to that HEAD
  was the pre-existing uncommitted `src/approval_clock.rs` additions; those
  additions are not wired into the provider or authorization path. Call 3 was made specifically to obtain a
  clean-HEAD live Markdown result. Call 2's live-cancel result is therefore
  supplemental evidence, not a clean-HEAD binary result.
- Profile: `relay`, model `deepseek-v4.1-flash-1017`, protocol
  `openai-compatible-chat`, `reported_token_limit=4096`, HTTPS endpoint from
  the existing third-party relay profile. The credential was passed only via
  the child process environment; evidence scans reported `credential_ok=true`
  and no credential leaks.

## Calls

| Call | Binary | Task | Result | Reported tokens |
|---|---|---|---|---|
| 1 | worktree (`1ecbd...`) | Markdown append | completed, verification passed | in 643, out 303, reasoning 158, reported total 946 |
| 2 | worktree (`1ecbd...`) | pure observation + in-flight stdin cancel | cancel applied, loop/task cancelled | in 307, out 95, reasoning 67, reported total 402 |
| 3 | clean HEAD (`97bb...`) | Markdown append | completed, verification passed | in 647, out 313, reasoning 115, reported total 960 |

All three model calls had `finish_reason=stop`; no failed model-call record was
produced. Totals across the three authorized calls: 1,597 input, 711 output,
340 reasoning, 2,308 reported total. Local evidence records no price: the two
Markdown usage queries report `priced_calls=0` and `estimated_usd=null`, while
the cancel model-call row has `estimated_cost=null`; the actual relay invoice has
not been reconciled. The two Markdown probes were invoked with
`--skip-observation`: their summaries retain the script's original
`model_calls_planned=2` plan value, but `observation_skipped=true` and actual
model-call coverage is one call each.

### Clean-HEAD Markdown call (canonical live write evidence)

- New isolated project `p14live-20261228-005228-432f82ac`, `README.md`-only
  append scope, `--authorize-markdown once --append-only once`, no retry,
  fallback, feedback, correction or repair.
- Preflight returned `preflight=passed ... execution=disabled
  credentials=not_checked transport=not_checked history=not_checked`;
  `config check-credential` returned `credential=ready network_used=false`; the
  authorized run then completed.
- Exit 0; output included `decision=CompleteLoop loop_status=Completed
  scope=markdown`.
- Model usage: `finish_reason=stop`, input 647, output 313, reasoning 115,
  reported total 960; `tool_call_count=2` (append plus link verification);
  no failure rows.
- `execution summary`: `success/completed/passed`, verification sequence 15.
- `execution verify-markdown`: `verified=true`,
  `artifact_status=matches_checkpoint`, `content_hash_matches=true`,
  `missing_local_links=0`.
- `model-call coverage`: one started call, one matched success, zero gaps,
  zero failures.
- Workspace `README.md` changed only by appending `## Phase 1 Acceptance`,
  from `sha256:72185b1d150c22e8a158c96b5a7daa706c7cccabf1b728055e32dfcff785c9c8`
  to `sha256:bba8c021bff2042b637ae1765276e5b0a7b2b4784a8b8f65d3b2216abdd01d95`.
- Evidence: `.steerbox/p14-live-20261228-current/evidence-markdown-clean/`.

### In-flight stdin cancel call

- New project `p14cancel-20261228-005007-ac750d44`; pure `loop provider` call
  with `--stdin-commands once` and a Python observer. The observer watched the
  event log for `model_call_started`, then wrote one cancel `UserCommand` to the
  provider process's stdin.
- Timeline (UTC): `model_call_started` at `07.718644`; cancel sent at
  `07.720706`; `model_call_completed` at `10.314817`. The observer records
  `model_completed_present_at_send=false`: the command was submitted while the
  request was in flight, about 2.6 seconds before the model terminal event.
- The command was classified while the request was in flight (pending at
  `07.727324`, classified at `07.926260`) and applied at a safe boundary after
  `model_call_completed` (applied at `10.318149`). Listed by `sequence_no`, the
  event order included `model_call_started` → `model_call_completed` →
  `step_completed` → `interrupt_requested` → `loop_cancelled` →
  `interrupt_applied` → `user_command_applied` → `task_run_model_settled` →
  `attempt_finished` → `task_run_cancelled`. The final three `occurred_at`
  values are not strictly monotonic (`task_run_model_settled` 10.318181,
  `attempt_finished` 10.318084, `task_run_cancelled` 10.318105).
- `loop_cancelled=true`, `loop_completed=false`, `task_run_cancelled=true`,
  `task_run_succeeded=false`, command status `applied`, process exit 1 with
  `foreground provider run cancelled at a safe boundary`.
- Model call completed normally with input 307, output 95, reasoning 67,
  reported total 402, `tool_call_count=0`, verification `not_run`; no failure
  rows.
- This cancels at a safe boundary after the network response; it does not abort
  an in-flight HTTP request and is not evidence of network-level interruption.
- Evidence: `.steerbox/p14-live-20261228-current/evidence-cancel/`.

## Not yet proven

- Anthropic Messages native tools/streaming/continuation. The later clean-HEAD
  batch first recorded the Messages endpoint as reachable but safely rejected;
  a subsequent authorized retest succeeded for restricted pure-observation
  live. See [LIVE_MESSAGES_RETEST_2026_12_28.md](LIVE_MESSAGES_RETEST_2026_12_28.md).
- Real cross-provider fallback and live retry paths. A Messages provider
  response failure record exists, but no retry or fallback live path was
  exercised.
- Actual relay billing reconciliation.
- A generic source/Bash development task or a same-TaskRun/Attempt source
  feedback loop. A real model-driven source proposal followed by isolated
  operator review, apply and byte verification is recorded separately in
  [LIVE_SOURCE_PROPOSAL_2026_12_28.md](LIVE_SOURCE_PROPOSAL_2026_12_28.md);
  it does not close the same-run or functional-test gaps.
