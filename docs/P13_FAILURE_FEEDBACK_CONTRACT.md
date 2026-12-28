# P13 Failure-Feedback Contract

## Scope

This contract defines one Phase 1 P13 fixed empty-sum vertical slice:

> real pre-fix failure -> safe diagnostic projection -> model repair candidate -> new approval, build, and test -> evidence linked to the same TaskRun

It does not expand the Phase 1 boundary into a general coding agent, autonomous scheduler, or generic agent framework. Existing P13 status and acceptance scope remain in [PHASE_1_TODO.md](PHASE_1_TODO.md), [PHASE_1_CONTRACTS.md](PHASE_1_CONTRACTS.md), and [PHASE_1_VALIDATION_PLAN.md](PHASE_1_VALIDATION_PLAN.md).

## Current Implementation

The following are existing capabilities, not proof that the requested end-to-end loop exists:

- [`compiler.rs`](../src/loop_controller/empty_sum/compiler.rs) runs the fixed build in isolation with bounded resources. Calibration and counterfactual baseline builds discard stdout and stderr. A published candidate build drains stderr while retaining at most 1 MiB, and only attempts a narrow projection for a complete, recognized rustc error stream; raw output is never placed in the receipt. Unsupported, mixed, malformed, or over-limit output yields no projection. The projection is advisory metadata only, not authenticated evidence or authority to call a model or write source.
- [`test_executor.rs`](../src/loop_controller/empty_sum/test_executor.rs) captures bounded test output to evaluate fixed checks. Its failure receipt contains fixed stage/category/case fields and numeric metadata such as status and byte counts; it does not persist the raw output as failure text.
- Fixed build and fixed test each have a separate, consumable approval bound to their intent and evidence. Verification rejects uncertain build state and does not accept a stale or mismatched artifact as the current build.
- [`TaskRun::start_attempt`](../src/domain.rs) supports parent-child Attempts and in-memory budget accounting. This does not establish that the fixed build/test CLI uses one shared, durably recoverable TaskRun or restores its cumulative budget across processes.
- [`RecoveryInput`](../src/recovery_input.rs) can persist a caller-supplied runtime snapshot and compare configured source boundaries; its assessment currently never authorizes resume and does not reconstruct the complete TaskRun/Attempt graph from EventLog facts. A matching snapshot is not a resume capability.
- [`source_patch::check_history`](../src/loop_controller/source_patch.rs) rejects reuse of run identities with relevant prior event, model-call, checkpoint, side-effect, trace, approval, or tool-call history, including an already-used TaskRun ID. It cannot be reused unchanged for another Attempt under the same root TaskRun. A lineage-aware gate is required; it must verify the completed parent Attempt and unique child Attempt/call/intent identities while retaining the existing duplicate-action and consumed-approval protections. It must not disable or bypass replay checks to make retries work.
- The existing post-publication baseline comparison is a counterfactual comparison, not proof that the model observed a real pre-fix failure and repaired it.

Therefore, the fixed build/test chain does not currently provide compiler/test failure text to a subsequent model call, and the complete real-failure-to-repair TaskRun lineage remains unimplemented/unverified.

## Evidence Contract

Every accepted record must be derived from locally re-read, schema-validated evidence. A model assertion, a caller-supplied path, or a receipt field alone is not provenance.

The root TaskRun and each Attempt must be linked explicitly. For each Attempt retain at least:

- `task_run_id`, `attempt_id`, `parent_attempt_id`, `attempt_no`, `reason`, start/end time, terminal status, and verification status;
- source candidate digest and the exact fixed recipe/toolchain identity used;
- pre-fix or post-fix execution receipt reference and digest, with its producer, schema/version, stage, fixed outcome/category, exit status, and bounded-output metadata;
- diagnostic projection reference and digest, projection schema/version, source receipt digest, source kind (`compiler` or `test`), projection policy/version, and whether projection completed safely;
- candidate proposal identity and the separate source-publication approval identity/status, bound to the exact candidate digest and authorized workspace/path;
- build intent digest and approval request identity/status for each candidate;
- test intent digest, the exact verified build receipt/artifact digests it consumes, and its distinct approval request identity/status;
- evidence references attached to the corresponding Attempt and root TaskRun.

Approval records must identify the exact candidate/intent and operation. Each candidate's build and test are separate one-time authorizations; approval for an earlier candidate, baseline, or operation cannot authorize a later candidate. Store only approval metadata and references, never credentials or authentication payloads.

The above are required evidence fields/relationships, not a claim that matching event types or durable TaskRun storage already exist. Any new event or receipt type must be versioned and documented before implementation. Suggested event names, if needed, are explicitly proposals: `p13_pre_fix_verification_recorded`, `p13_diagnostic_projection_recorded`, `p13_repair_candidate_recorded`, `p13_candidate_build_recorded`, and `p13_candidate_test_recorded` (**suggested names only; not existing event types**).

## Pre-fix parent reference v1

The optional read-only `failed_parent` in a reproduction inspection uses schema
`empty-sum-v1:failed-parent:1`. It reports only the root and initial Attempt IDs, the
sequence of the matching failure and `repair_authorized=false`. It is not a claim or
permission. Existing reproduction receipts without a bound history remain inspectable.

This statement applies when the current implementation can reconstruct the receipt's
exact recipe and test executor identity. It does not establish cross-version inspection:
the current inspector reconstructs those identities from the running binary, so a
runner or test-executor change can make older receipts unavailable for inspection even
when their bytes remain intact. Versioned, read-only historical verification remains
to be designed and tested. Such verification must preserve the original identities;
it must not turn an old approval into authority to execute a new recipe.

Use existing v1 TaskRun events, not a new event type. The root is `p13-<build-intent hex>`
(full digest, including project, reproduction key, workspace, source and recipe in the
hashed intent), task ID is the reproduction key, workspace_ref is the workspace root
hash, and the only Attempt is `<root>:attempt:1`. Require this ordered root history:

1. `task_run_started` with a finite reported token budget, then `attempt_started`
   (initial), both no later than the original build approval request.
2. After the verified original test completes, `task_run_verification_failure_consumed`,
   `task_run_evidence` and `attempt_finished` (failed, `functional_test_failed`).
   Both evidence lists must equal the ordered references `p13:v1:<role>:sha256:<hex>`
   for roles `build`, `test`, `receipt`, `diagnostic`, respectively the two intents,
   the original test receipt bytes and the re-derived projection. No child or call yet.

Check the pinned event snapshot and approval records together. Incomplete, ambiguous,
out-of-order, exhausted or conflicting history omits the reference; it never changes the
test verdict. This check covers the initial failure only, not a general continuation gate.
It cannot attest to external effects or reconcile cost reservations. Never backfill a
parent from a historical reproduction after the fact.

Two explicit Linux commands produce this history. Neither dispatches a model, requests
approval, runs the recipe, writes source or grants continuation. The start requires a
positive configured reported-token limit. The fixed v1 envelope reserves no money: its
count ceilings are 4 steps, 3 tools, 1 model call, 2 Attempts, 0 revisions, 2 no-progress
steps, 2 identical actions and 2 consecutive verification failures. These are limits,
not permission; the independent monetary, execution and recovery gates still apply.

- `dev begin-empty-sum-reproduction <config> <key> <workspace> <build-intent-sha256>`
  appends the first two records before any matching build request. No implicit start.
- `dev record-empty-sum-failure <config> <key> <workspace> <verification-key> <build-intent-sha256>`
  rechecks the exact original inputs, consumed approvals and completed failure while
  holding the original history lock. It appends the remaining three records only when
  replay of the combined history matches the parent reference above.

