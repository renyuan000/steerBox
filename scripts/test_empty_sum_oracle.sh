#!/usr/bin/env bash
set -euo pipefail
umask 077
export LC_ALL=C

checker=$(dirname -- "$0")/check_empty_sum_oracle.sh
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT

# Keep both the synthetic streams and the verdict byte-exact, including NUL and LF.
check() {
    local name=$1 expected=$2 key=$3 code=$4 status=0
    printf '%b' "$5" >"$tmp/stdout"
    printf '%b' "$6" >"$tmp/stderr"
    bash "$checker" "$key" "$code" "$tmp/stdout" "$tmp/stderr" \
        >"$tmp/verdict" 2>"$tmp/diagnostic" || status=$?
    if [[ $expected == reject ]]; then
        if (( status != 0 )) && [[ ! -s $tmp/verdict ]]; then
            return 0
        fi
    elif (( status == 0 )) && printf '%s\n' "$expected" | cmp -s - "$tmp/verdict"; then
        return 0
    fi
    printf 'FAIL %s: expected %s, checker exited %s\n' "$name" "$expected" "$status" >&2
    exit 1
}

check empty passed empty 0 '0\n' ''
check singleton passed singleton 0 '7\n' ''
check mixed-signs passed mixed_signs 0 '2147483650\n' ''
check negatives passed negatives 0 '-9\n' ''
check nonempty-zero passed nonempty_zero 0 '0\n' ''
check caught-panic panic empty 42 '' ''

check wrong-empty reject empty 0 '1\n' ''
check wrong-singleton reject singleton 0 '0\n' ''
check wrapped-i32 reject mixed_signs 0 '-2147483646\n' ''
check wrong-sign reject negatives 0 '9\n' ''
check wrong-zero reject nonempty_zero 0 '-9\n' ''
check unknown reject unknown 0 '0\n' ''
check overflow reject empty 0 '18446744073709551616\n' ''
check negative-zero reject empty 0 '-0\n' ''
check leading-zero reject singleton 0 '07\n' ''
check plus-sign reject singleton 0 '+7\n' ''
check leading-space reject singleton 0 ' 7\n' ''
check trailing-space reject singleton 0 '7 \n' ''
check crlf reject singleton 0 '7\r\n' ''
check no-output reject empty 0 '' ''
check missing-lf reject singleton 0 '7' ''
check extra-lf reject singleton 0 '7\n\n' ''
check duplicate reject singleton 0 '7\n7\n' ''
check forged-pass reject singleton 0 'passed\n' ''
check forged-test reject empty 0 'test empty ... ok\n' ''
check extra-text reject singleton 0 '7\npassed\n' ''
check embedded-nul reject singleton 0 '7\0\n' ''
check trailing-nul reject singleton 0 '7\n\0' ''
printf -v padding '%065536d' 0
check overlong reject singleton 0 "7\n$padding" ''
check stderr-text reject singleton 0 '7\n' 'warning\n'
check stderr-nul reject singleton 0 '7\n' '\0'
check nonzero reject singleton 1 '7\n' ''
check timeout reject empty 124 '0\n' ''
check uncaught-panic reject empty 101 '' ''
check invalid-exit reject empty invalid '0\n' ''

for key in singleton mixed_signs negatives nonempty_zero unknown; do
    check "unexpected-panic-$key" reject "$key" 42 '' ''
done
check panic-with-value reject empty 42 '0\n' ''
check panic-with-lf reject empty 42 '\n' ''
check panic-with-stderr reject empty 42 '' 'panic\n'
check panic-with-nul reject empty 42 '' '\0'
check forged-panic reject empty 0 'panic\n' ''

check_suite() {
    local name=$1 expected=$2 mode=$3 status=0
    shift 3
    printf '%b\n' "$@" >"$tmp/rows"
    bash "$checker" --suite "$mode" "$tmp/rows" \
        >"$tmp/verdict" 2>"$tmp/diagnostic" || status=$?
    if [[ $expected == accept && $status == 0 || $expected == reject && $status != 0 ]]; then
        return 0
    fi
    printf 'FAIL suite %s: expected %s, checker exited %s\n' "$name" "$expected" "$status" >&2
    exit 1
}

empty='empty exit=0 verdict=passed argv='
panic='empty exit=42 verdict=panic argv='
singleton='singleton exit=0 verdict=passed argv=7'
mixed='mixed_signs exit=0 verdict=passed argv=2147483647 5 -2'
negatives='negatives exit=0 verdict=passed argv=-7 -2'
zero='nonempty_zero exit=0 verdict=passed argv=-9 9'
rest=("$singleton" "$mixed" "$negatives" "$zero")

check_suite fixed accept fixed "$empty" "${rest[@]}"
check_suite defect accept defect "$panic" "${rest[@]}"
check_suite missing reject fixed "$empty" "$singleton" "$mixed" "$negatives"
check_suite reordered reject fixed "$empty" "$mixed" "$singleton" "$negatives" "$zero"
check_suite duplicate reject fixed "$empty" "${rest[@]}" "$zero"
check_suite panic-in-fixed reject fixed "$panic" "${rest[@]}"
check_suite passed-in-defect reject defect "$empty" "${rest[@]}"
check_suite wrong-verdict reject defect 'empty exit=42 verdict=passed argv=' "${rest[@]}"
check_suite same-sum reject fixed "$empty" "$singleton" \
    'mixed_signs exit=0 verdict=passed argv=2147483647 4 -1' "$negatives" "$zero"
check_suite nul reject fixed "$empty" "$singleton" "$mixed" "$negatives" "$zero\0"

printf 'empty_sum_oracle=passed input=synthetic\n'
