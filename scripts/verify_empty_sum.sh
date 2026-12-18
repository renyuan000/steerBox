#!/usr/bin/env bash
# Offline calibration only. No caller-supplied source, commands, or test programs.
set -euo pipefail
umask 077
export PATH=/usr/bin:/bin LC_ALL=C
if [[ $# != 5 || $1 != /* || ! -x $1 || ! -f $1 ||
      $2 != --authorize-build || $3 != once || $4 != --authorize-tests || $5 != once ]]; then
    printf 'usage: bash scripts/verify_empty_sum.sh /absolute/steerbox --authorize-build once --authorize-tests once\n' >&2
    exit 2
fi
binary=$1
scripts=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
fixture=$scripts/../docs/fixtures/empty-sum-v1
probe=1602a8ce634a9178553a80534fbefa3a368b5fa24954db008e9f66e2da49555a
oracle=21aadacabcb3afa505cb4bd44b18802bd24be336f1c1244d03386c63f2cff235
checks=4b7edd3e9687758415a5f1aa210252a628633c9448a097e1b0d92b8ce58bb43b
interface=7e7d116607bd088c29699dd06ee6b3e43f2247966844a392a205baed82464746
original=b4e2df7be1472b3ae67c4c13c781df7d861cd77de9e363a22715222f84f40ed5
comment=23d9eca3ea10366e65e07ccca7ffa419619c4cebe859797e45813f93a13b3b65
fixed=1c1e7306578c35e6517eb861f3478a13319b40368ab93e73f75dcc28731c8980

fail() {
    printf 'empty_sum=%s stage=%s case=%s exit=%s\n' "${2:-blocked}" "$1" "${label:-setup}" "${rc:-unknown}" >&2
    exit 1
}

digest() {
    local hash
    [[ -f $1 && ! -L $1 && $(stat -c %h -- "$1") == 1 ]] || return 1
    hash=$(sha256sum <"$1") || return 1
    printf '%s' "${hash%% *}"
}

verify_inputs() {
    [[ ! -L $1 && ! -L $1/src &&
       $(digest "$1/checks.rs") == "$checks" &&
       $(digest "$1/src/lib.rs") == "$interface" &&
       $(digest "$1/src/totals.rs") == "$2" ]] || fail input_version
}

# Match workspace_read::workspace_root_hash, including the directory identity.
workspace_hash() {
    local root device inode bytes hash i
    root=$(realpath -e -- "$1") || return 1
    device=$(stat -c %d -- "$root") || return 1
    inode=$(stat -c %i -- "$root") || return 1
    printf -v bytes '%016x%016x' "$device" "$inode"
    hash=$({
        printf 'steerbox:workspace:v1\0'
        for ((i=0; i<32; i+=2)); do printf '%b' "\\x${bytes:i:2}"; done
        printf '%s' "$root"
    } | sha256sum) || return 1
    printf 'sha256:%s' "${hash%% *}"
}

verify_inputs "$fixture" "$original"
results_version=$(digest "$scripts/check_empty_sum_results.sh") || fail evaluator_version
[[ $(digest "$scripts/empty_sum_probe.rs") == "$probe" &&
   $(digest "$scripts/check_empty_sum_oracle.sh") == "$oracle" ]] || fail evaluator_version