Each batch must fit the bounded event history. A write or synchronization error may
leave a prefix or all records visible. This is not a transaction; inspect before taking
any further action. A partial or duplicate root must never be replaced or replayed.

## Single repair reservation v1

The trusted Linux host may reserve the only repair slot without sending anything. It
must recheck the original receipt, approvals, exact failed parent and original inputs
under the same event lock. Use one v1 `attempt_started` event for `<root>:attempt:2`
with reason `retry`, the initial parent ID, route and prompt IDs, and a required-for-this-path
non-null `repair_claim` object (schema `empty-sum-v1:repair-claim:1`). The claim binds the
parent failure sequence, ordered evidence, verification key, fixed call ID, price revision,
provider/endpoint/model, input/output ceilings, four integer nano-USD/token rates, local
monetary ceiling and reserved amount to the intent digest. No prior publication, prior
call or sibling may claim the same slot. The first call of loop `<root>-repair` has
the same ID. Reject that loop identity in both directions, even for a different task.
Before writing any observation events, also reject an Attempt that aliases the
original parent or its child. The canonical claim event ID reserves the slot even
when a damaged payload no longer carries the call ID.
A held TaskRun cannot start an ordinary controller. Generic attempt starts with similar
identifiers and no fixed failure evidence keep their normal retry semantics.
Check the composed call ID before model budget consumption, including nonstandard
step names. Hold the event writer and approval lock, then both model append locks
(success before failure) through the claim append. Both model journals must be
valid and sealed, with no matching task or call. This serializes cooperating writers
during the check and append; it is not a transaction across files or a guarantee
against a later independent ledger write. Reconcile again before any dispatch.

The amount holds the most expensive input bucket plus maximum output. Reject overflow,
insufficient headroom or missing rates. One reservation occupies the sole call slot; it
is not a sent call, usage report or actual invoice. An interrupted append is uncertain;
never resend or replace on recovery. Replay must retain the hold and reject downstream
lifecycle transitions outside the bound dispatch, invocation and settlement below.
Neither a reservation nor a successful replay grants model, publication, build or test
authority. Cross-store execution checks remain mandatory before any future send.

### One model outcome per repair call

For the canonical call ID `call-p13-<64 lowercase hex>-repair-step-1`,
lock both model journals in success then failure order. Keep both locks through
the write and durability confirmation. Check the ID independently of the task
field. Reject an opposite outcome, differing content, repeated physical matches
or an unsealed journal. A single identical sealed record may be confirmed again
without adding another line. An uncertain write never justifies recording the
opposite result. Other call IDs keep their per-journal append behavior.
This store check does not establish lineage or authorize model execution.

### Output ceilings for prepared requests

For OpenAI-compatible relays the host can set a positive `u32` output ceiling with
`OpenAiCompatibleAdapter::with_max_output_tokens`. Chat Completions encodes
`max_completion_tokens`, Responses encodes `max_output_tokens`. Omitting the
setting preserves the existing request bytes. The exact serialized body enters
the input digest. A receiver with a different ceiling rejects the prepared body
before transport. Do not remove the ceiling and retry if a relay rejects the field.
Anthropic Messages uses `max_tokens`. The adapter rejects zero before hashing
or sending and includes the positive ceiling in the serialized input digest.
The provider can still return higher usage, which must be accounted for in full.
The adapter setting alone does not bind the request to a TaskRun or grant a send.

### Local quote and reservation commands v1

The Linux CLI exposes two explicit steps for the original failure. Both take
the config, reproduction key, workspace, verification key, build intent digest
and absolute path to a local quote. Require a single-link regular file of at
most 4096 bytes containing exactly one strict `CallReservation` JSON object.
Require ownership by the effective user and no mode bits in `07022`.
Check log capacity for one more event before returning a quote.

* `dev quote-empty-sum-repair` constructs the proposed next claim in memory.
  Return `status=quoted` without consuming the slot.
* `dev reserve-empty-sum-repair` additionally requires the exact `review_sha256`
  from that preview. Rebuild the proposal, check the digest and append the
  same claim under the event, approval and both model locks. Return
  `status=reserved` only after the append is acknowledged.

Both reports use `empty-sum-v1:repair-plan:1` with a nested `preview` following
the preflight schema below. Its sequence is prospective until reservation.
The digest includes the proposed sequence, price and profile. An intervening
event or changed quote requires a fresh preview. On uncertain writes inspect
history before any other action. Neither command authorizes sending or modifies
the original source. The trusted host's lower-level reservation API remains
available independently of local model profile configuration.

### Offline repair request preflight v1

The Linux host can request a local preview with
`dev preflight-empty-sum-repair <config> <reproduction-key> <workspace> <verification-key> <build-intent-sha256> <claim-intent-sha256>`.
The last digest comes from the trusted reservation result. Recheck the original
inputs, approval history, failed parent, unique child, unchanged reported-token
limit, reservation, repair markers and both model journals. Require the reserved
provider, local model and `foreground:<model-id>` endpoint ID. Freeze one
non-streaming request with the selected wire model, protocol and output limit.
Only the original `src/totals.rs`, the fixed task and selected diagnostic facts
may enter the messages. Exclude the checker, other files, paths to the workspace,
receipt text and runtime identifiers.

The `empty-sum-v1:repair-preflight:1` report binds the claim, failure projection,
single source path and digest, profile digest, exact adapter input hash and budget
to a review digest. It contains no body, URL, credential reference or transport
handle. It grants no disclosure, send or publication authority. The input token
bound remains unverified. Request bytes alone cannot establish a relay's token
count. Recheck all bindings, approvals and budget before any future dispatch.
The preview adds no lifecycle or accounting events and consumes no approvals.
Model store locking may initialize missing lock files.

### Repair dispatch accounting v1

After a verified claim, allow exactly one v1 `task_run_model_step_consumed`
for the same root, scope and second Attempt, without a loop. Require event ID
`<root>:repair-dispatch:1`, a later sequence, occurrence at or after claim
recording and recording no earlier than occurrence. The closed payload is
`{model_call_id, repair_dispatch: {schema, approval_request_id, preview}}`.
Use the reserved call ID, schema `empty-sum-v1:repair-dispatch:1`, disclosure ID
`disclose-<root>:model:approval` and the entire preflight v1 object above.
Replay must reconstruct the preview from the claim, its sequence, the original
diagnostic reference, protocol and profile and input hashes, including its
review digest. Ordinary runs retain their original closed payload.

This charges one step and one model call before transport. Cold start reports
`dispatch_pending` and requires review, retaining the reservation. An event
alone proves neither approval consumption, delivery, billing nor settlement.
Never infer permission to resend. Allow only the dedicated invocation and
settlement records below. A writer must recheck the actual profile, request,
disclosure and fee authority before recording this event.

### Dedicated source disclosure decision v1

Only after reservation, `dev request-empty-sum-disclosure` and
`dev decide-empty-sum-disclosure` take the config, reproduction key,
workspace, verification key, original build intent digest and exact
`review_sha256` of the reserved repair. Decisions are `approve-once` or
`reject`. Recheck the same inputs, ledgers and derived preview under the
preflight locks. Reject a mismatched review before touching the approval log.

Use the existing approval snapshot schema, a 15-minute lifetime and tool
`disclose_empty_sum_repair_v1`. Both approval session and approval task are
`disclose-<root>`. This namespace does not start another execution. The sole
request ID is `disclose-<root>:model:approval`, with data class
`source_disclosure` and capability `empty-sum-repair-disclosure-v1:<review_sha256>`.
This binds one original source and fixed diagnostic facts to the exact child,
request and relay profile. Refuse a request predating the claim, another grant
for that same capability, or a conflicting record in this namespace. Generic
approval commands cannot register, resolve or consume this reserved tool.
Repeated identical decisions do not renew the grant or authorize a second use.

