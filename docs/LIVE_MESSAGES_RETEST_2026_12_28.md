# Messages live retest on clean HEAD on 2026-12-28

Status: current-session live evidence from a fourth authorization, for at most
two paid calls: one initial Messages retest and, only if that failed and an
offline fix was possible, one verification call on a newly built binary. The
initial call succeeded, so only one call was used. The conditional second call
was not triggered and is not reusable for another task. Cumulatively, the
session ceiling is eleven authorized calls, nine used and two unused; the two
unused calls are restricted to the source-proposal batch and this untriggered
conditional retest respectively. This record does not complete Phase 1 or all
of P1-P4.

## Source and binary provenance

- Source commit: `2e0ec838dd3d57128a22d0c026e19742f083ee6e`.
- Clean binary: built from a `git archive HEAD` snapshot in an isolated
  directory, release profile. Installed copy
  `.steerbox/p32-live-clean-2e0ec83/steerbox`, SHA-256
  `sha256:617bb0256f1bee0774a5a32d2aa8190e313cf7b6708d0b1455c23c5a5327470e`.
- Profile: provider `relay`, model `deepseek-v4.1-flash-1017`, protocol
  `anthropic-messages`, endpoint `https://big-model.smart-agi.com` (adapter
  path `/v1/messages`), `reported_token_limit=4096`.
- The credential was passed only through the child process environment; the
  probe reported `credential_ok=true` and no credential leak.
- No tools, retry, fallback, feedback, correction or workspace action was
  enabled. The probe used `loop provider --stdin-commands once`.

## Setup and result

- `config validate` on the template, `init`, `config validate` on the new
  project, `config check-credential` and `loop preflight-provider` all exited
  0 before the single model call.
- New project `p14cancel-20261228-080010-8af5e63b`; one real model call.
- `model_call_started` at `08:00:10.942669916`; `model_call_completed` at
  `08:00:14.630654405` with `finish_reason=end_turn`; no `model_call_failed`
  and no failure row.
- Model-call usage: input 306, output 93, latency 3682 ms. The successful
  `ModelCallRecord` has `reasoning_tokens=null` and
  `reported_total_tokens=null`; the Anthropic usage mapping does not record
  those fields. `estimated_cost` is null; actual relay billing was not
  reconciled.
- The observer recorded `model_completed_present_at_send=false`: cancel was
  written to stdin at `08:00:10.947360`, before the event log contained a
  model-completion event. The model completed first; cancel was applied at the
  safe boundary: `cancel_command_status=applied`, `loop_cancelled` at
  `08:00:14.633007169`, `task_run_cancelled` at `08:00:14.633017203`. There is
  no `loop_completed` or `task_run_succeeded`. The run exited 1 because it was
  cancelled; the probe reported `success=true` and exited 0.
- Events: `task_run_started`, `attempt_started`, `loop_started`,
  `task_run_model_step_consumed`, `step_started`, `model_call_started`,
  `model_quality_assessed`, `model_call_completed`, `step_completed`,
  `interrupt_requested`, `loop_cancelled`, `interrupt_applied`,
  `user_command_applied`, `task_run_model_settled`, `attempt_finished`,
  `task_run_cancelled`.
- Evidence: `.steerbox/p32-live-messages-2e0ec83/evidence-messages/`.

## Interpretation

The immediately preceding clean-HEAD Messages probe on commit `79f287b` used the
same profile, model and endpoint and failed in the adapter with
`UnsafeTermination` (`failure_class=response_unmappable`, stderr
`provider termination cannot authorize a decision`). That failure record did not
retain the raw response, `stop_reason` or content-block types.

Between that probe and this retest the stop-reason allowlist was not widened;
the material parser change was accepting `thinking` / `redacted_thinking`
blocks around exactly one text decision block. This retest returned
`finish_reason=end_turn` and completed successfully, which is consistent with
the earlier rejection having been caused by a reasoning content block. Because
the failed response's stop reason and block types were not retained, this
causal attribution remains an inference, not a direct observation. The new safe
`finish_reason` failure diagnostic would distinguish those cases on a future
rejected response.

## Boundaries

Closed for this exact profile/endpoint/model: restricted pure-observation
`anthropic-messages` live success. Still open: Messages native tools, streaming
and continuation; other protocol capabilities; response block-shape validation
beyond accepting reasoning block types; real cross-provider fallback; actual
relay billing reconciliation; general source/Bash development; same-TaskRun
feedback; and the rest of Phase 1. The untriggered conditional retest call is
not available for other work without a new explicit authorization.