[[ $(digest /usr/bin/rustc) == 30f44b1c46d23f193558f3b7e31f2ac1cead33c076f72d9dc6efcb2800d2d327 ]] || fail rustc
[[ $(digest /usr/bin/bwrap) == e318903862396f96de3df57264e0158682b952fd3fb53ac23d876413e7b30f71 ]] || fail bwrap
tmp=$(mktemp -d /tmp/steerbox-sum-XXXXXXXX)
runtime=
cleanup() {
    if [[ -n $runtime ]]; then
        rm -rf -- "$runtime"
    fi
    rm -rf -- "$tmp"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
mkdir -p /temp/steerbox
runtime=$(mktemp -d /temp/steerbox/check-sum-XXXXXXXX)
mkdir "$tmp/home"
cp -- "$scripts/empty_sum_probe.rs" "$tmp/probe.rs"
cp -- "$scripts/check_empty_sum_oracle.sh" "$tmp/oracle.sh"
[[ $(digest "$tmp/oracle.sh") == "$oracle" ]] || fail oracle_version
[[ $(digest "$tmp/probe.rs") == "$probe" ]] || fail probe_version
cd "$tmp"
cli() {
    env -i PATH="$PATH" HOME="$tmp/home" "$binary" "$@"
}
cli runtime init "${runtime##*/}" >/dev/null

# Only system libraries are shared across the two separate namespace roots.
isolate=(/usr/bin/bwrap --unshare-all --unshare-user --disable-userns --assert-userns-disabled
    --new-session --die-with-parent --clearenv --cap-drop ALL
    --ro-bind /usr/lib /usr/lib --ro-bind /usr/lib64 /usr/lib64
    --symlink usr/lib /lib --symlink usr/lib64 /lib64)
limits=(env -i PATH="$PATH" timeout -k 1 20 /usr/bin/prlimit --core=0 --nofile=128)

# Each build sees one driver only. The numerical probe cannot read checks.rs.
build() {
    local driver=$1 source=$2 rc=0
    shift 2
    mkdir "$output/$driver"
    "${limits[@]}" --cpu=10 --as=2147483648 --fsize=33554432 -- \
        "${isolate[@]}" --setenv PATH /usr/bin --dev /dev --proc /proc --size 67108864 --tmpfs /tmp \
        --ro-bind /usr/bin/rustc /usr/bin/rustc --ro-bind /usr/bin/gcc-13 /usr/bin/cc \
        --ro-bind /usr/bin/ld /usr/bin/ld --ro-bind /usr/libexec/gcc /usr/libexec/gcc \
        --ro-bind "$source" "/src-check/$driver.rs" \
        --ro-bind "$run/src/lib.rs" /src-check/src/lib.rs \
        --ro-bind "$run/src/totals.rs" /src-check/src/totals.rs \
        --bind "$output/$driver" /out --chdir /src-check --remount-ro / -- \
        /usr/bin/rustc --edition=2021 "$@" "$driver.rs" -o /out/program \
        </dev/null >"$tmp/build.stdout" 2>"$tmp/build.stderr" || rc=$?
    if (( rc != 0 )); then
        printf 'case=%s driver=%s build_exit=%d tests=skipped\n' "$label" "$driver" "$rc" >&2
        if grep -q '^error' "$tmp/build.stderr"; then
            fail build failed
        fi
        fail build
    fi
    [[ -x $output/$driver/program ]] || fail artifact
}

probe_value() {
    local name=$1 rc=0 verdict
    shift
    "${limits[@]}" --cpu=3 --as=268435456 --fsize=65536 -- \
        "${isolate[@]}" --ro-bind "$output/probe/program" /out/probe --remount-ro / -- \
        /out/probe "$@" </dev/null >"$tmp/value" 2>"$tmp/probe-errors" || rc=$?
    verdict=$(bash "$tmp/oracle.sh" "$name" "$rc" "$tmp/value" "$tmp/probe-errors") ||
        fail probe_result evidence_invalid
    printf '%s exit=%s verdict=%s argv=%s\n' "$name" "$rc" "$verdict" "$*" >>"$output/rows"
}

verify_preflight() {
    local label=$1 run=$2 expected=$3 response intent hash calibration publication results compiler runner
    calibration=$(digest "$scripts/verify_empty_sum.sh") || fail preflight_recipe
    publication=$(digest "$scripts/check_empty_sum_publication.sh") || fail preflight_recipe
    results=$(digest "$scripts/check_empty_sum_results.sh") || fail preflight_recipe
    compiler=$(digest "$scripts/../src/loop_controller/empty_sum/compiler.rs") || fail preflight_recipe
    runner=$(digest "$scripts/../src/loop_controller/empty_sum/runner.rs") || fail preflight_recipe

    response=$(cli dev preflight-empty-sum "$runtime/config.json" "$label" "$run" </dev/null 2>/dev/null |
        jq -es -c 'select(length == 1) | .[0] | objects' 2>/dev/null) || fail preflight
    # Hash the sorted, compact JSON bytes without jq's trailing newline.
    intent=$(jq -ecS '.build_intent | objects' <<<"$response" 2>/dev/null) || fail preflight
    hash=$(printf '%s' "$intent" | sha256sum) || fail preflight

    jq -e --slurpfile receipt "$tmp/$label.receipt" --slurpfile events "$runtime/.steerbox/events.jsonl" \
        --arg hash "sha256:${hash%% *}" --arg project "${runtime##*/}" --arg key "$label" \
        --arg workspace "$(workspace_hash "$run")" \
        --arg before "sha256:$original" --arg after "sha256:$expected" \
        --arg interface "sha256:$interface" --arg checks "sha256:$checks" \
        --arg calibration "sha256:$calibration" --arg publication "sha256:$publication" \
        --arg results "sha256:$results" --arg probe "sha256:$probe" --arg oracle "sha256:$oracle" \
        --arg compiler "sha256:$compiler" --arg runner "sha256:$runner" '
        def digest: type == "string" and length == 71 and test("^sha256:[0-9a-f]{64}$");
        $receipt[0] as $r
        | ($events | map(select(.event_type == "source_bytes_verified"
            and .event_id == $r.verification_event_id and .sequence_no == $r.verification_sequence))) as $verified
        | $verified[0].payload.workspace_root_hash as $root
        | ($verified | length == 1) and ($root | digest) and $root == $workspace
        and .status == "ready_for_approval" and .isolation == "not_checked"
        and .build_authorized == false and .tests_authorized == false
        and .build_run == false and .tests_run == false
        and .verification_event_id == $r.verification_event_id
        and .verification_sequence == $r.verification_sequence
        and (.build_intent_sha256 | digest) and .build_intent_sha256 == $hash
        and .build_intent == {
            schema: "empty-sum-v1:build:2", project_id: $project,
            loop_run_id: ("loop-" + $key), task_run_id: ("task-" + $key),
            attempt_id: ("loop-" + $key + ":attempt:1"),
            verification_event_id: $r.verification_event_id, verification_sequence: $r.verification_sequence,
            workspace_root_hash: $root, path: "src/totals.rs", before_sha256: $before, after_sha256: $after,
            fixed_inputs: {"src/lib.rs": $interface, "checks.rs": $checks},
            recipe: {calibration: $calibration, probe: $probe, oracle: $oracle,
                     results: $results, publication: $publication, compiler: $compiler, runner: $runner}
        }
    ' <<<"$response" >/dev/null 2>&1 || fail preflight
    printf 'sha256:%s\n' "${hash%% *}"
}

verify_build_decision() {
    local config=$1 label=$2 run=$3 key=$4 intent=$5 decision=$6
    local state scope ledger_hash ledger=$runtime/.steerbox/approvals.jsonl
    local -a args
    state=rejected scope=null
    if [[ $decision == approve-once ]]; then
        state=approved scope='"once"'
    fi
    args=("$config" "$label" "$run" "$key" "$intent")
    cli dev request-empty-sum-build "${args[@]}" </dev/null >"$tmp/first" 2>/dev/null || fail build_approval_request
    ledger_hash=$(digest "$ledger") || fail build_approval_history
    cli dev request-empty-sum-build "${args[@]}" </dev/null >"$tmp/retry" 2>/dev/null || fail build_approval_retry
    [[ $(digest "$ledger") == "$ledger_hash" ]] || fail build_approval_retry
    jq -es --arg id "verify-$key:build:approval" --arg intent "$intent" --slurpfile retry "$tmp/retry" '
        length == 1 and . == $retry and (.[0] |
            .approval_request_id == $id and .build_intent_sha256 == $intent
            and .status == "pending" and has("scope") and .scope == null
            and (.expires_at | type == "string" and length > 0)
            and .build_run == false and .tests_authorized == false and .tests_run == false)
    ' "$tmp/first" >/dev/null 2>&1 || fail build_approval_pending

    cli dev decide-empty-sum-build "${args[@]}" "$decision" </dev/null 2>/dev/null |
        jq -es --slurpfile pending "$tmp/first" --arg state "$state" --argjson scope "$scope" '
            . == [($pending[0] | .status = $state | .scope = $scope)]
        ' >/dev/null 2>&1 || fail build_approval_decision

    # The status CLI omits the persisted scope and intent binding.
    jq -es --arg task "verify-$key" --arg project "${runtime##*/}" --arg intent "$intent" \
        --arg state "$state" --argjson scope "$scope" --slurpfile pending "$tmp/first" '
        map(select(.request.request_id == ($task + ":build:approval"))) as $records
        | ($records | length == 2)
        and ($records[0] | .status == "pending" and has("scope") and .scope == null)
        and ($records[1] | .status == $state and has("scope") and .scope == $scope)
        and $records[0].request == $records[1].request
        and ($records[1].request | .project_id == $project
            and .task_run_id == $task and .session_id == $task
            and .tool_id == "build_empty_sum_v1" and .data_class == "metadata_only"
            and .capability == ("empty-sum-build-v1:" + $intent)
            and .expires_at == $pending[0].expires_at)
    ' "$ledger" >/dev/null 2>&1 || fail build_approval_binding
}

verify_build_status() {
    local config=$1 primary=$2 alternate=${3:-false}
    cli approval status "$config" </dev/null 2>/dev/null |
        jq -es --arg primary "$primary" --argjson alternate "$alternate" '
            def row($key; $state):
                ("verify-calibration-" + $key) as $task
                | [($task + ":build:approval"), $task, $state, $state];
            [row("approve-once"; $primary), row("reject"; "rejected"),
             (if $alternate then row("other-key"; "approved") else empty end)] as $expected
            | length == 1 and (.[0] | type == "array" and length == (2 + ($expected | length))
                and ([.[] | select(.status == "consumed" and .tool_id == "edit_source")] | length == 2)
                and ([.[] | select(.tool_id == "build_empty_sum_v1")
                    | [.request_id, .task_run_id, .status, .effective_status]] | sort) == ($expected | sort))
        ' >/dev/null 2>&1 || fail build_approval_status
}

# Pin the evidence and staged inputs before registering a second verification key.
product_snapshot() {
    local dir=$1 peer=${2:-} file
    local -a builds=("${dir%/*}"/build-*)
    if [[ -n $peer ]]; then
        [[ ${#builds[@]} == 2 &&
           ( ( ${builds[0]} == "$dir" && ${builds[1]} == "$peer" ) ||
             ( ${builds[0]} == "$peer" && ${builds[1]} == "$dir" ) ) ]] || return 1
    else
        [[ ${#builds[@]} == 1 && ${builds[0]} == "$dir" ]] || return 1
    fi
    [[ ! -L $dir && ! -L $dir/checks && ! -L $dir/probe &&
       ! -e $dir/uncertain.json && ! -L $dir/uncertain.json &&
       -s $dir/checks/program && -x $dir/checks/program &&
       -s $dir/probe/program && -x $dir/probe/program ]] || return 1
    for file in planned.json started.json built.json totals.rs lib.rs checks.rs probe.rs checks/program probe/program; do
        digest "$dir/$file" || return 1
        printf '\n'
    done
}

require_test_command_refusal() {
    local rc=0 diagnostic
    cli dev "$@" </dev/null >"$tmp/test-refused.stdout" 2>"$tmp/test-refused.stderr" || rc=$?
    IFS= read -r diagnostic <"$tmp/test-refused.stderr" || fail product_test_refusal
    [[ $rc == 1 && ! -s $tmp/test-refused.stdout &&
       $diagnostic == 'steerbox: fixed test unavailable; inspect approval and test records before retry' ]] ||
        fail product_test_refusal
}

require_product_test_refusal() {
    require_test_command_refusal test-empty-sum "$@"
}

# Faults are injected only into this script's disposable synthetic project.
verify_test_interruption() {
    local dir=$1 build=$2 phase=$3
    shift 3
    local store=$runtime/.steerbox saved=$runtime/saved-$phase before after
    local -a identity=("${@:1:4}")
    case $phase in
        changed)
            mv -- "$dir/probe/program" "$saved"
            cp -- "$saved" "$dir/probe/program"
            printf x >>"$dir/probe/program"
            ;;
        interrupted)
            mkdir "$dir/test"
            printf '{"status":"planned"' >"$dir/test/planned.json"
            ;;
        orphaned) mv -- "$dir/test" "$saved" ;;
        *) fail unexpected_test_fault ;;
    esac
    before=$(test_fault_snapshot "$store") || fail fault_snapshot
    require_test_command_refusal preflight-empty-sum-test "${identity[@]}" "$build"
    require_test_command_refusal request-empty-sum-test "$@"
    require_test_command_refusal decide-empty-sum-test "$@" approve-once
    require_test_command_refusal decide-empty-sum-test "$@" reject
    require_product_test_refusal "$@"
    after=$(test_fault_snapshot "$store") || fail fault_snapshot
    [[ $before == "$after" ]] || fail fault_changed_history
    case $phase in
        changed) mv -- "$saved" "$dir/probe/program" ;;
        interrupted) mv -- "$dir/test" "$saved" ;;
        orphaned) mv -- "$saved" "$dir/test" ;;
    esac
}

