#!/usr/bin/env bash
# Compare exact bytes outside the process running the implementation.
set -euo pipefail
export LC_ALL=C
if [[ $# == 3 && $1 == --suite ]]; then
    [[ -f $3 && ! -L $3 ]] || exit 1
    case $2 in
        fixed) first='empty exit=0 verdict=passed argv=' ;;
        defect) first='empty exit=42 verdict=panic argv=' ;;
        *) exit 1 ;;
    esac
    printf '%s\n' "$first" \
        'singleton exit=0 verdict=passed argv=7' \
        'mixed_signs exit=0 verdict=passed argv=2147483647 5 -2' \
        'negatives exit=0 verdict=passed argv=-7 -2' \
        'nonempty_zero exit=0 verdict=passed argv=-9 9' | cmp -s - "$3"
    exit
fi
[[ $# == 4 && -f $3 && ! -L $3 && -f $4 && ! -L $4 && ! -s $4 ]] || exit 1
case $1 in
    empty|nonempty_zero) expected=0 ;;
    singleton) expected=7 ;;
    mixed_signs) expected=2147483650 ;;
    negatives) expected=-9 ;;
    *) exit 1 ;;
esac
if [[ $1 == empty && $2 == 42 && ! -s $3 ]]; then
    printf 'panic\n'
    exit 0
fi
[[ $2 == 0 ]] || exit 1
printf '%s\n' "$expected" | cmp -s - "$3" || exit 1
printf 'passed\n'