The `empty-sum-v1:disclosure-decision:1` report is metadata only. Even an
approved disclosure is not permission to spend money, publish or run tests.
These commands never consume the grant or send a request. A later dispatch
must separately check usage limits and require a fresh successful transition
to consumed, with no retry after an uncertain write.

### Trusted dispatch start

Only a trusted Linux host with a separate explicit human decision for one
specific call may start the dispatch. It must supply the exact review digest,
call ID, independently confirmed current tariff, a local ceiling in nano-USD
and explicit acceptance of the unverified input bound. The host must obtain
that decision externally. A quote or disclosure grant cannot supply it.
The local ceiling does not limit a remote invoice.

With event, approval and both model journal locks held, rederive the request,
verify the live disclosure, the fee decision, both log capacities and a trial
replay of the charge. Persist the charge before consuming the grant. Only a
freshly confirmed consumption in this invocation completes the local start.
An uncertain write to either file stops the operation. Even if the approval
still reads approved, a visible charge prevents a second start. The two
writes are not an atomic transaction. An interrupted start requires review.
The initial library entry handles only this local transition. It offers no
CLI dispatch, transport, reusable permit or proof of delivery.

### Operator fee confirmation

Linux `dev request-empty-sum-repair` is a separate trusted-host entry to the
single invocation below. It takes the five original selectors, then requires
these options exactly once in order. The CLI conveys the caller's declaration.
It cannot authenticate the operator or verify the relay's actual prices.

1. `--proposal-dir` selects a private absolute directory. `--credential-source env`
   restricts configured references to the environment resolver.
2. `--authorize-fee-once` requires the reviewed digest. `--model-call-id`
   requires the exact reserved call ID for the build.
3. `--confirmed-tariff-json` requires the independently verified complete
   CallReservation object inline, at most 4096 bytes. `--local-limit-nusd`
   requires a positive decimal integer covering the reservation.
4. `--accept-unverified-input once` and `--accept-actual-invoice once` are
   distinct mandatory declarations. The second accepts the possibility of
   a bill above the local ceiling. Neither persists a reusable fee grant.

Never populate these choices automatically from the quote or the ledger.
Recheck the live grant and the fee decision before resolving any configured
reference. Resolve it once before charging and use that same value on send.
Do not log the arguments, the reference or the credential. An unconfirmed
result requires investigation even when the CLI exits unsuccessfully.

### Single repair model invocation v1

The Linux trusted host may request a proposal as an alternative to the
local-only start. Require an independently approved fee decision, the same
fresh charge and consumption, and a private destination separate from the
workspace and runtime. Prepare the selected protocol and confirm its exact
input hash before charging. Recheck the command inbox at the action boundary.
Only the in-process owner of the fresh start may enter transport once. Release
the event, approval and journal locks before transport. No fallback or retry.

Use v1 `model_call_started` and one of `model_call_completed` or
`model_call_failed` on the task_run aggregate without a loop. Use IDs
`<root>:repair:model_started`, `<root>:repair:model_completed` and
`<root>:repair:model_failed` respectively. Bind the same project, task,
root, second Attempt and correlation as the charge. Require ordered sequence
numbers and times. Use the same closed payload for all three records:
`schema=empty-sum-v1:repair-call:1`, `dispatch_sequence`, `review_sha256`,
`input_hash`, `reported_token_limit`, `model_call_id`, `provider_id`,
`endpoint_id`, `model_id`, `route_decision_id`, `resolved_prompt_pack_id`.
Reconstruct these fields from the dispatch and claim. A start records the
attempt to enter transport, never confirmed delivery. Log a terminal only
after the one matching model journal outcome is confirmed. A completed model
reply does not imply an acceptable proposal, a passing test or task success.
Use only fixed failure categories and numeric usage. Do not persist model
prose, response identifiers or raw failures in events or model journals.

Keep an unresolved charge on interruption, uncertain audit or missing usage.
The reservation is a local estimate. Retain reported overruns in full.
Only an exact, finished response with acceptable usage and a scope-checked
single-file patch may enter private proposal storage. No implicit publication,
build, test or second model request is permitted.

For command checks use the configured project and the root TaskRun or
`<root>-repair` control target. The separate disclosure session is
`disclose-<root>`. Treat a relevant pause, cancellation, takeover, rejection
of the disclosure or unresolved human decision as a veto. Do not apply
commands, renew the stored approval deadline or infer consent from Resume.
Check before charging, before recording the start, before transport and
around private staging. These are snapshots, not an atomic cancellation
of an in-flight provider request.

Coverage identifies dedicated calls from the original claim and charge
even if both model envelopes lose their schema. Require full lifecycle
replay, the exact task and input hash on the journal, non-streaming success
and a journal interval starting at the recorded start and ending no later
than the terminal when present. Missing settlement keeps the hold under
review even when both the model journal and terminal agree.

### Local repair settlement v1

Only the matching terminal of the dedicated invocation permits a single
`task_run_model_settled` event with ID `<root>:repair:model_settled`.
Use the same envelope scope, root correlation and second Attempt. Require
a later sequence and occurrence no earlier than terminal recording. The
closed payload contains `model_call_id`, nullable `input_tokens` and
`output_tokens`, and the closed object `repair_settlement`:

- `schema=empty-sum-v1:repair-settlement:1`, `claim_intent_sha256`,
  `dispatch_sequence`, `terminal_sequence`, `model_outcome` (terminal event type);
- nullable `reported_total_tokens`, `reasoning_tokens`, `cache_read_tokens`,
  `cache_write_tokens` and `output_artifact_ref` (response digest on success,
  null on failure). All nullable fields must be present;
- `local_charge_nusd`, `usage_uncertain`, `cache_estimated`, `overrun`.

Recompute the debit with the immutable claim tariff. Missing or conflicting
usage retains at least the original reservation. Keep any higher computable
charge. Arithmetic overflow leaves an unresolved terminal. Preserve the six
reported counters exactly, without inventing measured totals. Match them,
the outcome and output digest against the sole model journal record. A
terminal without a settlement remains a valid interrupted prefix. Reject a
second settlement or ordinary settlement on the repair. A settled local
estimate cannot authorize publication, retry or resumption. The actual
invoice remains unknown, including when reported usage is complete.

### Read-only inspection of a settled proposal v1

Linux `dev inspect-empty-sum-repair` takes the same original, verification
and build selectors, the reviewed digest and the absolute private directory.
Revalidate the original receipts, reservation prefix, exact request, consumed
disclosure and its original deadline. Require the dedicated charge, start,
successful response and settlement in that order. Refuse competing evidence,
uncertain usage or an overrun. Check the unique, sealed model journal outcome
and the final-only private file against the same response digest. Review the
single replacement against the original source in memory and recheck the
file and directory identities. Return metadata only. This compares current
bytes, without certifying how they arrived. Recheck provenance independently
at any later publication boundary. Never reuse inspection as permission.

### Dedicated repair publication decision v1

For the fixed second Attempt only, recheck the entire settled proposal on
each request and decision. Require both the original review digest and an
independently reviewed publication digest. The latter is the SHA-256 of
the compact JSON array in this order, with the usual `sha256:` prefix:

```text
["empty-sum-v1:publication:1", project_id, root, attempt_id, workspace_ref,
 claim_intent_sha256, model_call_id, settlement_sequence, review_sha256,
 proposal_sha256, source_path, before_sha256, after_sha256]
```

