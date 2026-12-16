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

verify_inputs "$fixture" "$original"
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

run_case() {
    local label=$1 expected=$2 mode=$3 run=$tmp/$1 output=$tmp/$1-out rc=0 artifact observed
    mkdir -p "$run/src" "$output"
    cp -- "$fixture/checks.rs" "$run/"
    cp -- "$fixture/src/lib.rs" "$fixture/src/totals.rs" "$run/src/"
    verify_inputs "$run" "$original"
    if [[ $label != original ]]; then
        cli dev apply-source "$runtime/config.json" "$label" "$run" src/totals.rs \
            "sha256:$original" --approve-once "sha256:$expected" <"$tmp/$label.json" >"$tmp/$label.receipt"
        jq -es --arg version "sha256:$expected" --arg id "loop-$label:step-1:source_bytes" '
            length == 1 and (.[0] | .written == true and .bytes_verified == true and .tests_run == false
            and .verification_result.verification_id == $id and .verification_result.status == "passed"
            and .verification_result.check_type == "source_bytes" and .verification_result.artifact_refs == [$version])
        ' "$tmp/$label.receipt" >/dev/null || fail publication
    fi
    verify_inputs "$run" "$expected"
    "${limits[@]}" --cpu=10 --as=2147483648 --fsize=33554432 -- \
        "${isolate[@]}" --setenv PATH /usr/bin --dev /dev --proc /proc --size 67108864 --tmpfs /tmp \
        --ro-bind /usr/bin/rustc /usr/bin/rustc --ro-bind /usr/bin/gcc-13 /usr/bin/cc \
        --ro-bind /usr/bin/ld /usr/bin/ld --ro-bind /usr/libexec/gcc /usr/libexec/gcc \
        --ro-bind "$run/checks.rs" /src-check/checks.rs \
        --ro-bind "$run/src/lib.rs" /src-check/src/lib.rs \
        --ro-bind "$run/src/totals.rs" /src-check/src/totals.rs \
        --bind "$output" /out --chdir /src-check --remount-ro / -- \
        /usr/bin/rustc --edition=2021 --test checks.rs -o /out/checks \
        </dev/null >"$tmp/build.stdout" 2>"$tmp/build.stderr" || rc=$?
    if (( rc != 0 )); then
        printf 'case=%s build_exit=%d tests=skipped\n' "$label" "$rc" >&2
        if grep -q '^error' "$tmp/build.stderr"; then
            fail build failed
        fi
        fail build
    fi
    artifact=$(digest "$output/checks") || fail artifact
    [[ -x $output/checks ]] || fail artifact
    "${limits[@]}" --cpu=3 --as=268435456 --fsize=65536 -- \
        "${isolate[@]}" --ro-bind "$output/checks" /out/checks --remount-ro / -- \
        /out/checks --test-threads=1 </dev/null >"$tmp/results" 2>"$tmp/errors" || rc=$?
    [[ ! -s $tmp/errors && $(digest "$output/checks") == "$artifact" ]] || fail test_execution
    case $rc in
        0) observed=fixed ;;
        101) observed=defect ;;
        *) fail test_execution ;;
    esac
    bash "$scripts/check_empty_sum_results.sh" "$observed" "$rc" "$tmp/results" >"$tmp/outcomes" ||
        fail test_evidence evidence_invalid
    verify_inputs "$run" "$expected"
    local report
    report=$(digest "$tmp/results") || fail report
    printf 'case=%s source=%s artifact=%s build_exit=0 test_exit=%d observed=%s report=%s ' \
        "$label" "$expected" "$artifact" "$rc" "$observed" "$report"
    paste -sd ' ' "$tmp/outcomes"
    [[ $observed == "$mode" ]] || fail test_expectation failed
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
