#!/usr/bin/env bash
set -euo pipefail
umask 077

if [[ $# -ne 3 || ( $1 != defect && $1 != fixed ) ]]; then
    printf 'usage: %s <defect|fixed> <exit_code> <stdout-file>\n' "${0##*/}" >&2
    exit 2
fi

reject() {
    printf 'check_empty_sum_results: unexpected test result\n' >&2
    exit 1
}

# Only the trusted empty-sum-v1 fixture, using single-threaded libtest output.
declare -A expected=([empty]=ok [singleton]=ok [mixed_signs]=ok [negatives]=ok [nonempty_zero]=ok)
if [[ $1 == defect ]]; then
    [[ $2 == 101 ]] || reject
    expected[empty]=FAILED
    summary='test result: FAILED. 4 passed; 1 failed'
else
    [[ $2 == 0 ]] || reject
    summary='test result: ok. 5 passed; 0 failed'
fi
summary+='; 0 ignored; 0 measured; 0 filtered out; finished in '

# In the C locale read counts bytes. Success means NUL or a 65,537th byte.
export LC_ALL=C
if [[ $3 == --stdin ]]; then
    [[ -f /dev/stdin ]] || reject
else
    [[ -f $3 && ! -L $3 && -r $3 ]] || reject
    exec < "$3" || reject
fi
if IFS= read -r -d '' -n 65537 transcript; then
    reject
fi
[[ $transcript == *$'\n' ]] || reject

results=()
phase=header
row='^test ([a-z_]+) \.\.\. (ok|FAILED)$'
duration='^[0-9]+\.[0-9]+s$'
while IFS= read -r line; do
    [[ -n $line ]] || continue
    case $phase in
        header)
            [[ $line == 'running 5 tests' ]] || reject
            phase=results
            ;;
        results)
            [[ $line =~ $row ]] || reject
            name=${BASH_REMATCH[1]}
            [[ ${expected[$name]-} == "${BASH_REMATCH[2]}" ]] || reject
            results+=("$name=${BASH_REMATCH[2]}")
            unset 'expected[$name]'
            if (( ${#expected[@]} == 0 )); then
                phase=summary
                if [[ $1 == defect ]]; then
                    phase=diagnostic_header
                fi
            fi
            ;;
        diagnostic_header)
            [[ $line == 'failures:' ]] || reject
            phase=stdout_header
            ;;
        stdout_header)
            [[ $line == '---- empty stdout ----' ]] || reject
            phase=diagnostics
            ;;
        diagnostics)
            # Ignore panic text, but never swallow another test or report header.
            case $line in
                failures:) phase=failure_list ;;
                '---- '*|'test '*|'running '*|'failures:'*) reject ;;
            esac
            ;;
        failure_list)
            [[ $line == '    empty' ]] || reject
            phase=summary
            ;;
        summary)
            [[ $line == "$summary"* && ${line#"$summary"} =~ $duration ]] || reject
            phase=done
            ;;
        done) reject ;;
    esac
done <<< "$transcript"
[[ $phase == done ]] || reject
printf '%s\n' "${results[@]}"