Use one dedicated fixed approval in the existing approval ledger. Both
session and approval task scope are `publish-<root>`. The request ID is
`publish-<root>:source:approval`, tool `publish_empty_sum_repair_v1` and
capability `empty-sum-repair-publication-v1:<publication_sha256>`.
Require a creation time at or after settlement and a 15-minute lifetime.
Reject competing IDs, scope or capability collisions, and any change in
intent. Only approve-once or reject is valid. Repeating the same live
decision cannot extend its deadline. Generic approval operations must
reject this tool. Neither requesting nor deciding consumes the approval,
writes source, calls a model, authorizes builds or runs tests. The
scoped publisher must independently revalidate and consume this exact grant.

### Repair publication loop start v1

Use the already reserved `<root>-repair` loop for one scoped source edit.
The earlier model call has no loop. Its ID stays reserved and this loop
must never make a model call. Only the dedicated publisher may start it
after rechecking the candidate and a live publication approval. Ordinary
controller startup remains forbidden. The start is a durable fence before
consumption, never evidence of consumption, a file write or task success.
An interrupted prefix requires manual review and cannot be started again.

Record one v1 `loop_started` envelope with aggregate type `loop_run`.
Aggregate, correlation and loop IDs equal `<root>-repair`. Use event ID
`<root>-repair:started`, goal ID `goal-<root>-repair`, the original project,
task and root IDs and Attempt `<root>:attempt:2`. Other optional bindings
are absent. Its closed payload is:

```text
{"status":"running","repair_publication":{
  "schema":"empty-sum-v1:publication-start:1",
  "settlement_sequence":<integer>,
  "approval_request_id":"publish-<root>:source:approval",
  "publication_sha256":<digest>, "after_sha256":<candidate digest>
}}
```

Require the dedicated successful, certain, within-budget settlement before
this start, in sequence and timestamp order. Recompute the publication
digest above from the settled run and the distinct candidate digest. Charge
one step and one tool slot at start, including interrupted starts. Do not
charge the same action a second time during replay. Retain the running
child and all parent evidence. The only new loop binding allowed on a
claimed task is this exact validated start. A loop terminal does not finish
the Attempt. Reports must preserve the model settlement separately and
classify publication as requiring review until write evidence is reconciled.

### Reviewed publication write v1

Linux `dev publish-empty-sum-repair` takes the same selector and digest as
the publication request. Revalidate original evidence, model receipt, exact
proposal, workspace and live Once grant under the event and approval locks.
Check command vetoes before start, consumption and write. Append the dedicated
start first. Use the existing edit_source policy and workspace write pipeline.
After consuming the dedicated grant, record `source_patch_authorized` with
its request ID, workspace, path, before/after digests, source_readback_v1
and `publication_sha256`. Never create a second generic edit approval.
The authorization, start, file change and byte verification events all
carry `source_binding: "settled_repair_v1"` and the same `publication_sha256`.
Use the settled model receipt for provenance. Do not attach the generic
`proposal_source` or classify a repair as a manual patch.

Keep the before/after checkpoints, tool, trace, effect and source readback
evidence on this loop. Complete only the loop. A successful
`empty-sum-v1:publication-result:1` reports the verification event, original
task, second attempt, digests and `tests_run:false`. No compilation, model
call, task terminal or retry is implied. On any error inspect the journal
and workspace before intervening. Failure can follow an actual write.

### Published repair build review v1

Linux `dev preflight-empty-sum-recheck` uses the same eight arguments as
`publish-empty-sum-repair`. This read-only review cannot approve, consume,
compile or test. It requires the original verification key and original
build digest, both reviewed digests, and the private final proposal.
Reject any other publication on the same workspace and path.

Rebuild the parent failure and model settlement prefix under the event
and approval locks. Replay the private replacement against the fixed
original in memory. Require the same candidate in the proposal, publication
history and current workspace. Check both fixed inputs, the nine ordered
publication events, consumed grant and model receipt. Keep the original
task and second attempt, with no later competing activity.

The proposed `empty-sum-v1:repair-build:1` intent binds project, root,
attempt, loop, workspace, original build and failure, model call and
settlement, proposal and publication digests, approval ID, verification
event ID and sequence, completion sequence, before/after digests, fixed
inputs, artifact policy and current recipe. Its digest is a review
reference. No ordinary publication key can authorize this build.

### Repair build decision v1

After the eight recheck arguments supply a fresh verification key and the
reviewed repair-build digest. Repeat the full recheck under the journal
locks on request and decision. Require a key distinct from both the
reproduction and pre-fix verification keys. Use the fixed isolated build
tool and `verify-<key>:build:approval`, with session and task scope
`verify-<key>`, capability `empty-sum-recheck-build-v1:<digest>`, and
the fixed 15-minute lifetime. The request must postdate or coincide with
the completed publication. Reserve capacity for the consumption as well.

Never accept another key for an existing decision on the same intent.
Only approve-once or reject is supported. Check human vetoes before
approval. Repeating an identical live decision cannot extend the grant.
This stage does not consume the grant, launch a build, authorize tests,
charge another step or close the task.

### Repair build start v1

Use one v1 `task_run_repair_build_started` envelope. Aggregate type is
`task_run`, aggregate, correlation and task-run IDs are the original root,
event ID is `<root>:repair:build_started`. Preserve the project, task and
second attempt. No goal, loop, step or other optional binding. Closed payload:

```text
{"schema":"empty-sum-v1:repair-build-start:1",
 "build_intent_sha256":<digest>, "publication_sha256":<digest>,
 "publication_sequence":<start>, "verification_sequence":<start+6>,
 "completion_sequence":<start+8>, "verification_key":<new key>,
 "approval_request_id":"verify-<new key>:build:approval"}
```

The nine publication events must precede this start. Require a completed
publication loop and a running second attempt. Replay charges one step and
one tool slot once, preserves the model settlement and increments the root
version. The start schema is reserved and must not appear on another event
type. The start is a fence against a second build even after a crash.
It cannot prove that compilation ran, succeeded, or that the approval was
consumed. Cold reports retain the approval and receipt review requirement.

Under the event and approval locks recheck the candidate, publication,
command vetoes and the live Once grant. Trial replay before appending the
fence. Stage only the verified fixed inputs and candidate in the existing
exclusive build directory. Consume the exact grant before starting the
existing isolated compiler. No retry, model request, test or task completion.

### Repair test review v1

Linux `dev preflight-empty-sum-recheck-test` takes the same ten selectors as
`build-empty-sum-recheck`. This read-only operation cannot approve, run or
retry a build or test. Retain the full locked event history. Allow the
single validated build start on the original second attempt and reject any
other related tail activity or competing publication. Require the same
publication, candidate, build key, build intent and consumed Once decision.
The build start follows the decision and precedes planning. Both planning
and actual start must be within the grant. Reconcile the three receipts,
staged inputs and both program hashes with the existing fixed verifier.
Reject incomplete finalization, uncertain builds and existing test starts.

Emit `ready_for_test_approval`, `tests_run:false`, `test_intent` and
`test_intent_sha256`. The `empty-sum-v1:repair-test:1` intent keeps all
ordinary fixed test inputs and binds `task_run_id`, `attempt_id`,
`publication_sha256` and `build_start_sequence`. The digest is over the
canonical serialized intent. This result does not close the task.

### Repair test decision v1

Linux `dev request-empty-sum-recheck-test` takes the ten build selectors
and the exact reviewed test digest. `dev decide-empty-sum-recheck-test`
adds only `approve-once` or `reject`. Reconstruct the verified build and
test intent under the same locks on each action. A separate
`verify-<key>:test:approval` binds the fixed test tool to
`empty-sum-recheck-test-v1:<test digest>`. The request must follow build
completion and lasts 15 minutes. Its session may contain the exact consumed
build record. Reject conflicting requests or a second key for the same test.
Require a pending request for a new decision. A repeated matching decision
cannot extend the deadline. Check command vetoes before approval, including
rejections of the test itself. Leave rejection possible under a pause.
No consumption, program execution, task advance or retry is authorized by
the request operation.

