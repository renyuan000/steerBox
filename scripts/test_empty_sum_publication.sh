#!/usr/bin/env bash
set -euo pipefail
umask 077

checker=$(dirname -- "$0")/check_empty_sum_publication.sh
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT

project=check-sum-synthetic
before=sha256:b4e2df7be1472b3ae67c4c13c781df7d861cd77de9e363a22715222f84f40ed5
comment=sha256:23d9eca3ea10366e65e07ccca7ffa419619c4cebe859797e45813f93a13b3b65
fixed=sha256:1c1e7306578c35e6517eb861f3478a13319b40368ab93e73f75dcc28731c8980

# The second publication shares the event log, not the workspace or receipt.
jq -n --arg project "$project" --arg before "$before" --arg comment "$comment" --arg fixed "$fixed" '
    def publication($key; $after; $offset; $digit):
        ("loop-" + $key) as $loop | ("task-" + $key) as $task
        | ($loop + ":attempt:1") as $attempt
        | (if $offset == 0 then "" else "@loop:" + $loop + ":" end) as $prefix
        | {project_id:$project, loop_run_id:$loop} as $run
        | ($run + {task_run_id:$task, attempt_id:$attempt, step_id:null}) as $step
        | {workspace_root_hash:("sha256:" + ($digit * 64)), path:"src/totals.rs", after_sha256:$after} as $binding
        | {verification_id:($loop + ":step-1:source_bytes"), task_id:$task, task_run_id:$task,
           attempt_id:$attempt, check_type:"source_bytes", command_or_evaluator_ref:"source_readback_v1",
           status:"passed", artifact_refs:[$after],
           started_at:"2026-12-16T00:00:01Z", finished_at:"2026-12-16T00:00:02Z"} as $result
        | ($step + {event_type:"source_bytes_verified", event_id:($prefix + "step-1:bytes_verified"),
           sequence_no:($offset + 8), payload:($binding + {tool_id:"edit_source", action_id:"source-step-1",
              tests_run:false, verification_result:$result})}) as $verified
        | {events:[
            ($step + {event_type:"source_patch_authorized", event_id:($prefix + "step-1:authorized"),
                sequence_no:($offset + 3), payload:($binding + {before_sha256:$before,
                    approval_request_id:($loop + ":step-1:edit_source:approval"), verification_required:"source_readback_v1"})}),
            $verified,
            ($run + {task_run_id:$task, attempt_id:$attempt, event_type:"loop_completed", event_id:($loop + ":completed"),
                sequence_no:($offset + 10), payload:{status:"completed"}})
          ], receipts:[{status:"applied", written:true, bytes_verified:true, tests_run:false,
              before_sha256:$before, after_sha256:$after, loop_run_id:$loop, task_run_id:$task,
              verification_event_id:$verified.event_id, verification_sequence:$verified.sequence_no,
              verification_result:$result}]};
    {comment:publication("comment"; $comment; 0; "a"), fixed:publication("fixed"; $fixed; 10; "b")}
' >"$tmp/fixture"

check() {
    local name=$1 expected=$2 label=$3 after=$4 status=0
    jq -c '.receipts[]' "$tmp/case" >"$tmp/receipt"
    jq -c '.history[], .events[]' "$tmp/case" >"$tmp/events.jsonl"
    bash "$checker" "$tmp/receipt" "$tmp/events.jsonl" "$project" "$label" "$before" "$after" \
        >/dev/null 2>&1 || status=$?
    if [[ $expected == accept && $status == 0 || $expected == reject && $status != 0 ]]; then
        return 0
    fi
    printf 'FAIL %s: expected %s, checker exited %s\n' "$name" "$expected" "$status" >&2
    exit 1
}

jq '.comment + {history:[]}' "$tmp/fixture" >"$tmp/case"
check first-publication accept comment "$comment"
jq '.fixed + {history:.comment.events}' "$tmp/fixture" >"$tmp/base"
cp -- "$tmp/base" "$tmp/case"
check shared-history accept fixed "$fixed"

reject() {
    jq -e --arg before "$before" --arg other "$comment" "$2" "$tmp/base" >"$tmp/case"
    check "$1" reject fixed "$fixed"
}

reject missing-receipt '.receipts = []'
reject duplicate-receipt '.receipts += .receipts'
for i in 0 1 2; do
    reject "missing-$i" "del(.events[$i])"
    reject "duplicate-$i" ".events += [.events[$i]]"
    reject "wrong-project-$i" ".events[$i].project_id = \"another-project\""
    reject "wrong-loop-$i" ".events[$i].loop_run_id = \"loop-other\""
