#!/usr/bin/env bash
# Only for the private, freshly initialized empty-sum calibration runtime.
set -euo pipefail
if [[ $# != 6 || ( $4 != comment && $4 != fixed ) || -z $3 ||
      ! -f $1 || -L $1 || ! -f $2 || -L $2 ]]; then
    exit 2
fi

jq -es --slurpfile events "$2" --arg project "$3" --arg key "$4" \
    --arg before "$5" --arg after "$6" '
    def digest: type == "string" and length == 71 and test("^sha256:[0-9a-f]{64}$");
    def utc_parts:
        capture("^(?<seconds>[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2})(?:[.](?<fraction>[0-9]{1,9}))?Z\\z")
        | (.seconds + "Z") as $stamp
        | ($stamp | fromdateiso8601) as $epoch
        | select(($epoch | todateiso8601) == $stamp)
        | [$epoch, ((.fraction // "") + "000000000")[:9]];
    def sequence: type == "number" and . > 0 and . <= 9007199254740991 and floor == .;
    ("loop-" + $key) as $loop | ("task-" + $key) as $task
    | ($loop + ":attempt:1") as $attempt
    | .[0] as $receipt | $receipt.verification_result as $result
    | ($events | map(select(.loop_run_id == $loop))) as $run
    | ($run | map(select(.event_type == "source_patch_authorized"
        or .event_type == "source_bytes_verified" or .event_type == "loop_completed"
        or .event_type == "loop_failed" or .event_type == "loop_cancelled"))) as $chain
    | $chain[0] as $auth | $chain[1] as $verified
    | length == 1 and ($before | digest) and ($after | digest) and $before != $after
    and ($receipt | .status == "applied" and .written == true and .bytes_verified == true
        and .tests_run == false and .before_sha256 == $before and .after_sha256 == $after
        and .loop_run_id == $loop and .task_run_id == $task)
    and ($chain | map(.event_type)) == ["source_patch_authorized","source_bytes_verified","loop_completed"]
    and (all($events[]; (.event_id | type == "string" and length > 0) and (.sequence_no | sequence)))
    and ($events | map(.event_id) | unique | length) == ($events | length)
    and (all(range(1; $events | length); . as $i | $events[$i-1].sequence_no < $events[$i].sequence_no))
    and (all($chain[]; .project_id == $project and .task_run_id == $task and .attempt_id == $attempt))
    and $chain[2].event_id == ($loop + ":completed") and $run[-1] == $chain[2]
    and $chain[2].payload.status == "completed"
    and (all($run[] | select(.sequence_no > $verified.sequence_no);
        .event_type != "file_change_recorded" and .event_type != "source_patch_started"
        and .event_type != "step_failed" and .event_type != "workspace_recovery_required"))
    and ($auth.event_id == "step-1:authorized" or $auth.event_id == ("@loop:" + $loop + ":step-1:authorized"))
    and ($verified.event_id == "step-1:bytes_verified" or $verified.event_id == ("@loop:" + $loop + ":step-1:bytes_verified"))
    and $auth.payload.approval_request_id == ($loop + ":step-1:edit_source:approval")
    and (all($chain[:2][]; .step_id == null and .payload.path == "src/totals.rs"
        and .payload.after_sha256 == $after))
    and ($auth.payload | .before_sha256 == $before and .verification_required == "source_readback_v1"
        and (.workspace_root_hash | digest) and .workspace_root_hash == $verified.payload.workspace_root_hash)
    and $verified.event_id == $receipt.verification_event_id
    and $verified.sequence_no == $receipt.verification_sequence
    and ($verified.payload | .tool_id == "edit_source" and .action_id == "source-step-1"
        and .tests_run == false and .verification_result == $result)
    and ($result | .verification_id == ($loop + ":step-1:source_bytes")
        and .task_id == $task and .task_run_id == $task and .attempt_id == $attempt
        and .command_or_evaluator_ref == "source_readback_v1" and .check_type == "source_bytes"
        and .status == "passed" and .artifact_refs == [$after]
        and ((.started_at | utc_parts) <= (.finished_at | utc_parts))
        and (has("exit_code") or has("output_summary") or has("failure_category") | not))
' "$1" >/dev/null 2>&1