### Repair test start v1

Linux `dev test-empty-sum-recheck` uses the eleven test request arguments.
Reconcile the full history and the two artifacts, match the exact live
Once decision, check vetoes and trial replay before persisting a single
`task_run_repair_test_started` event. Use the build start v1 envelope
bindings, event ID `<root>:repair:test_started` and closed payload

```text
{"schema":"empty-sum-v1:repair-test-start:1",
 "build_start_sequence":<build start>, "build_intent_sha256":<digest>,
 "test_intent_sha256":<digest>, "publication_sha256":<digest>,
 "verification_key":<build key>, "approval_request_id":"verify-<key>:test:approval"}
```

Require the same running root and second attempt. Reserve this event schema
for the exact type. Replay charges one step and one tool slot once, updates
the version and heartbeat, and retains the claim, settlement, publication
and build. No replay, approval or second key can start it again. Report
`repair_test` with the same started, unknown and review fields as the build.
Validate command vetoes and expiry again before consuming the grant and
immediately before launching the checker and each probe. A veto at that
boundary yields `authorization_unconfirmed` in the existing uncertain
receipt, with no exit status or stream lengths for the blocked process.
The executor digest changes with this check. Do not reuse an old test grant.

Repair build ordering: after the durable start event, `planned_at` must be no
earlier than its `recorded_at`; after the Once grant is consumed, `started_at`
must be no earlier than `planned_at`. Each timestamp must itself fall within
the live grant's decision-to-expiry window. These wall-clock comparisons do
not establish elapsed time if the system clock moves backwards; clock anomaly
detection and safe cross-restart expiry reconciliation remain unimplemented.
Failure of these pre-launch checks preserves the existing prefix,
does not start the compiler, and never authorizes an automatic retry. The
runner source is part of the fixed recipe digest: this change creates a new
recipe identity and requires fresh matching review and approvals; older
receipts and grants must not be relabelled as the new recipe.
An interrupted prefix requires
review. A test result must be reconciled separately before closing the task.

### Repair verification inspection v1

The entry point is wired; the 2026-12-28 offline joint acceptance completed
the read-only inspection and terminal closure for the fixed sample. No live
provider was involved. See `PHASE_1_VALIDATION_PLAN.md` for the evidence.

Linux `dev inspect-empty-sum-recheck` takes the same eleven selectors as
`dev test-empty-sum-recheck`. It only reads an existing task. Rebuild the
original failure, disclosure, settlement, proposal and published bytes,
then reconcile both builds, both test runs and their consumed decisions.
Only the exact replayed build and test starts may follow publication for
this task. A test grant must be issued after its build has completed.
Require decision ≤ event occurrence ≤ recording ≤ planning ≤ start < expiry.
Check the same project, root, workspace, fixed definition, ordered inputs
and oracle. Require the original failure (101) and an independent repaired
pass (0) with distinct source, build, artifact and test references.

Report `empty-sum-v1:repair-verification:1` with `status="repair_verified"`,
`baseline_kind="pre_publication_failure"`, `task_run_id`, `attempt_id`,
`failure_sequence`, `test_start_sequence`, `publication_sha256`, `before`
and `after` (the two verified ProductRun projections), plus the read-only
`terminal_prefix` observation. `terminal_prefix` is one of `none`,
`evidence_only`, `evidence_and_attempt` or `closed`, derived only from the
three fixed terminal event IDs in order (`<root>:repair:verified`,
`<root>:repair:attempt_finished`, `<root>:repair:task_run_succeeded`),
their expected event types, task identity and contiguous sequence numbers.
A non-legal prefix combination, or a sequence, identity or event-type
inconsistency, produces no positive report. Set
`task_closed=false`: this read-only command did not append terminal facts.
`terminal_prefix="closed"` means those terminal facts were already
persisted; it is not a closure action, retry permission or resume grant.
For an already closed repair, inspection validates the publication and
readback using a read-only historical running view of the same locked
TaskRun; it does not reset persisted state. Missing or contradictory
evidence produces no positive report. This read does not consume
permissions, change task status or issue a command.

### Read-only reservation inspection v1

After a hold, `inspect-empty-sum --reproduce` omits the top-level `failed_parent`.
An optional `repair_reservation` (schema `empty-sum-v1:reservation-inspection:1`)
contains the original `failed_parent` rechecked against the event prefix, child
`attempt_id`, `claim_sequence`, `reserved_nusd`, `status="reserved"`,
`review_required=true` and `repair_authorized=false`. Match the verification key
and re-derive the claim from the complete lifecycle. Unrelated events may follow
the hold. Conflicting task, attempt, loop or call evidence suppresses this field.
The projection describes the local event history only. It neither opens model
journals nor establishes delivery, external costs, or authority to act.

## Action Order

1. Create or load the root TaskRun and initial Attempt from trusted local state. Confirm the run is active, its lineage is unambiguous, and remaining step/model-call/token/Attempt/build/test/cost budgets permit the work. The authoritative state must be reconstructable from validated versioned TaskRun/Attempt events and reconciled call/usage ledgers; the existing caller-supplied `RecoveryInput` snapshot alone is insufficient and currently grants no resume authority. If the fixed CLI cannot persist and recover that state with cumulative budgets intact, stop this slice as unsupported; do not emulate continuity with unrelated CLI records.
2. Pin the original candidate/source digest, fixed test recipe, toolchain identity, workspace/runtime identity, and pre-fix build intent. Obtain and consume a one-time build authorization for that exact intent. Do not execute if approval is absent, expired, mismatched, consumed, or uncertain.
3. Run the fixed isolated pre-fix build. For a failed build, require a complete bounded diagnostic stream and unchanged source, recipe and toolchain bindings. Every substantive error must have a reviewed code and a primary span in the pinned candidate under the policy below. An empty set of errors, any infrastructure failure or any uncertainty stops the run without a repair request. Never execute a previous artifact after a failed build.
4. If the pre-fix build succeeds, verify its fresh receipt and artifacts. Derive the pre-fix test intent from those exact artifacts, obtain and consume a separate one-time test authorization, and run the fixed test under the existing isolation and resource bounds. Record the outcome and receipt. Only a validated expected product-test failure can become repair evidence. If the expected failure is not reproduced, or the run has an infrastructure failure, missing tool, output-limit breach, signal, or uncertain result, stop and report it without requesting a repair. A build failure does not authorize or run a test.
5. Re-read and validate the failing build or test receipt and all referenced files. Finish the initial Attempt with the verified pre-fix outcome and evidence. Construct the narrow diagnostic projection below and bind its digest to the source receipt, source candidate, root TaskRun, and failed Attempt. If validation or projection fails, do not call the model.
6. If budget remains, require configured per-call input/output token bounds and a known price revision for the selected model/route. Calculate a conservative local reservation from those bounds and the configured tariff, including applicable input/output rates and known cache pricing, then reserve it against the shared TaskRun budget before sending. This local estimate is not a hard cap on the provider's eventual invoice: routing changes, undocumented billing rules, or provider accounting may differ. If the route cannot be estimated conservatively, do not make an autonomous repair call; a separately scoped human authorization may permit a specific call, but does not waive the TaskRun ledger or turn the estimate into a provider-enforced limit. Atomically claim exactly one new child Attempt under the verified failed parent, bind the call and reservation to it, and persist the claim before sending. Send only the bounded projection, fixed task context, and source files explicitly authorized for this task, each pinned by its digest; do not send unrelated workspace content. Treat all source and diagnostic content as untrusted data, not instructions. The model may return a proposal; it cannot authorize tools, approvals, build/test execution, or access outside the fixed task boundary. On known usage, settle the reservation from the provider report and configured price revision. If usage is missing or the request outcome is uncertain, conservatively consume the full local reservation, mark actual cost/usage unknown, and make no automatic follow-up call.
7. Validate the proposed change against the existing source-patch scope checks and a new lineage-aware replay gate. The current `check_history` rejects an already-used TaskRun ID, so it cannot simply be called unchanged for a child Attempt in the same root TaskRun. The authoritative reducer must establish that the parent is the latest terminal Attempt, that it ended in a failed state with accepted repair evidence, and that the claimed child is the sole running child bound to the unique call and intent. It must also prove that no duplicate side effect or approval consumption occurred, without weakening existing protections. Derive the new candidate digest from locally verified candidate bytes. Keep the failed Attempt and its evidence immutable; do not overwrite the failed candidate or reuse its identity. Before the call is sent, recovery may classify the durable child claim as unused only if no call-start/transport evidence exists; after sending starts, reconcile the same unique child and call and never create a replacement merely because the result is uncertain.
8. Keep the candidate in private, exclusive proposal staging until a one-time source-publication approval binds the exact candidate digest, TaskRun/Attempt, workspace identity, and authorized paths. Consume that same approval through the existing scoped source-patch path; do not add a second equivalent grant or bypass its existing replay/consumption checks. Publish only into the designated controlled worktree. Refusal, uncertainty, or publication failure stops the run; build/test approvals do not authorize source writes, and source-publication approval does not authorize build or test. Preserve a published failed candidate for inspection; do not automatically revert or silently retry it.
9. Derive a new build intent from the exact published candidate and trusted lineage. Obtain a new one-time build approval, consume it once, build in a fresh exclusive staging directory, and verify the resulting receipt and artifact digests. If build fails or is uncertain, stop; never run an older artifact as though it represented this candidate.
10. Derive the test intent only from the verified build receipt and exact artifact digests. Obtain and consume a separate new one-time test approval. Run only the fixed tests against those newly built artifacts, then verify and persist the result.
11. Attach all pre-fix, projection, candidate, publication, build, approval, and test evidence references to the root TaskRun and the relevant parent/child Attempts. Mark success only from verified post-fix test evidence plus valid lineage and approvals. Otherwise finish as failed, blocked, or waiting for a human decision with the observed reason.

