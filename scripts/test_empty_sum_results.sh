#!/usr/bin/env bash
set -euo pipefail

checker=$(dirname -- "${BASH_SOURCE[0]}")/check_empty_sum_results.sh
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT

# The supplied exit code belongs to libtest. The checker must accept both baselines.
check_file() {
    local name=$1 expected=$2 mode=$3 code=$4 status=0
    bash "$checker" "$mode" "$code" "$tmp/stdout" >"$tmp/results" 2>/dev/null || status=$?
    if [[ $expected == accept ]]; then
        if (( status == 0 )) && cmp -s "$tmp/$name.expected" "$tmp/results"; then
            return 0
        fi
    elif [[ $expected == reject && $status == 1 && ! -s $tmp/results ]]; then
        return 0
    fi
    printf 'FAIL %s: expected %s, checker exited %s or stdout mismatched\n' "$name" "$expected" "$status" >&2
    exit 1
}

check() {
    printf '%s\n' "${@:5}" >"$tmp/stdout"
    check_file "${@:1:4}"
}

header=('' 'running 5 tests')
empty='test empty ... ok'
failed='test empty ... FAILED'
others=(
    'test mixed_signs ... ok'
    'test negatives ... ok'
    'test nonempty_zero ... ok'
    'test singleton ... ok'
)
success='test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s'
failure='test result: FAILED. 4 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s'
details=(
    '' 'failures:' '' '---- empty stdout ----' ''
    "thread 'empty' panicked at src/totals.rs:2:31:"
    'index out of bounds: the len is 0 but the index is 0'
    'note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace'
    '' ''
)
defect_prefix=("${header[@]}" "$failed" "${others[@]}" "${details[@]}")
failure_list=('failures:' '    empty' '')
fixed=("${header[@]}" "$empty" "${others[@]}" '' "$success" '')
defect=("${defect_prefix[@]}" "${failure_list[@]}" "$failure" '')

other_results=(mixed_signs=ok negatives=ok nonempty_zero=ok singleton=ok)
printf '%s\n' empty=ok "${other_results[@]}" >"$tmp/fixed.expected"
printf '%s\n' empty=FAILED "${other_results[@]}" >"$tmp/defect.expected"
printf '%s\n' "${other_results[@]}" empty=FAILED >"$tmp/reordered.expected"
check fixed accept fixed 0 "${fixed[@]}"
check defect accept defect 101 "${defect[@]}"
check reordered accept defect 101 "${header[@]}" "${others[@]}" "$failed" \
    "${details[@]}" "${failure_list[@]}" "$failure" ''
check fixed-wrong-exit reject fixed 101 "${fixed[@]}"
check defect-wrong-exit reject defect 0 "${defect[@]}"
check defect-wrong-nonzero reject defect 1 "${defect[@]}"

# Keep the advertised totals intact so a summary-only check cannot pass.
check missing reject fixed 0 "${header[@]}" "${others[@]}" '' "$success" ''
check duplicate reject fixed 0 "${header[@]}" "${others[0]}" "${others[@]}" '' "$success" ''
check ignored reject fixed 0 "${header[@]}" 'test empty ... ignored' "${others[@]}" '' "$success" ''
check extra reject fixed 0 "${header[@]}" "$empty" "${others[@]}" 'test unexpected ... ok' '' "$success" ''
check false-success reject fixed 0 "${header[@]}" "$failed" "${others[@]}" '' "$success" ''
check summary-only reject fixed 0 "$success" ''
check appended-success reject fixed 0 "${defect[@]}" "$success" ''
check wrong-failure reject defect 101 "${header[@]}" "$empty" 'test mixed_signs ... FAILED' \
    "${others[@]:1}" "${details[@]}" "${failure_list[@]}" "$failure" ''
check missing-list reject defect 101 "${defect_prefix[@]}" "$failure" ''
check empty-list reject defect 101 "${defect_prefix[@]}" 'failures:' '' "$failure" ''
check wrong-list reject defect 101 "${defect_prefix[@]}" 'failures:' '    singleton' '' "$failure" ''
check duplicate-name reject defect 101 "${defect_prefix[@]}" 'failures:' '    empty' '    empty' '' "$failure" ''
check duplicate-list reject defect 101 "${defect_prefix[@]}" "${failure_list[@]}" "${failure_list[@]}" "$failure" ''
check truncated-fixed reject fixed 0 "${header[@]}" "$empty" "${others[@]}" ''
check truncated-defect reject defect 101 "${defect_prefix[@]}" "${failure_list[@]}"

# Both transcripts would otherwise pass. Keep the NUL out of shell variables.
printf '%s\n' "${fixed[@]}" >"$tmp/stdout"
printf '\0\n' >>"$tmp/stdout"
check_file embedded-nul reject fixed 0
printf '%s\n' "${header[@]}" "$empty" "${others[@]}" '' >"$tmp/stdout"
printf '%s' "$success" >>"$tmp/stdout"
check_file no-final-newline reject fixed 0

printf 'empty_sum_results=passed input=synthetic\n'
