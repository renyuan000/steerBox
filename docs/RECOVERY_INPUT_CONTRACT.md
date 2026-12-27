# Protected recovery inputs (RI1)

Status: implemented host-library slice, 2026-11-23; final delivery evidence is
recorded in `PHASE_1_VALIDATION_PLAN.md`. This slice is not automatic task
recovery and does not complete Phase 1.

## Host-only capture

An explicit mutable controller call captures GoalContract, LoopRun, TaskRun and
its complete Attempt parent chain, cumulative eight-dimensional and reported-token
budgets, next step number, no-progress tracker, strategy and strategy revision.
When a plan execution exists it also captures plan schema version, plan ID, plan
revision, goal revision, stage and object version. It does not capture a plan body,
goal objective text beyond the existing GoalContract, timestamps or a resume grant.
Records without a plan omit the optional field; older records lacking it still
load. Capture does not change the loop, consume an approval, reset a counter or call
a provider. The host must stop concurrent writers before capture and assessment.

The record contains private task text. New model-action fingerprints use a
domain-separated SHA-256 digest of length-prefixed model ID, goal ID and
observation. Matching legacy fingerprints retain their repetition count on
the next observation. Earlier records may still contain the original
observation in plaintext. The record must not be used as model
context or emitted in progress, Debug or error messages. It contains no provider
configuration, credentials, endpoint, ApprovalStore or reusable authority.

Entry points are `ReadOnlyLoopController::capture_recovery_input`,
`RecoveryInput::persist_new`, `RecoveryInput::load` and `RecoveryInput::assess`.
There is no capture timer, automatic startup reload or resumed controller
constructor. The comparison CLI below does not load or resume a controller.
Existing runs do not begin saving private inputs by default.

Plan metadata is reconciled against the strict read-only plan revision projection
over the supplied EventLog for the recorded project, goal, loop and TaskRun. If the
log and snapshot disagree on plan presence, plan ID, plan revision, goal revision,
stage or object version, or if the plan event history is invalid, assessment reports
`inconsistent_state`. A legacy record without plan metadata therefore requires a
fresh capture once the live history contains plans. Assessment never creates a
controller, replays a plan or authorizes resume.

## Source boundaries

Trusted callers supply source paths; records never supply filesystem read paths.
EventLog is required. Optional sources are model successes, model failures,
tool calls, side effects, traces, checkpoint metadata, the command inbox and approvals. RuntimeConfig
can calculate these paths without reading config or credential files. Unconfigured,
missing and present-empty sources are distinct. Paths are not serialized.
Capture checks the supplied EventLog path against the controller's actual path.
When Commands is supplied it also requires a controller inbox at that path.
When Approvals is supplied the controller must have an approval store at that path.
It does not prove bindings to the controller's other stores: the trusted host must
supply those paths correctly. Configured sources are scanned globally, not filtered
to the current task; unrelated pending audits can conservatively block a verdict.

For the selected loop, pair each pause, resume or cancellation with a later
`user_command_applied` receipt by command ID, kind and execution context.
Check the loop-local event ID and require settlement before the next command.
A missing receipt leaves a pending audit. An orphan, duplicate, mismatched or
contradictory receipt is inconsistent. Rejections alone do not change loop state.
With `events_only` these checks use only the event log. To also check the inbox
use `with_source(RecoverySource::Commands, path)` or `from_config` (which includes
`commands_path()` even when absent). Schema 1 retains exactly the original seven
boundaries. Schema 2 adds the configured inbox as the eighth. Switching source
sets requires a fresh capture: a schema 1 record cannot vouch for an inbox.
Schema 3 is opt-in via `with_source(RecoverySource::Approvals, path)`. It keeps
the eighth slot for Commands (possibly unconfigured) and requires the ninth
slot for Approvals. `from_config` alone still selects schema 2.

The inbox scan checks complete typed rows and immutable command data from
initial Pending through status updates. Match target-loop receipts to the
recorded command, status, actor for applied commands and version pair for
conflicts. A target mismatch rejection may refer to another goal or task.
Unsettled entries for the selected project and loop block correspondence;
pending commands for other loops do not. Only the source boundary is saved,
not command payloads. These checks never consume commands, validate outstanding
approvals or authorize restarting a paused loop.