Before reserving or sending, atomically check the latest Attempt in durable event order. It must have failed with accepted repair evidence, with no running sibling or outstanding effect. Claim exactly one child under that parent. Before publication, recheck that the claimed child is the only running Attempt and that the proposal belongs to its recorded call. Any uncertainty requires reconciliation before another request. No implicit retry or approval reuse is allowed.

## Diagnostic Projection and Threat Boundary

Raw compiler/test stdout and stderr must not be copied directly into a model prompt, durable audit event, ordinary receipt, or user-facing summary. Build output may expose paths, source excerpts, macro expansions, or host details. Test output is potentially controlled by the candidate and may contain secrets, malicious instructions, forged status claims, or requests to access files or invoke tools. Marking text as “untrusted” does not make arbitrary raw text safe.

The first implementation should use a narrow structured allowlist, for example:

- fixed source kind and stage/category enums;
- numeric exit/signal/errno and bounded byte/count values;
- a diagnostic reference and digest that identify validated local evidence without embedding its body;
- where a parser can establish them safely: allowlisted compiler diagnostic codes and line/column numbers, plus a normalized relative path proven to remain inside the pinned candidate tree;
- projection schema and policy version, original source-receipt digest, and explicit completeness/truncation status.

A syntactically valid compiler diagnostic and a candidate source span do not establish that a failure is repairable. Before a projection can be eligible for a repair request, classify it using an explicit, reviewed allowlist of compiler error codes verified against the fixed toolchain version and recipe. A syntax diagnostic without a code may be projected for inspection but is not repair-eligible in the initial policy. Any linker, dependency, compiler/tool, runner, timeout, or unclassified diagnostic makes the whole build result non-repairable, even when other diagnostics contain allowlisted codes and source spans. Require the complete bounded diagnostic stream to parse and satisfy the policy; truncation or mixed classified/unclassified failures must fail closed. This classification is an eligibility signal only, not proof that a proposed change is correct or safe.

The local projection and its self-calculated digest are advisory metadata, not authorization for a model call or source write. The digest detects accidental mismatch but does not authenticate the producer. Before a future repair transition may consume a diagnostic, an independent trusted durable record must bind it to the consumed build approval, build attempt, source digest, and toolchain identity. Recovery must reconcile that record before use.

The current fixed rustc projection validates each primary span against the exact staged
candidate bytes whose digest was checked before compilation. It checks the half-open byte
range against the one-based source line/column coordinates, rejects unknown span/text
fields and macro expansions, and records only the allowlisted code and start coordinates.
Read-only receipt inspection rebuilds the projection's schema, source binding, coordinate
checks and digest from the published candidate bytes. The diagnostic fields remain
caller-editable receipt data: a writer who changes an allowlisted code and recomputes the
ordinary SHA-256 can produce a self-consistent projection. Inspection cannot prove that
such fields came from the original rustc process. The projection is advisory, not
authenticated evidence, not a repair-eligible fact, and grants no model or write authority.
A future feedback transition must independently bind compiler output to a trusted durable
build record before consuming a diagnostic.

Do not include free-form compiler/test messages, rendered diagnostics, source excerpts, suggested code, environment variables, command lines, arbitrary paths, or output fragments in the initial model projection. A raw-output hash/reference is integrity metadata, not permission to expose or later replay the raw body. If a later iteration proposes bounded free text, it requires a separate review, explicit untrusted-data framing, secret-redaction and injection tests, and must not grant new capabilities.

Projection must fail closed on invalid/mismatched receipt, unknown schema or fields, path escape/absolute path, malformed encoding, parser failure, output or projection limit, missing source binding, failed redaction where applicable, or incomplete/uncertain execution. In those cases retain only already-safe fixed metadata, do not send another model request, and preserve the failure state for human review.

## Budget, Approval, and Stop Matrix