test_fault_snapshot() {
    find "$1" -printf '%P %y %m %i %s %l\n' | sort || return 1
    find "$1" -type f -exec sha256sum -- {} + | sort
}

test_snapshot() {
    local dir=$1 file
    [[ ! -L $dir && ! -L $dir/checks && ! -L $dir/probe &&
       ! -e $dir/uncertain.json && ! -L $dir/uncertain.json &&
       -x $dir/checks/program && -x $dir/probe/program ]] || return 1
    for file in planned.json started.json tested.json checks/program probe/program; do
        digest "$dir/$file" || return 1
        printf '\n'
    done
}

verify_product_test() {
    local config=$1 label=$2 run=$3 key=$4 build_intent=$5 source=$6 test_exit=$7 peer=${8:-}
    local ledger=$runtime/.steerbox/approvals.jsonl events=$runtime/.steerbox/events.jsonl
    local dir=$runtime/.steerbox/build-${build_intent#sha256:}
    local task=verify-$key id=verify-$key:test:approval
    local preflight=$tmp/product-test-preflight pending=$tmp/product-test-pending
    local before=$tmp/product-test-ledger-before approved=$tmp/product-test-ledger-approved
    local receipt=$tmp/product-test-result errors=$tmp/product-test-errors
    local events_hash build_snapshot test_intent canonical hash snapshot rc=0 cli_exit=0 verdict=passed diagnostic
    local plan_hash start_hash built_hash executor_hash oracle_hash results_hash suite_hash pending_hash
    local -a args=("$config" "$label" "$run" "$key")

    if [[ $test_exit == 101 ]]; then
        cli_exit=1 verdict=failed
    fi
    events_hash=$(digest "$events") || fail product_test_history
    build_snapshot=$(product_snapshot "$dir" "$peer") || fail product_test_build
    plan_hash=$(digest "$dir/planned.json") || fail product_test_build
    start_hash=$(digest "$dir/started.json") || fail product_test_build
    built_hash=$(digest "$dir/built.json") || fail product_test_build
    executor_hash=$(digest "$scripts/../src/loop_controller/empty_sum/test_executor.rs") || fail product_test_recipe
    oracle_hash=$(digest "$scripts/check_empty_sum_oracle.sh") || fail product_test_recipe
    results_hash=$(digest "$scripts/check_empty_sum_results.sh") || fail product_test_recipe
    suite_hash=$(digest "$tmp/$label-out/rows") || fail product_test_suite
    cp -- "$ledger" "$before" || fail product_test_history
    verify_inputs "$run" "$source"
    [[ ! -e $dir/test && ! -L $dir/test ]] || fail product_test_preflight
    cli dev preflight-empty-sum-test "${args[@]}" "$build_intent" </dev/null >"$preflight" || fail product_test_preflight
    canonical=$(jq -ecsS 'select(length == 1) | .[0].test_intent | objects' "$preflight") || fail product_test_intent
    hash=$(printf '%s' "$canonical" | sha256sum) || fail product_test_intent
    test_intent=sha256:${hash%% *}
    jq -es --arg key "$key" --arg project "${runtime##*/}" --arg build "$build_intent" \
        --arg planned "sha256:$plan_hash" --arg started "sha256:$start_hash" --arg built_hash "sha256:$built_hash" \
        --arg executor "sha256:$executor_hash" --arg oracle "sha256:$oracle_hash" --arg results "sha256:$results_hash" \
        --arg intent "$test_intent" --slurpfile built "$dir/built.json" '
        length == 1 and (.[0] | .status == "ready_for_test_approval" and .tests_run == false
            and .test_intent_sha256 == $intent and (.test_intent |
                .schema == "empty-sum-v1:test:1" and .project_id == $project and .verification_key == $key
                and .build_intent_sha256 == $build and .build_approval_request_id == ("verify-" + $key + ":build:approval")
                and .planned_sha256 == $planned and .started_sha256 == $started and .built_sha256 == $built_hash
                and .executor_sha256 == $executor and .oracle_sha256 == $oracle and .results_sha256 == $results
                and ($built | length == 1) and (.artifacts | type == "object") and .artifacts == $built[0].artifacts))
    ' "$preflight" >/dev/null || fail product_test_intent

    args+=("$test_intent")
    require_product_test_refusal "${args[@]}"
    [[ ! -e $dir/test && ! -L $dir/test && $(digest "$events") == "$events_hash" &&
       $(product_snapshot "$dir" "$peer") == "$build_snapshot" ]] && cmp -s -- "$before" "$ledger" ||
        fail product_test_history
    verify_inputs "$run" "$source"

    cli dev request-empty-sum-test "${args[@]}" </dev/null >"$pending" || fail product_test_request
    jq -es --arg id "$id" --arg intent "$test_intent" '
        length == 1 and (.[0] | .approval_request_id == $id and .test_intent_sha256 == $intent
            and .status == "pending" and has("scope") and .scope == null and .tests_run == false
            and (.expires_at | type == "string" and length > 0))
    ' "$pending" >/dev/null || fail product_test_pending
    jq -es --arg id "$id" --slurpfile before "$before" '
        .[:-1] == $before and (.[-1] | .request.request_id == $id and .status == "pending"
            and has("scope") and .scope == null and .resolved_at == null)
    ' "$ledger" >/dev/null || fail product_test_pending
    pending_hash=$(digest "$ledger") || fail product_test_pending
    [[ ! -e $dir/test && ! -L $dir/test ]] || fail product_test_pending
    require_product_test_refusal "${args[@]}"
    [[ ! -e $dir/test && ! -L $dir/test && $(digest "$ledger") == "$pending_hash" &&
       $(digest "$events") == "$events_hash" && $(product_snapshot "$dir" "$peer") == "$build_snapshot" ]] ||
        fail product_test_pending
    verify_inputs "$run" "$source"

    cli dev decide-empty-sum-test "${args[@]}" approve-once </dev/null |
        jq -es --slurpfile pending "$pending" '
            . == [($pending[0] | .status = "approved" | .scope = "once")]
        ' >/dev/null || fail product_test_decision
    jq -es --arg id "$id" --arg task "$task" --arg project "${runtime##*/}" --arg intent "$test_intent" \
        --slurpfile before "$before" --slurpfile pending "$pending" '
        .[:-2] == $before and (.[-2:] as [$asked, $grant] |
            $asked.status == "pending" and $asked.scope == null and $asked.resolved_at == null
            and $grant.status == "approved" and $grant.scope == "once"
            and $asked.request == $grant.request
            and ($grant.request | .request_id == $id and .project_id == $project
                and .task_run_id == $task and .session_id == $task and .tool_id == "test_empty_sum_v1"
                and .capability == ("empty-sum-test-v1:" + $intent) and .expires_at == $pending[0].expires_at))
    ' "$ledger" >/dev/null || fail product_test_binding
    [[ ! -e $dir/test && ! -L $dir/test && $(digest "$events") == "$events_hash" &&
       $(product_snapshot "$dir" "$peer") == "$build_snapshot" ]] || fail product_test_history
    cp -- "$ledger" "$approved" || fail product_test_history
    verify_inputs "$run" "$source"
    if [[ $label == fixed ]]; then
        verify_test_interruption "$dir" "$build_intent" changed "${args[@]}"
        verify_test_interruption "$dir" "$build_intent" interrupted "${args[@]}"
    fi

    cli dev test-empty-sum "${args[@]}" </dev/null >"$receipt" 2>"$errors" || rc=$?
    [[ $rc == "$cli_exit" ]] || fail product_test_execution
    if [[ $verdict == failed ]]; then
        IFS= read -r diagnostic <"$errors" || fail product_test_execution
        [[ $diagnostic == 'steerbox: fixed functional verification failed' ]] || fail product_test_execution
    else
        [[ ! -s $errors ]] || fail product_test_execution
    fi
    snapshot=$(test_snapshot "$dir/test") || fail product_test_evidence
    # Hash exact probe bytes, including the LF on success and no bytes on panic.
    local empty_exit=0 empty_stdout=$'0\n' stdout
    local -a outputs=()
    if [[ $label == comment ]]; then
        empty_exit=42 empty_stdout=''
    fi
    for stdout in "$empty_stdout" $'7\n' $'2147483650\n' $'-9\n' $'0\n'; do
        hash=$(printf '%s' "$stdout" | sha256sum) || fail product_test_probe
        outputs+=("sha256:${hash%% *}")
    done
    jq -es --arg id "$id" --arg intent "$test_intent" --argjson expected "$canonical" \
        --arg suite "sha256:$suite_hash" --argjson empty_exit "$empty_exit" \
        --arg empty_hash "${outputs[0]}" --arg singleton "${outputs[1]}" --arg mixed "${outputs[2]}" \
        --arg negatives "${outputs[3]}" --arg zero "${outputs[4]}" \
        --slurpfile planned "$dir/test/planned.json" --slurpfile started "$dir/test/started.json" \
        --arg verdict "$verdict" --argjson exit "$test_exit" --slurpfile tested "$dir/test/tested.json" '
        def probe($name; $args; $code; $hash):
            {case: $name, argv: $args, exit: $code, stdout_sha256: $hash};
        def timestamp: type == "string" and length > 0;
        length == 1 and . == $tested and (.[0] |
            .status == "tested" and .tests_run == true and .approval_request_id == $id
            and .test_intent_sha256 == $intent and .test_intent == $expected
            and .schema == "empty-sum-v1:test-run:1"
            and (.planned_at | timestamp) and (.started_at | timestamp) and (.completed_at | timestamp)
            and $planned == [{schema, approval_request_id, test_intent_sha256, test_intent,
                              planned_at, status: "planned"}]
            and $started == [($planned[0] + {started_at, status: "started"})]
            and .verdict == $verdict and .test_exit == $exit
            and .result.verdict == $verdict and .result.test_exit == $exit
            and .result.suite_sha256 == $suite and .result.probes == [
                probe("empty"; []; $empty_exit; $empty_hash),
                probe("singleton"; ["7"]; 0; $singleton),
                probe("mixed_signs"; ["2147483647", "5", "-2"]; 0; $mixed),
                probe("negatives"; ["-7", "-2"]; 0; $negatives),
                probe("nonempty_zero"; ["-9", "9"]; 0; $zero)
            ])
    ' "$receipt" >/dev/null || fail product_test_evidence
    [[ $(digest "$dir/test/checks/program") == "$(digest "$dir/checks/program")" &&
       $(digest "$dir/test/probe/program") == "$(digest "$dir/probe/program")" ]] || fail product_test_artifact
    jq -es --slurpfile approved "$approved" '
        . == ($approved + [($approved[-1] | .status = "consumed")])
    ' "$ledger" >/dev/null || fail product_test_consumption
    cli approval status "$config" </dev/null |
        jq -es --arg id "$id" --arg task "$task" '
            length == 1 and (.[0] | type == "array" and
                ([.[] | select(.request_id == $id) | [.task_run_id, .tool_id, .status, .effective_status]]
                 == [[$task, "test_empty_sum_v1", "consumed", "consumed"]]))
        ' >/dev/null || fail product_test_consumption

    hash=$(digest "$ledger") || fail product_test_history
    require_product_test_refusal "${args[@]}"
    if [[ $label == fixed ]]; then
        verify_test_interruption "$dir" "$build_intent" orphaned "${args[@]}"
        printf 'empty_sum_test_faults=passed changed=rejected interrupted=rejected orphaned=rejected\n'
    fi
    [[ $(digest "$ledger") == "$hash" && $(digest "$events") == "$events_hash" &&
       $(product_snapshot "$dir" "$peer") == "$build_snapshot" &&
       $(test_snapshot "$dir/test") == "$snapshot" ]] || fail product_test_history
    verify_inputs "$run" "$source"
}

# The baseline has no product publication. Link its external report to the
# independent product retest only after all publication and approval checks.
report_pair() {
    local dir=$1 root built tested
    root=$(workspace_hash "$tmp/fixed") || fail pair_workspace
    built=$(digest "$dir/built.json") || fail pair_build
    tested=$(digest "$dir/test/tested.json") || fail pair_test
    [[ $root == "$baseline_root" &&
       $(digest "$tmp/original-out/evidence") == "$baseline_report" &&
       $(digest "$tmp/fixed-out/evidence") == "$fixed_report" &&
       $(digest "$dir/checks.rs") == "$checks" && $(digest "$dir/lib.rs") == "$interface" &&
       $(digest "$dir/probe.rs") == "$probe" && $(digest "$dir/totals.rs") == "$fixed" ]] ||
        fail pair_binding
    jq -esc --arg root "$root" --arg project "${runtime##*/}" \
        --arg before "$baseline_report" --arg after "$fixed_report" \
        --arg built "sha256:$built" --arg tested "sha256:$tested" \
        --arg checks "sha256:$checks" --arg interface "sha256:$interface" \
        --arg probe "sha256:$probe" --arg oracle "sha256:$oracle" --arg results "sha256:$results_version" \
        --slurpfile build "$dir/built.json" --slurpfile publication "$tmp/fixed.receipt" '
        .[0] as $test | $build[0].build_intent as $source | $publication[0] as $pub
        | select(length == 1 and ($build | length == 1) and ($publication | length == 1)
            and $source.project_id == $project and $source.workspace_root_hash == $root
            and $source.verification_event_id == $pub.verification_event_id
            and $source.verification_sequence == $pub.verification_sequence
            and $source.before_sha256 == $pub.before_sha256 and $source.after_sha256 == $pub.after_sha256
            and $source.fixed_inputs == {"checks.rs":$checks, "src/lib.rs":$interface}
            and $source.recipe.probe == $probe and $source.recipe.oracle == $oracle
            and $source.recipe.results == $results
            and $test.test_intent.built_sha256 == $built
            and $test.test_intent.build_intent_sha256 == $build[0].build_intent_sha256
            and $test.status == "tested" and $test.verdict == "passed" and $test.test_exit == 0)
        | {fixture:"empty-sum-v1", project:$project, workspace:$root,
           baseline_external:$before, fixed_external:$after,
           publication:[$source.loop_run_id,$source.task_run_id,$source.attempt_id,
                        $source.verification_event_id,$source.verification_sequence,
                        $root,$source.path,$source.before_sha256,$source.after_sha256],
           built:$built, tested:$tested, test_exit:$test.test_exit,
           suite:$test.result.suite_sha256, transcript:$test.result.transcript_sha256}
        | "empty_sum_pair=" + tojson
    ' -r "$dir/test/tested.json" || fail pair_receipts
}

run_product_build() {
    local stage=$1 output=$2 config=$3 label=$4 key=$6 intent=$7 rc=0
    local dir=$runtime/.steerbox/build-${intent#sha256:}
    local approval marker observed=none
    shift 2
    cli dev build-empty-sum "$@" </dev/null >"$output" || rc=$?
    if [[ $rc == 0 ]]; then return 0; fi

    # The temporary project is removed on exit. Report only bounded observations,
    # never ledger contents or a guessed reason for the failed build.
    approval=$(cli approval status "$config" </dev/null 2>/dev/null |
        jq -ers --arg id "verify-$key:build:approval" '
            select(length == 1) | .[0] | arrays
            | map(select(.request_id == $id and .tool_id == "build_empty_sum_v1"))
            | select(length == 1) | .[0].effective_status
            | select(. == "approved" or . == "consumed" or . == "expired")
        ' 2>/dev/null) || approval=unknown
    if [[ -d $dir && ! -L $dir ]]; then
        observed=directory
        for marker in planned started uncertain built finalization-pending; do
            if [[ -f $dir/$marker.json && ! -L $dir/$marker.json ]]; then
                observed+=,$marker
            fi
        done
    fi
    printf 'empty_sum_build_observed case=%s approval=%s markers=%s\n' "$label" "$approval" "$observed" >&2
    fail "$stage"
}

verify_build_approvals() {
    local label=fixed run=$tmp/fixed config=$runtime/config.json rc=unknown
    local ledger=$runtime/.steerbox/approvals.jsonl events=$runtime/.steerbox/events.jsonl
    local intent events_hash ledger_hash key=calibration-approve-once other=calibration-other-key

    events_hash=$(digest "$events") || fail build_approval_history
    intent=$(verify_preflight "$label" "$run" "$fixed") || fail build_approval_preflight
    local -a args=("$config" "$label" "$run" "$key" "$intent")
    local -a alternate=("$config" "$label" "$run" "$other" "$intent")
    verify_build_decision "$config" "$label" "$run" calibration-reject "$intent" reject
    verify_build_decision "${args[@]}" approve-once
    verify_build_status "$config" approved
    [[ $(digest "$events") == "$events_hash" ]] || fail build_approval_history
    verify_inputs "$run" "$fixed"
    printf 'empty_sum_build_approval=passed input=synthetic build_run=false tests_run=false\n'

    run_product_build product_build "$tmp/product-build" "${args[@]}"
    local build_dir=$runtime/.steerbox/build-${intent#sha256:}
    local snapshot canonical hash checks_binary probe_binary checks_bytes probe_bytes
    snapshot=$(product_snapshot "$build_dir") || fail product_build_evidence
    canonical=$(jq -ecS -s 'select(length == 1) | .[0].build_intent | objects' "$build_dir/built.json") ||
        fail product_build_intent
    hash=$(printf '%s' "$canonical" | sha256sum) || fail product_build_intent
    [[ sha256:${hash%% *} == "$intent" ]] || fail product_build_intent
    checks_binary=$(digest "$build_dir/checks/program") || fail product_artifact
    probe_binary=$(digest "$build_dir/probe/program") || fail product_artifact
    checks_bytes=$(stat -c %s -- "$build_dir/checks/program") || fail product_artifact
    probe_bytes=$(stat -c %s -- "$build_dir/probe/program") || fail product_artifact
    jq -es --arg key "$key" --arg intent "$intent" --argjson expected "$canonical" \
        --arg checks "sha256:$checks_binary" --arg probe "sha256:$probe_binary" \
        --argjson checks_bytes "$checks_bytes" --argjson probe_bytes "$probe_bytes" \
        --slurpfile built "$build_dir/built.json" --slurpfile planned "$build_dir/planned.json" \
        --slurpfile started "$build_dir/started.json" '
        def timestamp: type == "string" and length > 0;
        def stage($state):
            length == 1 and (.[0] | type == "object" and .status == $state
                and .schema == "empty-sum-v1:build-run:1" and .verification_key == $key
                and .approval_request_id == ("verify-" + $key + ":build:approval")
                and .build_intent_sha256 == $intent and .build_intent == $expected
                and .tests_run == false and .tests_authorized == false);
        . == $built and ($planned | stage("planned")) and ($started | stage("started"))
        and ($built | stage("built"))
        and ($planned[0].planned_at | timestamp) and ($started[0].started_at | timestamp)
        and $started[0].planned_at == $planned[0].planned_at
        and (.[0] | .planned_at == $planned[0].planned_at and .started_at == $started[0].started_at
            and (.completed_at | timestamp)
            and .artifacts.checks.path == "checks/program" and .artifacts.checks.sha256 == $checks
            and .artifacts.checks.bytes == $checks_bytes and $checks_bytes > 0
            and .artifacts.probe.path == "probe/program" and .artifacts.probe.sha256 == $probe
            and .artifacts.probe.bytes == $probe_bytes and $probe_bytes > 0)
    ' "$tmp/product-build" >/dev/null 2>&1 || fail product_build_evidence
    verify_build_status "$config" consumed
    verify_build_decision "${alternate[@]}" approve-once
    ledger_hash=$(digest "$ledger") || fail product_build_history
    local replay_key diagnostic
    for replay_key in "$key" "$other"; do
        verify_build_status "$config" consumed true
        [[ $(digest "$ledger") == "$ledger_hash" && $(digest "$events") == "$events_hash" &&
           $(product_snapshot "$build_dir") == "$snapshot" ]] || fail product_build_history
        verify_inputs "$run" "$fixed"
        rc=0
        cli dev build-empty-sum "$config" "$label" "$run" "$replay_key" "$intent" \
            </dev/null >"$tmp/replay.stdout" 2>"$tmp/replay.stderr" || rc=$?
        IFS= read -r diagnostic <"$tmp/replay.stderr" || fail product_build_replay
        [[ $rc == 1 && ! -s $tmp/replay.stdout &&
           $diagnostic == 'steerbox: fixed build unavailable; inspect approval and build records before retry' ]] ||
            fail product_build_replay
        rc=unknown
        verify_build_status "$config" consumed true
        [[ $(digest "$ledger") == "$ledger_hash" && $(digest "$events") == "$events_hash" &&
           $(product_snapshot "$build_dir") == "$snapshot" ]] || fail product_build_history
        verify_inputs "$run" "$fixed"
    done
    printf 'empty_sum_product_build=passed input=synthetic tests_run=false replay=rejected\n'

    verify_product_test "$config" "$label" "$run" "$key" "$intent" "$fixed" 0

    label=comment
    local comment_key=calibration-comment comment_run=$tmp/comment comment_intent comment_dir
    comment_intent=$(verify_preflight comment "$comment_run" "$comment") || fail product_comment_preflight
    [[ $comment_intent != "$intent" ]] || fail product_comment_preflight
    local -a comment_args=("$config" comment "$comment_run" "$comment_key" "$comment_intent")
    verify_build_decision "${comment_args[@]}" approve-once
    run_product_build product_comment_build "$tmp/product-comment-build" "${comment_args[@]}"
    comment_dir=$runtime/.steerbox/build-${comment_intent#sha256:}
    jq -es --arg key "$comment_key" --arg intent "$comment_intent" --slurpfile built "$comment_dir/built.json" '
        length == 1 and . == $built and (.[0] | .status == "built" and .verification_key == $key
            and .approval_request_id == ("verify-" + $key + ":build:approval") and .build_intent_sha256 == $intent
            and .tests_authorized == false and .tests_run == false)
    ' "$tmp/product-comment-build" >/dev/null || fail product_comment_build_evidence
    verify_product_test "${comment_args[@]}" "$comment" 101 "$build_dir"
    label=fixed
    [[ $(digest "$events") == "$events_hash" &&
       $(product_snapshot "$build_dir" "$comment_dir") == "$snapshot" ]] || fail product_build_history
    verify_inputs "$tmp/fixed" "$fixed"
    report_pair "$build_dir"
    printf 'empty_sum_product_test=passed input=synthetic tests_run=true fixed_test_exit=0 comment_test_exit=101 replay=rejected\n'
}

run_case() {
    local label=$1 expected=$2 mode=$3 run=$tmp/$1 output=$tmp/$1-out rc=0 artifact observed
    local probe_artifact transcript report root
    # Publish the repair in the exact tree that reproduced the defect. Never
    # reuse its build directory; the comment-only control has its own tree.
    if [[ $label == original ]]; then run=$tmp/fixed; fi
    mkdir "$output"
    if [[ $label != fixed ]]; then
        mkdir -p "$run/src"
        cp -- "$fixture/checks.rs" "$run/"
        cp -- "$fixture/src/lib.rs" "$fixture/src/totals.rs" "$run/src/"
    fi
    root=$(workspace_hash "$run") || fail workspace
    if [[ $label == fixed ]]; then
        [[ $root == "$baseline_root" && $(digest "$tmp/original-out/evidence") == "$baseline_report" ]] ||
            fail baseline_binding
    fi
    verify_inputs "$run" "$original"
    if [[ $label != original ]]; then
        cli dev apply-source "$runtime/config.json" "$label" "$run" src/totals.rs \
            "sha256:$original" --approve-once "sha256:$expected" <"$tmp/$label.json" >"$tmp/$label.receipt"
        bash "$scripts/check_empty_sum_publication.sh" "$tmp/$label.receipt" \
            "$runtime/.steerbox/events.jsonl" "${runtime##*/}" "$label" \
            "sha256:$original" "sha256:$expected" || fail publication
        verify_preflight "$label" "$run" "$expected" >/dev/null
    fi
    verify_inputs "$run" "$expected"
    build checks "$run/checks.rs" --test
    build probe "$tmp/probe.rs"
    artifact=$(digest "$output/checks/program") || fail artifact
    probe_artifact=$(digest "$output/probe/program") || fail probe_artifact
    "${limits[@]}" --cpu=3 --as=268435456 --fsize=65536 -- \
        "${isolate[@]}" --ro-bind "$output/checks/program" /out/checks --remount-ro / -- \
        /out/checks --test-threads=1 </dev/null >"$tmp/results" 2>"$tmp/errors" || rc=$?
    [[ ! -s $tmp/errors && $(digest "$output/checks/program") == "$artifact" ]] || fail test_execution
    case $rc in
        0) observed=fixed ;;
        101) observed=defect ;;
        *) fail test_execution ;;
    esac
    [[ $(digest "$scripts/check_empty_sum_results.sh") == "$results_version" ]] || fail evaluator_version
    bash "$scripts/check_empty_sum_results.sh" "$observed" "$rc" "$tmp/results" >"$tmp/outcomes" ||
        fail test_evidence evidence_invalid
    transcript=$(digest "$tmp/results") || fail report
    printf 'empty_sum_external_v1 case=%s project=%s source=%s interface=%s checks=%s probe=%s oracle=%s results=%s workspace=%s\n' \
        "$label" "${runtime##*/}" "$expected" "$interface" "$checks" "$probe" "$oracle" "$results_version" "$root" >"$output/evidence"
    printf 'artifact=%s probe_artifact=%s test_exit=%s transcript=%s\n' \
        "$artifact" "$probe_artifact" "$rc" "$transcript" >>"$output/evidence"
    if [[ $label != original ]]; then
        jq -ec --slurpfile events "$runtime/.steerbox/events.jsonl" '
            . as $receipt | $events[] | select(.event_id == $receipt.verification_event_id)
            | [.loop_run_id,.task_run_id,.attempt_id,.event_id,.sequence_no,.payload.workspace_root_hash,
               .payload.path,$receipt.before_sha256,$receipt.after_sha256]
        ' "$tmp/$label.receipt" >>"$output/evidence" || fail publication_binding
    fi
    probe_value empty
    probe_value singleton 7
    probe_value mixed_signs 2147483647 5 -2
    probe_value negatives -7 -2
    probe_value nonempty_zero -9 9
    [[ $(digest "$output/probe/program") == "$probe_artifact" ]] || fail probe_artifact
    bash "$tmp/oracle.sh" --suite "$observed" "$output/rows" || fail inconsistent_verdict evidence_invalid
    cat "$output/rows" >>"$output/evidence"
    verify_inputs "$run" "$expected"
    [[ $(workspace_hash "$run") == "$root" ]] || fail workspace
    report=$(digest "$output/evidence") || fail report
    awk -v key="$label" '{print "evidence=" key " " $0}' "$output/evidence"
    printf 'case=%s source=%s artifact=%s build_exit=0 test_exit=%d observed=%s report=%s ' \
        "$label" "$expected" "$artifact" "$rc" "$observed" "$report"
    paste -sd ' ' "$tmp/outcomes"
    [[ $observed == "$mode" ]] || fail test_expectation failed
    if [[ $label == original ]]; then
        baseline_root=$root
        baseline_report=$report
    elif [[ $label == fixed ]]; then
        fixed_report=$report
    fi
    if [[ $label != original ]]; then
        # Price the external test verdict, never the successful publication receipt.
        jq -ec --arg run "task-$label" --arg attempt "loop-$label:attempt:1" \
            --arg result "$observed" --arg report "sha256:$report" '
            select(.task_run_id == $run and .verification_result.task_run_id == $run
                and .verification_result.attempt_id == $attempt)
            | {schema_version:1, delivery_id:"empty-sum-v1",
               task_run_ids:(if $run == "task-comment" then [$run] else ["task-comment", $run] end),
               outcome:(if $result == "fixed" then "accepted" else "failed" end),
               evidence_ref:$report}
        ' "$tmp/$label.receipt" || fail delivery_snapshot
    fi
}

printf '%s\n' '{"expected":"pub fn sum","replacement":"// comment only\npub fn sum"}' >"$tmp/comment.json"
printf '%s\n' '{"expected":"let mut total = i64::from(values[0]);\n    for &value in &values[1..] {","replacement":"let mut total = 0_i64;\n    for &value in values {"}' >"$tmp/fixed.json"
printf 'fixture=empty-sum-v1 checks=%s interface=%s\n' "$checks" "$interface"
run_case original "$original" defect
run_case comment "$comment" defect
run_case fixed "$fixed" fixed
verify_inputs "$fixture" "$original"
printf 'empty_sum_calibration=passed autonomous_deliveries=0\n'

# Product build and test acceptance follow the independent external calibration.
verify_build_approvals