Approval scanning replays the bounded bytes using the store's transition checks,
without opening a writable store or creating missing history. Only the source
boundary is saved, not the approval records. For a snapshot restore, match the
earlier capture and human-approval policy decision to the requested step. Check
project, loop, task, tool, data class, Once scope and the capability derived from
snapshot ID, path and expected current hash. A completed or failed restore in
either journal requires consumption. A blocked attempt is not a write: the
grant may have expired or been consumed elsewhere. Uncertain consumption,
unmatched consumption or missing execution outcomes require review. Conflicting
outcomes are inconsistent. Never infer a write or a fresh grant from consumption.

The tool ledger pairs each start with at most one later terminal by tool call ID,
not by step name. Reused steps can represent separate calls. Duplicate starts,
orphan or duplicate terminals, and conflicting identities are inconsistent.
For the target loop, reconstruct call IDs from the request sequence, step and
tool. Compare class, identity and outcome with the supplied ledger. A missing
pair or missing terminal remains pending; contradictory outcomes are inconsistent.
Markdown mutation starts at the write action and completes at the recorded file
change. Its read-only verifier is a separate invocation. A failed link check
does not undo the write. Tool reconciliation alone never grants resume.

For Markdown writes, group supplied side effects by loop and effect ID. A
completed mutation can be followed by a verification failure, which remains
pending for recovery. Repeated write terminals conflict. Compare supplied
checkpoint pairs against the step, mutation reference, snapshot capture (when
present), file and intended hash. Snapshot hashes cover bytes, not the path-bound
checkpoint hash. This checks references, not snapshot contents or current files.
An uncertain result does not waive identity checks. Explicit restore requests
and completion events are checked against the restore ledger; no approval is
consumed and no workspace action is invoked by assessment.

For each configured source retain raw byte count and SHA-256 of the same bounded
bytes that were parsed. Require complete UTF-8 JSONL, a final LF, no blank lines,
known typed records, at most 10,000 records and lines below 1 MiB. Events require
schema 1, unique IDs and contiguous global sequence numbers beginning at 1.
Controller Loop and Step events share that ID space. A name collision across
loops must not depend on which ran first. Use the original event ID for evidence
and the loop-local ID for matching. Repeated step-budget denials retain separate
IDs. Reopening the low-level controller can also record a distinct second start;
this is not resume. Two starts for one loop still fail StateStore reconstruction
and recovery assessment, even when both IDs are unique.
Cross-check the current loop identity, lifecycle and allocated step positions
against the StateStore projection rebuilt from these exact events. Budgets cannot
be reconstructed from step numbers: a failed action can consume budget first.
Explicit envelope/payload loop identities must agree; lifecycle aggregates must
also identify that loop. Allocated step numbers must be nonzero and strictly
increasing, with their last number agreeing with the saved next step. This does
not establish completeness of model-action lifecycle pairs or cross-store joins.

For a Markdown repair claim, reconcile the inherited spend against one parent
edit under the same project and goal, with distinct parent and child runs.
The parent must have a single ordered chain from model start through write,
file change, link check, verification failure, restore requirement and loop
failure before the claim. Match local event IDs, call, route, attempt, action,
path and verification reference. A supplied model record must agree with the
verification failure. A second claim on that parent loop or task, a chained
repair or contradictory evidence yields `InconsistentState`. A legitimate failed
edit can lack a normal model terminal: retain `PendingAudit` with events and
model rows alone, not permission to resend. This check does not read live
workspace files, revalidate a repair reservation or authorize a repair.

