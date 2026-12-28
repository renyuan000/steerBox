# Clean-HEAD cancel and Responses/Messages live probes on 2026-12-28

Status: current-session live evidence from a third explicit authorization of at
most three paid model calls. All three calls were used. A later conditional
two-call Messages retest authorization used one call; see
[LIVE_MESSAGES_RETEST_2026_12_28.md](LIVE_MESSAGES_RETEST_2026_12_28.md).
Cumulatively, the authorization ceiling is eleven calls, nine used and two
unused; the unused calls remain restricted to the earlier source-proposal batch
and the untriggered conditional retest. No retry, fallback, feedback, correction
or workspace action was enabled. This record does not complete Phase 1 or P1-P4
joint acceptance.

## Source and binary provenance

- Source commit: `79f287b37946f268ed4a5c9ea86c620955a6b494`.
- Clean binary: built from a `git archive HEAD` snapshot in an isolated
  directory, release profile. Installed copy
  `.steerbox/p30-live-clean/steerbox`, SHA-256
  `sha256:59da0f0fdcba19c7879f39160eb3ffc2dd46cba3f57da6ad615d4b7a5514da0d`.
- Offline install smoke on the same clean binary in an isolated writable
  `/temp`: `config validate`, `init`, `config validate` and `status` all exited
  0. The fresh project reported `schema_version=1` with empty loops, commands
  and approvals. Evidence: `.steerbox/p30-offline-smoke/`.
- Profile backend: `relay`, model `deepseek-v4.1-flash-1017`,
  `reported_token_limit=4096`. The credential was passed only through the child
  environment; each probe reported `credential_ok=true` and no credential leak.
- No probe wrote a workspace source file. Runtime projects were created under
  the isolated `/temp` mount; the redacted evidence snapshots were written under
  the repository's gitignored `.steerbox/` directory. The three calls used the
  clean release binary and the same explicit credential source.

## Calls

| Call | Task | Protocol | Result | Recorded usage |
|---|---|---|---|---|
| 1 | pure observation + in-flight stdin cancel | `openai-compatible-chat` | model call completed; cancel applied; loop and TaskRun cancelled | input 307, output 103, reasoning 80, reported total 410 |
| 2 | pure observation + in-flight stdin cancel | `openai-responses` | model response accepted; one model call completed; cancel applied; loop and TaskRun cancelled | input 306, output 116, reasoning 94, reported total 422 |
| 3 | pure observation + in-flight stdin cancel | `anthropic-messages` | provider call reached the model, then failed safely in response mapping; loop and TaskRun failed | input 306, output 74; reasoning and reported total not recorded on the failure row |

Local evidence records no price; `estimated_cost` is `null` and no relay invoice
was reconciled. The Messages failure token counts come from the model-call
failure record, not a successful usage row.

### Call 1: clean-HEAD in-flight cancel

- New project `p14cancel-20261228-050104-72d4515d`; one `loop provider` call
  with `--stdin-commands once`, no tools and no workspace action.
- Timeline (UTC): `model_call_started` at `05:01:04.352044526`; observer saw the
  start at `05:01:04.352358`; cancel written to stdin at
  `05:01:04.352447`; `model_call_completed` at `05:01:08.695487998`;
  `loop_cancelled` at `05:01:08.698309285`; `task_run_cancelled` at
  `05:01:08.698320454`.
- The observer recorded `model_completed_present_at_send=false`. The cancel
  command was accepted while the model call was in flight and applied at the
  safe boundary after the model response; it did not interrupt the HTTP request.
- The command reached `status=applied`. The run exited 1. Events include
  `model_call_started`, `model_call_completed`, `interrupt_requested`,
  `loop_cancelled`, `interrupt_applied`, `user_command_applied`,
  `attempt_finished` and `task_run_cancelled`; there is no `loop_completed` or
  `task_run_succeeded` and no model failure row.
- This closes the previous clean-HEAD in-flight-cancel evidence gap.

### Call 2: OpenAI Responses pure-observation live probe

- Explicit profile `endpoint_protocol=openai-responses`, provider `relay`,
  endpoint `https://big-model.smart-agi.com/v1` (so the adapter uses
  `/v1/responses`). Config validation, `config check-credential` and
  preflight-provider passed before the one call.
