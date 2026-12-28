# Live source proposal and isolated apply/verify on 2026-12-28

Status: current-session live evidence at source commit
`5f9f196fe280cfca66afd9edf3487878c18fd207`. The user explicitly authorized at
most three additional paid calls for one bounded source-proposal run. Two model
calls were used; one authorized call was unused. No additional source-proposal
run, model retry, fallback, correction or feedback-model call was made;
offline apply/verify procedure corrections below used no model calls.
Together with the earlier three-call batch, as of this record the session had
six authorized calls, five used and one unused. A later three-call batch used
three more calls, and a final conditional two-call Messages retest
authorization used one call; cumulatively the authorization ceiling is eleven
calls, nine used and two unused. The unused calls remain restricted to this
source-proposal batch (one) and the untriggered conditional Messages retest
(one).

## Binary and authorization

- Clean release binary built from a `git archive HEAD` snapshot at that commit,
  SHA-256 `sha256:124fa9361c72065912a5d510f2a30d0ab3170541e59925835572d01a6f428f23`.
- Existing third-party Chat relay profile: `provider=relay`, protocol
  `openai-compatible-chat`, model `deepseek-v4.1-flash-1017`,
  `reported_token_limit=8192`.
- One source file was authorized: synthetic `src/greeting.rs` with SHA-256
  `sha256:9d20e6860ffbf7dbe0ebe5c615ca0de97b211b9a896d0af5c87dc8e5f42ecc9a`.
- Preflight returned `status=ready`, `max_calls=3`, `source_files=1`,
  `credentials_checked=false`, `network_used=false` and
  `authorization_sha256=sha256:37dd7b9182792cc08d6fed1f73ca49fdf5d84b9cda87342e3e970eb4134d0a43`.
  No paid call occurred during preflight or any earlier failed preflight-only
  probe.

## Live model run

- The isolated synthetic workspace contained only `README.md` and
  `src/greeting.rs`. The objective asked the model to replace `"Hello"` with
  `"Hi"` in `src/greeting.rs` and propose one exact patch.
- `provider-source-proposal` completed with `status=proposed`, `iterations=2`,
  `written=false`, `tests_run=false` and decision SHA-256
  `sha256:6cbe0c2a138badf4a641f7a7f5cae141b888184d9ba1de301259e61a86b5ca38`
  (469 bytes).
- Two model calls succeeded, with no failure records:
  - first: input 1166, output 229, reasoning 44, reported total 1395,
    `tool_call_count=2`, verification `passed`, finish reason `stop`;
  - second: input 1425, output 264, reasoning 134, reported total 1689,
    `tool_call_count=0`, verification `not_run`, finish reason `stop`.
  - Total: input 2591, output 493, reasoning 178, reported total 3084.
- The proposal changed exactly the unique line `"Hello"` to `"Hi"` in
  `src/greeting.rs`. The proposal did not write the workspace: the source hash
  remained unchanged after the model run.
- The first call's `verification_status=passed` refers to its tool action
  (`read_file`/`file_write_verification`), not to functional tests of the patch.
- No credential value appeared in the evidence; the scanner reported
  `credential_ok=true`.

## Offline review, apply and verify

The agent acted as the trusted test operator of the isolated synthetic
workspace and approved the version-set digest using `--approve-once`. It reviewed
the returned proposal and source patch; this was not a real human approval, user
code or a real repository. "Isolated" here means a path-separated synthetic
Git workspace under the ignored `.steerbox` directory, not an OS-level sandbox.

- Review produced approval digest
  `sha256:a8780275c2056a9fa1122128ce315dd924929fd2579f0fe417be479a3e0227fa`.
- `apply-source-set` returned `status=applied`, `written=true`,
  `bytes_verified=true`, `tests_run=false`, `source_binding=verified_model_proposal`
  and `verification_result.status=passed`.
- The apply used a separate new loop/task (`loop-srcapply-20261228-025554-90730434`
  / `task-srcapply-20261228-025554-90730434`), authorized the patch at sequence 38,
  started publication at 39, and recorded `source_bytes_verified` at sequence 41.
- The workspace source changed to SHA-256
  `sha256:920009e5dceae8b562cd0b49673e373574b0be795162ed6770e2ee6a919149d6`;
  only `src/greeting.rs` changed, by the one line `"Hello"` → `"Hi"`.
- Because the publication was a source set, the first `verify-source` invocation
  without the full `--source` manifest was refused. The corrected invocation with
  the original before digest returned `status=verified`, `bytes_verified=true`,
  `tests_run=false`, `source_binding=verified_model_proposal`,
  `verification_sequence=41` and mirrored `model_feedback`.
- A further offline preflight with `--after-verification <verify-result>` and
  `--require-verification-history once` returned `status=ready`,
  `history_checked=true`, `credentials_checked=false`, `network_used=false` and
  `workspace_write_authorized=false`. It did not call a model or write to the
  workspace.

## What this establishes

This run provides live evidence that a real model, through the constrained source
proposal path, inspected authorized synthetic source, proposed an exact patch,
and that the proposal was bound to its verification chain and reviewed, applied
and byte-verified in an isolated workspace. It also validates the source feedback
history check against events produced by a real apply/verify.

It does not establish a same-TaskRun/Attempt feedback loop: the proposal TaskRun
completed before the separate apply loop/task performed review, apply and verify.
It does not run functional tests (`tests_run=false`), execute arbitrary edits or
Bash, validate Responses/Messages or real fallback, reconcile provider billing,
or modify a real repository. One of the three additional authorized calls remains
unused.

## Evidence

- Live proposal: `.steerbox/p24-live-source-20261228/evidence-run/`
- Review/apply/verify and final summary:
  `.steerbox/p24-live-source-20261228/evidence-apply-verified/`
  - `final_summary.json`
  - `apply.json`, `verify-with-source.json`, `feedback-preflight.json`
- Isolated workspace: `.steerbox/p24-live-source-20261228/workspace/`
- Private proposal: `.steerbox/p24-live-source-20261228/proposal/`
- Clean binary: `.steerbox/p24-live-source-20261228/install/steerbox`
- The initial preflight-only probe directory and apply attempts with missing
  private file modes are retained under the same evidence root; they used no
  additional model calls. The first apply attempts failed because the
  reconstructed evidence files were group/other-readable; after restoring
  private modes, apply and verify succeeded. The first verify invocation omitted
  the full `--source` manifest and was refused; the corrected invocation passed.