done
reject late-authorization '.events[0].sequence_no = 19'
reject tied-authorization '.events[0].sequence_no = 18'
reject early-completion '.events[2].sequence_no = 17'
reject tied-completion '.events[2].sequence_no = 18'
reject wrong-completion-task '.events[2].task_run_id = "task-comment"'
reject wrong-completion-attempt '.events[2].attempt_id = "loop-fixed:attempt:2"'
reject wrong-completion-status '.events[2].payload.status = "failed"'
reject different-approval '.events[0].payload.approval_request_id = .history[0].payload.approval_request_id'
reject conflicting-terminal '.events += [.events[2] + {event_type:"loop_failed"}]'
reject reused-verification-id '.history[1].event_id = .events[1].event_id'
reject reused-auth-id '.events[0].event_id = .history[0].event_id'
reject reused-sequence '.events[0].sequence_no = .history[2].sequence_no'
reject reversed-history '.events[0].sequence_no = 9'
reject missing-completion-id 'del(.events[2].event_id)'
reject late-change '.events |= (.[0:2] + [.[1] + {event_id:"extra", event_type:"file_change_recorded", sequence_no:19}] + .[2:])'
reject after-terminal '.events += [.events[2] + {event_id:"extra", event_type:"step_failed", sequence_no:21}]'
reject malformed-root '(.events[0,1].payload.workspace_root_hash) += "\n"'
reject empty-start '(.receipts[0].verification_result, .events[1].payload.verification_result).started_at = ""'
reject invalid-date '(.receipts[0].verification_result, .events[1].payload.verification_result).started_at = "2026-02-30T00:00:00Z"'
reject negative-duration '(.receipts[0].verification_result, .events[1].payload.verification_result).started_at = "2026-12-16T00:00:02.001Z"'

# Model events carry the step in the stored ID. Keep the forged receipt in sync.
reject wrong-authorization-step '.events[0].event_id = "@loop:loop-fixed:step-2:authorized"'
reject wrong-verification-step '(.events[1].event_id, .receipts[0].verification_event_id) = "@loop:loop-fixed:step-2:bytes_verified"'
for i in 0 1; do
    reject "wrong-task-$i" ".events[$i].task_run_id = \"task-comment\""
    reject "wrong-attempt-$i" ".events[$i].attempt_id = \"loop-fixed:attempt:2\""
    reject "wrong-path-$i" ".events[$i].payload.path = \"src/lib.rs\""
    reject "wrong-root-$i" ".events[$i].payload.workspace_root_hash = .history[0].payload.workspace_root_hash"
    reject "wrong-after-$i" ".events[$i].payload.after_sha256 = \$other"
done
reject missing-roots 'del(.events[0,1].payload.workspace_root_hash)'
reject wrong-before '.events[0].payload.before_sha256 = $other'
reject missing-readback 'del(.events[0].payload.verification_required)'
reject event-claims-tests '.events[1].payload.tests_run = true'
reject receipt-claims-tests '.receipts[0].tests_run = true'
reject unverified '.receipts[0].bytes_verified = false'
reject not-written '.receipts[0].written = false'
reject wrong-status '.receipts[0].status = "proposed"'
reject receipt-loop '.receipts[0].loop_run_id = "loop-comment"'
reject receipt-task '.receipts[0].task_run_id = "task-comment"'
reject receipt-before '.receipts[0].before_sha256 = $other'
reject receipt-after '.receipts[0].after_sha256 = $other'
reject previous-event-id '.receipts[0].verification_event_id = .history[1].event_id'
reject previous-sequence '.receipts[0].verification_sequence = .history[1].sequence_no'
reject altered-sequence '.receipts[0].verification_sequence += 1'
reject altered-event-sequence '.events[1].sequence_no += 1'
reject missing-sequence 'del(.receipts[0].verification_sequence)'
reject mismatched-result '.receipts[0].verification_result.finished_at = "2026-12-16T00:00:03Z"'

# Matching forged copies must still fail the independent run and artifact checks.
reject stale-artifact '(.receipts[0].verification_result, .events[1].payload.verification_result).artifact_refs = [$before]'
reject previous-result '(.receipts[0].verification_result, .events[1].payload.verification_result) = .history[1].payload.verification_result'
reject failed-readback '(.receipts[0].verification_result, .events[1].payload.verification_result).status = "failed"'

printf 'empty_sum_publication=passed input=synthetic\n'
