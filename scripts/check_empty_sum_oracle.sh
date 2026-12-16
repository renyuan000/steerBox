#!/usr/bin/env bash
# Compare exact bytes outside the process running the implementation.
set -euo pipefail
export LC_ALL=C
# The embedded checker receives a seekable anonymous file after stderr was
# independently checked. Keep a descriptor across the comparison pipeline.
if [[ $# == 3 && $3 == --stdin ]]; then
    exec 8<&0
    input=/proc/self/fd/8
    [[ -f $input ]] || exit 1
else
    [[ $# -ge 3 && -f $3 && ! -L $3 ]] || exit 1
    input=$3
    if [[ $1 != --suite ]]; then
        [[ $# == 4 && -f $4 && ! -L $4 && ! -s $4 ]] || exit 1
    fi
fi
if [[ $# == 3 && $1 == --suite ]]; then
    case $2 in
        fixed) first='empty exit=0 verdict=passed argv=' ;;
        defect) first='empty exit=42 verdict=panic argv=' ;;
        *) exit 1 ;;
    esac
    printf '%s\n' "$first" \
        'singleton exit=0 verdict=passed argv=7' \
        'mixed_signs exit=0 verdict=passed argv=2147483647 5 -2' \
        'negatives exit=0 verdict=passed argv=-7 -2' \
        'nonempty_zero exit=0 verdict=passed argv=-9 9' | cmp -s - "$input"
    exit
fi
case $1 in
    empty|nonempty_zero) expected=0 ;;
    singleton) expected=7 ;;
    mixed_signs) expected=2147483650 ;;
    negatives) expected=-9 ;;
    *) exit 1 ;;
esac
if [[ $1 == empty && $2 == 42 && ! -s $input ]]; then
    printf 'panic\n'
    exit 0
fi
[[ $2 == 0 ]] || exit 1
printf '%s\n' "$expected" | cmp -s - "$input" || exit 1
printf 'passed\n'