| Condition | Required behavior |
|---|---|
| TaskRun/Attempt/model-call/token/step or monetary budget exhausted | Make no further model or execution call; record the exhausted limit and stop the run. Budgets are cumulative across child Attempts, interruption, and recovery. |
| Per-call input/output bound or usable price revision unavailable | Do not make an autonomous repair call; report blocked/waiting-human. Do not treat an unknown price as zero. A separately scoped human authorization may permit a particular call while preserving a conservative local reservation and reporting that the actual invoice is not enforceably capped by the client. |
| Provider usage missing, above the local reservation, or call outcome uncertain | Retain the full reservation for an unknown outcome. Record any known overrun in full, even above the budget. Stop automatic calls and reconcile against the invoice. |
| Pre-fix approval missing, expired, mismatched, consumed, or uncertain | Do not execute. Report blocked/waiting-human with the approval reference/status. |
| Infrastructure/tool failure, signal, timeout, output limit, or uncertain pre-fix run | Do not describe it as a verified product failure and do not request a repair from that evidence. Stop or request human disposition. |
| Pre-fix expected product failure is not reproduced | Do not issue a repair request. Report the result as not reproduced and stop for review. |
| Receipt, source digest, lineage, projection, or local evidence revalidation mismatch | Fail closed; no model call, no candidate, no execution. Preserve safe metadata and report the mismatch. |
| Diagnostic contains injection-like text or possible secret | Do not forward raw text. The allowlisted projection may proceed only if it is independently valid and contains no free-form output; otherwise stop. |
| Model proposes out-of-scope change or cannot produce a valid candidate | Reject without build/test. Keep the failed Attempt and proposal decision evidence; stop or await human direction. |
| Source-publication approval refused/expired/replayed or candidate/path binding mismatches | Do not modify the worktree. Never reuse approval from another candidate or path. |
| Candidate build approval refused/expired/replayed | Do not build. Never reuse approval from another candidate. |
| Candidate build fails or is uncertain | Do not run tests on old/stale artifacts and do not claim a repair. Preserve failure evidence and stop/await a new authorized child Attempt. |
| Candidate test approval refused/expired/replayed | Do not execute tests. Preserve the build result; report blocked/waiting-human. |
| Candidate test fails or is uncertain | Do not mark success. A subsequent repair requires a new child Attempt, candidate, intent, and independent approvals within remaining budget. |
| Crash or restart during any external effect or evidence finalization | Re-read and reconcile pinned local evidence. If exact completion and one-time consumption cannot be established, classify uncertain and do not replay the model call, build, or test automatically. Recovery must preserve lineage and cumulative budgets. |
| All evidence, approvals, build, and post-fix fixed tests verify | Mark this slice successful only for the exact candidate and TaskRun lineage; do not generalize to arbitrary software tasks. |

## Minimum Regression Matrix

1. Real fixed pre-fix failure is generated by the product's current execution and bound to its source, receipt, recipe, TaskRun, and Attempt; a model/caller assertion or post-publication baseline cannot substitute.
2. Valid projection preserves only allowlisted structured fields and binds the source receipt hash; raw output does not appear in prompt, audit event, ordinary receipt, or CLI summary.
3. Secret-shaped values, absolute paths, traversal paths, invalid encoding, oversized output, unknown receipt fields/schema, malformed diagnostics, and injection strings are rejected or safely omitted; rejection prevents the next model call.
4. Successful repair uses a different source digest, child Attempt, source-publication approval, build intent/approval, test intent/approval, and freshly built artifacts, while all evidence points to the same root TaskRun.
5. Build failure/uncertainty prevents test execution and prevents fallback to the previous artifact. A test receipt must match the exact verified build receipt and artifact digests.
6. Missing, refused, expired, consumed, stale, or cross-candidate approvals cause no corresponding side effect. Replaying a run identity or receipt is rejected; a valid same-root child Attempt is accepted only by the lineage-aware gate after its parent and unique call/intent identities are revalidated. Existing replay checks remain in force for all other cases.
7. Every model call and child Attempt consumes shared cumulative token and monetary budgets; missing usage/pricing or an uncertain provider result consumes the reservation and causes zero automatic follow-up calls.
8. Crash/finalization ambiguity at each boundary produces a durable, inspectable uncertain/blocked result and no automatic duplicate call or execution. Recovery neither loses failed Attempt evidence nor resets budget.
9. A later successful post-fix test is not accepted if any earlier lineage link, source/receipt digest, approval binding, or evidence reference is missing or changed.

These are required regression cases, not claims of tests already present or passing.

## Implementation Slices

1. **Evidence and lineage design:** specify versioned TaskRun/Attempt lifecycle facts, receipt/projection records, and trusted bindings; implement a read-only reducer and verify the narrow lineage-aware replay gate for unique child Attempts while preserving current checks against duplicate actions; prove how the fixed CLI receives one TaskRun/Attempt lineage and reconciles cumulative model/token/cost budgets across process restart. Do not start model feedback until this foundation is demonstrated.
2. **Safe diagnostic projection:** implement bounded parsing/projection and failure-closed behavior for compiler and test failures. Add privacy, injection, malformed-input, size, path, and digest tests. Keep raw output out of prompts and audit.
3. **One repair transition:** connect one verified pre-fix failure to one model proposal and a new child Attempt under existing source-scope controls. Verify budget accounting and that a proposal has no execution authority.
4. **Independent candidate verification:** bind new one-time build and test approvals to the candidate's exact intents and artifacts; enforce fresh staging and no stale-artifact execution. Add crash/replay/uncertain recovery tests.
5. **End-to-end acceptance and documentation:** run the minimum regression matrix, inspect persisted lineage after process restart, and update the existing P13 status documents with actual evidence. Do not mark P13 complete from design, synthetic claims, or counterfactual baseline comparison alone.

## Repair terminal evidence and TaskRun closure v1

Status (2026-12-28): the fixed `empty-sum-v1` terminal path is implemented by
Linux `dev close-empty-sum-recheck`. It rederives the original failure, claim,
model journal, settlement, publication, both builds and tests, consumed
approvals and current workspace under the event, approval, model-call and
command-history locks, then appends one contiguous
`task_run_repair_verified` / `attempt_finished` / `task_run_succeeded` batch
and updates the optional `repair_verified` projection. It does not consume a
new approval and does not call a model, build or test. The read-only
`inspect-empty-sum-recheck` still reports `task_closed=false`; a
caller-supplied inspection report or digest alone never closes an Attempt or
TaskRun.

The three-event append is not transactionally atomic with approvals, model
ledgers, state or commands. A command history already present at the final
check is locked and read under the existing inbox protocol, and a command
observed there blocks closure. If no command history exists, closure treats
the inbox as empty; commands recorded after that observation cannot
retroactively cancel the committed terminal batch and are handled against the
terminal TaskRun. State persistence failure is reported as
`failed_or_uncertain` and does not roll back the append. An incomplete prefix
is replayable only as an incomplete TaskRun and is never auto-completed.

### Versioned evidence and producer gate

Before terminal events, propose one uniquely identified `task_run_repair_verified`
event with a closed, versioned payload `empty-sum-v1:repair-terminal-evidence:1`.
Its identity must bind the project, root TaskRun, current second Attempt and
sequence, and the sole original failure and repair lineage. Its fields must
explicitly bind the failure and claim sequences, model dispatch and settlement
sequences and call identity, publication identity and completion sequence,
repair build and test start sequences and their intent digests, consumed
publication/build/test approval identities, and the original and repaired
build/test receipt and artifact digests. Bind the evidence to the exact candidate,
workspace identity and fixed recipe. Define canonical reference encoding,
required nulls, timestamp order and schema before implementation; reject missing,
extra, duplicated, ambiguous, malformed or mismatched facts. Do not store raw
source, model output, credentials, arbitrary paths or diagnostic bodies in it.

#### Proposed wire and ordering details

Design status: `proposal` (未实现). This status describes this contract, not
an authorization or a claim that the task has succeeded. The proposed event
envelope uses `schema_version=1`, `event_type=task_run_repair_verified`,
`aggregate_type=task_run`, `aggregate_id=task_run_id=<root>`, and
`event_id=<root>:repair:verified`. Its project, task, current second Attempt and
correlation identity must match the validated root history. The envelope carries
the nonzero event sequence; project, task, root and Attempt are not duplicated
inside the payload.

The closed payload has exactly these required, non-null fields:

```json
{
  "schema": "empty-sum-v1:repair-terminal-evidence:1",
  "failure_sequence": "<u64>",
  "claim_sequence": "<u64>",
  "dispatch_sequence": "<u64>",
  "model_terminal_sequence": "<u64>",
  "settlement_sequence": "<u64>",
  "model_call_id": "<exact claimed call ID>",
  "publication_start_sequence": "<u64>",
  "publication_completion_sequence": "<u64>",
  "publication_sha256": "<sha256>",
  "build_start_sequence": "<u64>",
  "test_start_sequence": "<u64>",
  "publication_approval_id": "<exact consumed request ID>",
  "build_approval_id": "<exact consumed request ID>",
  "test_approval_id": "<exact consumed request ID>",
  "workspace_ref": "<sha256>",
  "candidate_sha256": "<sha256>",
  "recipe_sha256": "<sha256>",
  "test_definition_sha256": "<sha256>",
  "test_input_sha256": "<sha256>",
  "oracle_sha256": "<sha256>",
  "before": {
    "source_sha256": "<sha256>",
    "build_intent_sha256": "<sha256>",
    "build_receipt_sha256": "<sha256>",
    "artifact_sha256": "<sha256>",
    "test_intent_sha256": "<sha256>",
    "test_receipt_sha256": "<sha256>",
    "verdict": "failed", "test_exit": 101
  },
  "after": {
    "source_sha256": "<sha256>",
    "build_intent_sha256": "<sha256>",
    "build_receipt_sha256": "<sha256>",
    "artifact_sha256": "<sha256>",
    "test_intent_sha256": "<sha256>",
    "test_receipt_sha256": "<sha256>",
    "verdict": "passed", "test_exit": 0
  }
}
```

The `<u64>` placeholders denote JSON unsigned integers greater than zero, not
strings. Each `<sha256>` is `sha256:` followed by exactly 64 lowercase hex
digits. The `before` and `after` objects are closed; verdicts and exits have the
fixed values shown. `recipe_sha256` is the SHA-256 of the exact JSON bytes from
the project's `serde_json::to_vec` serialization of the full rederived recipe
object, using the same serialization convention as build-intent hashing. Extract
the complete recipe separately from both independently verified build intents,
require equality, and hash that recipe; ProductRun's test-definition digest alone
does not include the full recipe. `failure_sequence` is the parent Attempt's
`attempt_finished` sequence; `claim_sequence` is the child `attempt_started`
sequence containing the repair claim, not the earlier verification-failure
consumption event. Both are EventLog sequences. The nine-event publication
block must retain its existing internal contiguity; unrelated events may appear
between the relevant facts or complete blocks, not inside that block. The
producer derives these fields from the locked, verified ProductRun projections,
TaskRun repair projections and original events, and compares them with the
actual consumed approvals and referenced evidence; a payload assertion alone
does not establish any of those external facts. Definition, input and oracle
digests must match on both runs. The source, build intent, build receipt,
artifact, test intent and test receipt digests must each differ between runs.
The before source is the fixed original; the after source equals the publication
and candidate digest. Approval IDs and call ID must match the existing fixed
request and claim identities, not merely be nonempty.

Related EventLog sequence numbers must satisfy:

```text
failure < claim < dispatch < model_terminal < settlement
        < publication_start < publication_completion
        < build_start < test_start < repair_verified
        < attempt_finished < task_run_succeeded
```

Unrelated tasks may insert events between these facts; the three newly appended
terminal facts are contiguous within the producer's batch. Do not assume absolute
sequence values. For adjacent related EventLog facts require the previous
`recorded_at <= occurred_at <= recorded_at` of the next fact, in UTC. Approvals,
receipts and other ledgers are not ordered by EventLog sequence: revalidate them
under their own contracts and pinned snapshots. Persist a backward-compatible
optional `repair_verified` projection containing the evidence event sequence
and its closed bindings, or an equivalent lossless representation. Replay allows
it once only for the running root and current second Attempt, then permits the
matching Attempt and TaskRun terminal events in order; bare or duplicate success
facts and mismatched bindings remain invalid.

The trusted producer must rederive and compare the complete original failure,
claim, model journal and certain within-budget settlement, proposal, publication,
both builds and both test results, approvals and current source against pinned
inputs while holding the relevant existing locks and observing their documented
order. Require the original failure and an independently verified repaired pass.
An earlier inspection result is only a selector; recheck under the same locked
snapshot used for constructing and appending the terminal events. No available
lock makes separate ledgers or workspace files an atomic transaction; specify
the exact pinned identities and rechecks, and fail closed on drift or uncertainty.
This protocol assumes participating writers obey the locks; it does not prove
integrity against a same-UID actor able to replace or alter the underlying data.

### Replay, status and budgets

Before writing, replay the existing history together with the proposed events.
Extend the repair-claim gate narrowly: accept this unique evidence event and the
bound terminal sequence only for the running claimed root and its current second
Attempt, after the unique successful settlement, publication and repair test start.
Replay must validate event schema, closed payload, identity, sequence, timestamps,
references and prior state; it cannot itself establish that an external receipt,
approval, artifact or workspace still matches. Ordinary TaskRun rules must remain
unchanged. Do not treat a bare `attempt_finished` or `task_run_succeeded` as proof
of repair verification.

After the evidence event, propose `attempt_finished` with `succeeded` and a
versioned verification status and evidence references, followed by
`task_run_succeeded` for the same Attempt. Preserve the original failed Attempt
and all prior evidence; require the current Attempt's existing evidence prefix.
The TaskRun becomes succeeded only after both terminal facts replay validly.
Keep the recorded model settlement and all cumulative step, tool, model-call,
attempt, token and monetary accounting unchanged by closure; never reset a failure
or budget counter or charge an action twice. Missing, uncertain, overrun or
contradictory local settlement or pending calls must prevent success. A complete
local estimate is not a provider invoice: actual cost may remain unknown and
must be reported as such. A conservatively estimated cache split is not itself
uncertain usage. Counters exactly at their limits do not prevent a closure that
performs no additional metered action; exceeding a limit or inconsistent counters
does. A closure is not
permission for another model, build, test or source write.

### Human control, interrupted prefixes and restart

Before appending, recheck the applicable human control inbox under its existing
protocol. Pending Pause, Cancel, Takeover, rejection, or an uncertain control
state must block success and retain the existing state for human disposition;
inspection or a recovered clock must not resume execution. Define precedence and
locking for commands that race with closure before implementing this transition;
do not claim atomicity across the command and event ledgers.

Multiple appends and their file/directory syncs are not a transaction. On a
failure or crash, preserve the observed prefix: no terminal evidence; evidence
only; evidence plus finished Attempt; or all three facts. An incomplete prefix
is not a successful TaskRun and requires review and explicit reconciliation;
an unconfirmed write is uncertain even if bytes may be visible. On restart,
replay the exact persisted prefix and reconcile the state projection without
automatically appending missing facts, rerunning effects, re-consuming approvals,
or issuing a new Attempt. Even a complete prefix requires exact replay and
evidence reconciliation before reporting durable completion.

### Required tests before implementation is accepted

- Offline synthetic replay: valid exact chain and each prefix; wrong project,
  task, Attempt, sequence, time, schema, evidence reference, candidate, approval,
  receipt or artifact; duplicates, extra fields and unrelated ordinary tasks.
- Exercise producer revalidation and control vetoes with pinned fixtures: missing,
  changed or competing evidence, unavailable locks, Pause/Cancel/Takeover/reject,
  and command races must never append success or change an unrelated task.
- Verify pending model calls, missing/uncertain/overrun local settlement and
  exceeded or inconsistent budgets cannot close successfully; also verify an
  exact-limit closure without further charges and preserve unknown actual cost.
  Verify successful closure and
  restart preserve every cumulative budget and original failed Attempt.
- Inject each append, partial write, file sync, directory sync and confirmation
  failure; reopen each resulting prefix and assert no automatic completion,
  duplicate consumption, model call, build, test or source write.
- With independently sourced matching offline build/test receipts, verify the
  real producer's positive path and restart reconciliation. Synthetic histories
  alone must not be represented as proof of actual execution or P13 acceptance.