- New project `p14cancel-20261228-050231-0b63ec6c`; pure observation with
  `--stdin-commands once`, no tools, no retry and no Chat fallback.
- `model_call_started` at `05:02:31.605521041`; model call completed at
  `05:02:34.716349908` with decision `complete_loop`; `finish_reason=stop`;
  no `model_call_failed`. Cancel applied (`loop_cancelled` at
  `05:02:34.722435922`, `task_run_cancelled` at `05:02:34.722451064`), with no
  `loop_completed` or `task_run_succeeded`.
- Results: `model_call_completed=true`, `model_call_failed=false`,
  `run_returncode=1`, `cancel_command_status=applied`, `credential_ok=true`,
  probe exit 0. This is restricted pure-observation live evidence for the
  Responses protocol; it is not native-tool, streaming, continuation or
  Markdown-responses acceptance.

### Call 3: Anthropic Messages live probe

- Explicit profile `endpoint_protocol=anthropic-messages`, provider `relay`,
  endpoint `https://big-model.smart-agi.com` (adapter path `/v1/messages`).
  Config validation, `config check-credential` and preflight-provider passed
  before the one call.
- New project `p14cancel-20261228-050242-b3f316ae`; pure observation with
  `--stdin-commands once`, no tools, no retry and no Chat fallback.
- `model_call_started` at `05:02:42.680656087`; the provider call returned
  enough for the failure record to contain input 306 and output 74 tokens, but
  the adapter failed with `failure_stage=provider_response`,
  `failure_class=response_unmappable`. The run stderr reported:
  `steerbox: model adapter failed: provider decision output rejected:
  provider termination cannot authorize a decision`.
- This is the adapter's `UnsafeTermination` rejection in the provider
  termination/content safety check, not a pre-call configuration failure. The
  failure row does not retain the raw response, selected `stop_reason` or
  content-block types. The cancel command was accepted by stdin but recorded
  `status=classified`, not applied; no `loop_cancelled` was emitted. The run
  ended `model_call_failed`, `step_failed`, `loop_failed`, `task_run_failed`.
- Consequence within this batch: Anthropic Messages live acceptance remained
  open. The probe proves the configured Messages endpoint was reachable and
  returned a response with usage, but the current adapter safely rejected its
  termination/content structure. A later authorized single-call retest
  succeeded after the reasoning-block support; see
  [LIVE_MESSAGES_RETEST_2026_12_28.md](LIVE_MESSAGES_RETEST_2026_12_28.md).
  This result did not authorize relaxing termination checks, and none were
  relaxed.

## Evidence and boundaries

- Evidence directories:
  - `.steerbox/p30-live-cancel-79f287b/evidence-cancel/`
  - `.steerbox/p30-live-protocol-79f287b/evidence-responses/`
  - `.steerbox/p30-live-protocol-79f287b/evidence-messages/`
  - `.steerbox/p30-offline-smoke/`
- All three authorized calls in this batch are now used. No further paid calls
  should be made without a new explicit authorization.
- Closed or narrowed: clean-HEAD in-flight cancel (closed); Responses
  pure-observation live (one successful call, restricted scope); Messages live
  endpoint reachability (proven) with adapter-level safe rejection (still not
  accepted in this three-call batch; the later retest succeeded).
- Still open: Messages native tools/streaming/continuation, real cross-provider
  fallback, actual relay billing reconciliation, general source/Bash
  development, same-TaskRun/Attempt source feedback, and the rest of Phase 1
  formal acceptance.

## Offline follow-up after this record

No live re-probe was performed within the three-call batch. To make the
Messages rejection diagnosable without storing provider prose, the Anthropic
adapter was extended to retain a safe `finish_reason` classification on
generation rejection failure records and to accept `thinking`/
`redacted_thinking` content blocks around exactly one text decision block.
Tool/unknown blocks and unapproved stop reasons still fail closed. A later
single-call retest with a new authorization then succeeded on the same profile,
model and endpoint; see
[LIVE_MESSAGES_RETEST_2026_12_28.md](LIVE_MESSAGES_RETEST_2026_12_28.md). The
old failure record above remains the authoritative result of the three-call
batch; the retest does not retroactively change it.