Separately, `steerbox recovery report` emits `task_runs[].repair_reservation` only
when event replay establishes a P13 hold. It includes `status: "reserved"`, the
hashed `model_call_ref`, parent `failure_sequence` and local `reserved_nusd`.
The hold and the report require review. A hold does not establish whether a
request reached a provider, particularly if a model journal is unavailable.
It contributes no model charge, token settlement, actual bill or resume grant.
After a verified v1 repair dispatch charge, the same report changes the status
to `dispatch_pending` and keeps `review_required=true`. A local charge uses one
step and one model call. Without separate start, settlement and model evidence,
each corresponding missing count is one. Preserve the full reservation and
unknown cost. Do not send again or infer delivery from this record.
The dedicated [P13 call](P13_FAILURE_FEEDBACK_CONTRACT.md#single-repair-model-invocation-v1)
is bound to the second Attempt without creating a Loop. A matching start
clears the missing-start counter. A matching outcome and model terminal
can reconcile model coverage while the TaskRun still shows one unsettled
call and `dispatch_pending`. Do not infer a paid invoice, successful patch,
verified test or authorization to continue from model coverage.
After a matching [local settlement](P13_FAILURE_FEEDBACK_CONTRACT.md#local-repair-settlement-v1)
and journal corroboration, report `locally_settled`, `local_charge_nusd`,
`usage_uncertain`, `cache_estimated` and `overrun`. A missing counter is
distinct from zero. Missing or conflicting corroboration suppresses the
local amount. All these states require review and preserve unknown actual cost.

A validated [publication loop start](P13_FAILURE_FEEDBACK_CONTRACT.md#repair-publication-loop-start-v1)
adds a separate `task_runs[].repair_publication` object. Report `status="started"`,
`start_sequence`, `review_required=true` and `outcome="unknown"`. Keep the
model reservation and settlement independently. A start occupies one step
and one tool slot even if the process died before the write. Reopening a
snapshot cannot authorize a retry or prove that the file changed.
An invalid lifecycle yields no task projection even if saved State looks valid.

A [repair build start](P13_FAILURE_FEEDBACK_CONTRACT.md#repair-build-start-v1)
adds `task_runs[].repair_build` with `status="started"`, `start_sequence`,
`review_required=true` and `outcome="unknown"`. Preserve the model and
publication entries. Replaying this fence counts one more step and tool
call. Inspect the approval ledger and build receipts separately. The event
alone establishes neither consumption nor a compiler result.

A [repair test start](P13_FAILURE_FEEDBACK_CONTRACT.md#repair-test-start-v1)
adds `task_runs[].repair_test` with the same fields and its own sequence.
It keeps the build entry and charges another step and tool call. A pause
between journaling and consumption can leave the grant approved. The start
still prevents a second execution. Reconcile test receipts separately.

For private recovery inputs, a replayed P13 publication binds the earlier
loop-free model receipt to the same root and second attempt. Check the
settled response, including the six usage counters and proposal reference.
When supplied, the approval ledger must match the dedicated publication
namespace and consumption. Compare the publication digest on all four write
events. A matching history still requires `PendingAudit` and grants no
automatic retry. Conflicts take precedence over that pending verdict.

Cold-start reports also expose `pending_markdown_checkpoints` for recognizable
incomplete Markdown writes. Each entry contains redacted loop and step
references, a checkpoint association status, and an unconfirmed verification
status. A matched checkpoint is metadata association only: the report does not
read workspace bytes, establish that a snapshot is restorable, or authorize
resume. Missing, conflicting or unparseable evidence stays subject to review.
An isolated link-check record alone cannot prove that it belonged to a write.

Approval diagnostics include a `time_status`: `future_record` means the
recorded creation or decision time is later than the report's sampled clock,
so review is required. `not_detected` does not prove clock reliability.
`past_expiry` compares the full timestamp against that same sample; decision
time is not a consumption timestamp. Approval rows also report
`expiry_confidence: "wall_clock_only"` and `authorization_time_verified: false`:
the current report has no trusted monotonic anchor proving the grant's elapsed
time. These fields are diagnostic and do not authorize execution.

The report's hashed references are diagnostic identifiers, not selectors for
`compare-markdown`. That command still requires the operator to supply the
original loop and step IDs, workspace and relative path from a trusted source.
The report alone does not provide a reversible mapping. A reference-based
selection workflow requires a separately specified content binding and
revalidation of its sources; no such workflow is implemented here.

For the original edit, a valid `model_call_verification_failed` closes the
model call, not the step. If the log stops there before `step_failed`, report
`PendingAudit` even when usage is accounted for. A conflicting model record
or a loop terminal without the matching step failure is `InconsistentState`.
Neither verdict permits replay.

Read caps: recovery record 2 MiB, events 16 MiB, each other source 4 MiB. Filling
a cap is rejected without an extra EOF probe. These are input limits, not a claim
of constant peak RAM. Same-FD before/after metadata checks detect observed changes;
sequential reads do not constitute a cross-file transaction or writer fence.

## Persistence and validation

Use an existing owner-private directory and exclusive, no-follow, single-link
regular-file creation. Require effective-UID ownership, private directory/file
permissions, file sync_all and pinned-parent directory sync before success.
Recheck file ownership, private permissions and single-link status, and pinned
parent privacy after the write/sync window before acknowledging success. A renamed
parent remains pinned: success concerns that directory/file, not continued lookup
at the original pathname. This is neither a writer lock nor a malicious-UID fence.
Do not overwrite or automatically delete/retry an unconfirmed write. Source and
record destinations must not alias, including a configured missing source.
Non-Unix protected I/O fails closed in this slice.

Loading requires complete bounded JSON plus LF, schema 1, 2 or 3, no duplicate or unknown
nested fields, coherent identities and Attempt parent chain. Preserve legitimate
over-budget and zero-limit states, blocked token accounting, exhausted trackers,
and individually valid Paused/Cancelled loop vs Running TaskRun states. Never
normalize them into runnable state. SHA-256 binds content; it is not authentication
against a malicious same-UID process or root.
Owner-private files are not encryption. A privileged local process can still read
them; private task inputs must stay outside model-facing context and diagnostics.

## Assessment, never authorization

Assess sources again. Changed, unavailable, malformed or identity-conflicting
sources block correspondence. Pending/uncertain side-effect or tool audit blocks
correspondence; this first slice does not prove cross-store request/tool/snapshot
joins or provider idempotency. Even `inputs_match_only` ALWAYS has
`resume_authorized: false`; there is no resume constructor or automatic mutation,
retry, fallback, rollback, approval restoration or live provider call.
Capture may retain a structurally valid but event-inconsistent diagnostic record;
assessment reports `inconsistent_state`. Persistence success means a confirmed
private save, not a successful recovery assessment. Nonempty auxiliary audits,
even completed ones, report `audit_reconciliation_required` until joins exist.

Absent capabilities in assessment include snapshot body checks, general tool
approval reconciliation (including reusable scopes), scheduler recovery and a
consistent multi-store commit protocol.
Matching inputs alone cannot prove that repeating an external effect is safe.

## Acceptance evidence

### Markdown write comparison

A bounded provider edit records the expected replacement hash in its pre-write
checkpoint. The checkpoint still marks the observed result as pending.

```text
steerbox recovery compare-markdown <checkpoints.jsonl> <loop_run_id> <step_id> <absolute-workspace> <relative-path>
```

Use the original workspace root and the exact relative path from the run.
The command accepts `.md` and `.markdown` paths.
The comparison checks the caller's path against the selected checkpoint, then
reads the file with the same bounded hash calculation used at write time.
Results distinguish original content, expected but unverified content, identical
before and expected content, conflicts, and unavailable files. Older pre-write
checkpoints without an expected hash report `manual_intervention`.

The JSON report always carries `resume_authorized: false`. Use the result as
content evidence alongside the event and side-effect logs. A match establishes
byte correspondence in the supplied workspace. Authorship, verification and
approval still require separate evidence.

To check the pre-write snapshot as well, append both options in this order:

```text
--snapshot-root <absolute-directory> --project-id <id>
```

Supply the private snapshot directory outside the workspace. The selected
checkpoint must reference exactly one snapshot after its mutation reference.
The command checks the snapshot ID, project, goal, workspace, relative path,
byte length and raw SHA-256, then hashes the stored bytes **with the path**
against the checkpoint's before hash. Missing or invalid evidence fails the
command without printing the body or falling back to file-only comparison.

Only this mode adds `snapshot_verified: true` on success. It describes the
original bytes, not the current file: `conflict`, `uncertain` and legacy
`manual_intervention` remain possible. No event log is consulted to establish
capture provenance. Neither mode writes files, authorizes replay or restores
the snapshot.

### Recovery-input regression

Require offline round-trip and fresh-process reload tests, precise preservation of
budget/lineage/tracker, source-content changes (including same-length edits),
missing/partial/malformed logs, invalid record schema/lineage, collision and path
protection tests, and static diagnostics without private content. Spec review
precedes quality review. Record actual test results separately, not as forecasts.
