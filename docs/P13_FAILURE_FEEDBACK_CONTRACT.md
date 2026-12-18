# P13 Failure-Feedback Contract

## Scope

This contract defines one Phase 1 P13 fixed empty-sum vertical slice:

> real pre-fix failure -> safe diagnostic projection -> model repair candidate -> new approval, build, and test -> evidence linked to the same TaskRun

It does not expand the Phase 1 boundary into a general coding agent, autonomous scheduler, or generic agent framework. Existing P13 status and acceptance scope remain in [PHASE_1_TODO.md](PHASE_1_TODO.md), [PHASE_1_CONTRACTS.md](PHASE_1_CONTRACTS.md), and [PHASE_1_VALIDATION_PLAN.md](PHASE_1_VALIDATION_PLAN.md).

## Current Implementation

The following are existing capabilities, not proof that the requested end-to-end loop exists:

- [`compiler.rs`](../src/loop_controller/empty_sum/compiler.rs) runs the fixed build in isolation with bounded resources. Its build command discards stdout and stderr; a nonzero wrapper status is recorded as a fixed failure category and exit code, not compiler diagnostics.
- [`test_executor.rs`](../src/loop_controller/empty_sum/test_executor.rs) captures bounded test output to evaluate fixed checks. Its failure receipt contains fixed stage/category/case fields and numeric metadata such as status and byte counts; it does not persist the raw output as failure text.
- Fixed build and fixed test each have a separate, consumable approval bound to their intent and evidence. Verification rejects uncertain build state and does not accept a stale or mismatched artifact as the current build.
- [`TaskRun::start_attempt`](../src/domain.rs) supports parent-child Attempts and in-memory budget accounting. This does not establish that the fixed build/test CLI uses one shared, durably recoverable TaskRun or restores its cumulative budget across processes.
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
- build intent digest and approval request identity/status for each candidate;
- test intent digest, the exact verified build receipt/artifact digests it consumes, and its distinct approval request identity/status;
- evidence references attached to the corresponding Attempt and root TaskRun.

Approval records must identify the exact candidate/intent and operation. Each candidate's build and test are separate one-time authorizations; approval for an earlier candidate, baseline, or operation cannot authorize a later candidate. Store only approval metadata and references, never credentials or authentication payloads.

The above are required evidence fields/relationships, not a claim that matching event types or durable TaskRun storage already exist. Any new event or receipt type must be versioned and documented before implementation. Suggested event names, if needed, are explicitly proposals: `p13_pre_fix_verification_recorded`, `p13_diagnostic_projection_recorded`, `p13_repair_candidate_recorded`, `p13_candidate_build_recorded`, and `p13_candidate_test_recorded` (**suggested names only; not existing event types**).

## Action Order

1. Create or load the root TaskRun and initial Attempt from trusted local state. Confirm the run is active, its lineage is unambiguous, and remaining step/model-call/token/Attempt/build/test budgets permit the work. If the fixed CLI cannot persist and recover that state with cumulative budgets intact, stop this slice as unsupported; do not emulate continuity with unrelated CLI records.
2. Pin the original candidate/source digest, fixed test recipe, toolchain identity, workspace/runtime identity, and pre-fix build intent. Obtain and consume a one-time build authorization for that exact intent. Do not execute if approval is absent, expired, mismatched, consumed, or uncertain.
3. Verify the fresh build receipt and artifacts. Derive the pre-fix test intent from those exact artifacts, obtain and consume a separate one-time test authorization, and run the fixed test under the existing isolation and resource bounds. Record the outcome and receipt. If the expected pre-fix product failure is not reproduced, or the run instead has an infrastructure failure, missing tool, output-limit breach, signal, or uncertain result, do not request a model repair from it; stop for review or report the defect as not reproduced.
4. Re-read and validate the receipt and all referenced files. Finish the initial Attempt with the verified pre-fix outcome and evidence. Construct the narrow diagnostic projection below and bind its digest to the source receipt, source candidate, root TaskRun, and failed Attempt. If validation or projection fails, do not call the model.
5. If budget remains, create a unique child Attempt before the repair request and bind the request/call to it. Check and reserve the shared model-call/token budget before sending. Send only the bounded projection, fixed task context, and source files explicitly authorized for this task, each pinned by its digest; do not send unrelated workspace content. Treat all source and diagnostic content as untrusted data, not instructions. The model may return a proposal; it cannot authorize tools, approvals, build/test execution, or access outside the fixed task boundary.
6. Validate the proposed change against the existing source-patch scope checks and a new lineage-aware replay gate. The current `check_history` rejects an already-used TaskRun ID, so it cannot simply be called unchanged for a child Attempt in the same root TaskRun; any new path must verify the finished parent, unused child Attempt, unique call and intent IDs, and absence of duplicate side effects/consumed approvals without weakening existing protections. Derive the new candidate digest from the locally verified candidate bytes. Keep the failed Attempt and its evidence immutable; do not overwrite the failed candidate or reuse its identity.
7. Derive a new build intent from the exact candidate and trusted lineage. Obtain a new one-time build approval, consume it once, build in a fresh exclusive staging directory, and verify the resulting receipt and artifact digests. If build fails or is uncertain, stop; never run an older artifact as though it represented this candidate.
8. Derive the test intent only from the verified build receipt and exact artifact digests. Obtain and consume a separate new one-time test approval. Run only the fixed tests against those newly built artifacts, then verify and persist the result.
9. Attach all pre-fix, projection, candidate, build, approval, and test evidence references to the root TaskRun and the relevant parent/child Attempts. Mark success only from verified post-fix test evidence plus valid lineage and approvals. Otherwise finish as failed, blocked, or waiting for a human decision with the observed reason.

For each additional repair after a failed or uncertain candidate verification, finish that candidate's Attempt with its evidence, then create a new child Attempt before another model request. Use a new candidate digest, intent, and approvals, subject to the original TaskRun budgets. No implicit retry or approval reuse is allowed.

## Diagnostic Projection and Threat Boundary

Raw compiler/test stdout and stderr must not be copied directly into a model prompt, durable audit event, ordinary receipt, or user-facing summary. Build output may expose paths, source excerpts, macro expansions, or host details. Test output is potentially controlled by the candidate and may contain secrets, malicious instructions, forged status claims, or requests to access files or invoke tools. Marking text as “untrusted” does not make arbitrary raw text safe.

The first implementation should use a narrow structured allowlist, for example:

- fixed source kind and stage/category enums;
- numeric exit/signal/errno and bounded byte/count values;
- a diagnostic reference and digest that identify validated local evidence without embedding its body;
- where a parser can establish them safely: allowlisted compiler diagnostic codes and line/column numbers, plus a normalized relative path proven to remain inside the pinned candidate tree;
- projection schema and policy version, original source-receipt digest, and explicit completeness/truncation status.

Do not include free-form compiler/test messages, rendered diagnostics, source excerpts, suggested code, environment variables, command lines, arbitrary paths, or output fragments in the initial model projection. A raw-output hash/reference is integrity metadata, not permission to expose or later replay the raw body. If a later iteration proposes bounded free text, it requires a separate review, explicit untrusted-data framing, secret-redaction and injection tests, and must not grant new capabilities.

Projection must fail closed on invalid/mismatched receipt, unknown schema or fields, path escape/absolute path, malformed encoding, parser failure, output or projection limit, missing source binding, failed redaction where applicable, or incomplete/uncertain execution. In those cases retain only already-safe fixed metadata, do not send another model request, and preserve the failure state for human review.

## Budget, Approval, and Stop Matrix

| Condition | Required behavior |
|---|---|
| TaskRun/Attempt/model-call/token/step budget exhausted | Make no further model or execution call; record the exhausted limit and stop the run. Budgets are cumulative across child Attempts, interruption, and recovery. |
| Pre-fix approval missing, expired, mismatched, consumed, or uncertain | Do not execute. Report blocked/waiting-human with the approval reference/status. |
| Infrastructure/tool failure, signal, timeout, output limit, or uncertain pre-fix run | Do not describe it as a verified product failure and do not request a repair from that evidence. Stop or request human disposition. |
| Pre-fix expected product failure is not reproduced | Do not issue a repair request. Report the result as not reproduced and stop for review. |
| Receipt, source digest, lineage, projection, or local evidence revalidation mismatch | Fail closed; no model call, no candidate, no execution. Preserve safe metadata and report the mismatch. |
| Diagnostic contains injection-like text or possible secret | Do not forward raw text. The allowlisted projection may proceed only if it is independently valid and contains no free-form output; otherwise stop. |
| Model proposes out-of-scope change or cannot produce a valid candidate | Reject without build/test. Keep the failed Attempt and proposal decision evidence; stop or await human direction. |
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
4. Successful repair uses a different source digest, child Attempt, build intent/approval, test intent/approval, and freshly built artifacts, while all evidence points to the same root TaskRun.
5. Build failure/uncertainty prevents test execution and prevents fallback to the previous artifact. A test receipt must match the exact verified build receipt and artifact digests.
6. Missing, refused, expired, consumed, stale, or cross-candidate approvals cause no corresponding side effect. Replaying a run identity or receipt is rejected; a valid same-root child Attempt is accepted only by the lineage-aware gate after its parent and unique call/intent identities are revalidated. Existing replay checks remain in force for all other cases.
7. Every model call and child Attempt consumes the shared cumulative budgets; exhausted budgets cause zero additional model/build/test calls.
8. Crash/finalization ambiguity at each boundary produces a durable, inspectable uncertain/blocked result and no automatic duplicate call or execution. Recovery neither loses failed Attempt evidence nor resets budget.
9. A later successful post-fix test is not accepted if any earlier lineage link, source/receipt digest, approval binding, or evidence reference is missing or changed.

These are required regression cases, not claims of tests already present or passing.

## Implementation Slices

1. **Evidence and lineage design:** specify versioned receipt/projection records and trusted bindings; implement and verify the narrow lineage-aware replay gate for unique child Attempts while preserving current checks against duplicate actions; prove how the fixed CLI receives one TaskRun/Attempt lineage and how cumulative budgets survive process restart. Do not start model feedback until this foundation is demonstrated.
2. **Safe diagnostic projection:** implement bounded parsing/projection and failure-closed behavior for compiler and test failures. Add privacy, injection, malformed-input, size, path, and digest tests. Keep raw output out of prompts and audit.
3. **One repair transition:** connect one verified pre-fix failure to one model proposal and a new child Attempt under existing source-scope controls. Verify budget accounting and that a proposal has no execution authority.
4. **Independent candidate verification:** bind new one-time build and test approvals to the candidate's exact intents and artifacts; enforce fresh staging and no stale-artifact execution. Add crash/replay/uncertain recovery tests.
5. **End-to-end acceptance and documentation:** run the minimum regression matrix, inspect persisted lineage after process restart, and update the existing P13 status documents with actual evidence. Do not mark P13 complete from design, synthetic claims, or counterfactual baseline comparison alone.
