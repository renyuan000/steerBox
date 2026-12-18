#!/usr/bin/env bash
set -euo pipefail
umask 077
export PATH=/usr/bin:/bin LC_ALL=C

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
source_script=$script_dir/verify_empty_sum.sh
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT

# Load only the production helpers; never execute the authorization entrypoint.
awk '
    /^fail\(\) \{$/ { failures++; copy = 1 }
    /^run_product_build\(\) \{$/ { builds++; copy = 1 }
    copy && /^[[:alnum:]_]+\(\) \{$/ && !/^(fail|run_product_build)\(\) \{$/ { exit 1 }
    copy { print }
    copy && /^\}$/ { copy = 0; closed++ }
    END { if (failures != 1 || builds != 1 || closed != 2) exit 1 }
' "$source_script" >"$tmp/helpers.sh" || {
    printf 'FAIL extracting build helpers\n' >&2
    exit 1
}
source "$tmp/helpers.sh"

# The status query runs in a pipeline. Record both calls across subshells.
cli() {
    printf '%s\0' "$#" "$@" >>"$runtime/calls"
    case "$1 $2" in
        'dev build-empty-sum')
            [[ $4 == fixed ]] || return 17
            printf 'synthetic-result\n'
            ;;
        'approval status')
            printf 'synthetic-private-status-error\n' >&2
            [[ -f $ledger ]] || return 1
            cat -- "$ledger"
            ;;
        *) return 99 ;;
    esac
}

check() {
    local runtime=$tmp/$1 expected=$2 markers=$3 status=0
    local ledger=$runtime/.steerbox/approvals.jsonl dir=$runtime/.steerbox/build-synthetic
    local -a args=("$runtime/config.json" comment "$runtime/work tree" synthetic-key sha256:synthetic)
    mkdir -p "$runtime/.steerbox"
    if [[ $1 != missing ]]; then
        # Synthetic approval status view, including data diagnostics must never echo.
        printf '[{"request_id":"verify-synthetic-key:build:approval","tool_id":"build_empty_sum_v1","effective_status":"%s","extra":"private-ledger"}]\n' \
            "$1" >"$ledger"
        if [[ $1 == duplicate ]]; then
            jq '.[0].effective_status = "approved" | . + .' "$ledger" >"$runtime/duplicates"
            ledger=$runtime/duplicates
        fi
        mkdir "$dir"
        printf 'private-planned\n' >"$dir/planned.json"
        printf 'private-started\n' >"$dir/started.json"
        if [[ $1 == pending ]]; then
            printf 'private-built\n' >"$dir/built.json"
            printf 'private-pending\n' >"$dir/finalization-pending.json"
        fi
    fi

    # fail exits the shell; keep the assertions in the parent.
    (run_product_build product_comment_build "$runtime/receipt" "${args[@]}") \
        >"$runtime/stdout" 2>"$runtime/stderr" || status=$?
    if ! printf '%s\0' 7 dev build-empty-sum "${args[@]}" 3 approval status "${args[0]}" |
        cmp -s - "$runtime/calls"; then
        printf 'FAIL %s: expected one build and one status query\n' "$1" >&2
        exit 1
    fi
    if [[ $status != 1 || -s $runtime/stdout || -s $runtime/receipt ]] ||
       ! printf '%s\n' "empty_sum_build_observed case=comment approval=$expected markers=$markers" \
           'empty_sum=blocked stage=product_comment_build case=comment exit=17' |
           cmp -s - "$runtime/stderr"; then
        printf 'FAIL %s: unexpected build diagnostics (exit=%s)\n' "$1" "$status" >&2
        exit 1
    fi
}

check consumed consumed directory,planned,started
check pending unknown directory,planned,started,built,finalization-pending
check duplicate unknown directory,planned,started
check private-status unknown directory,planned,started
check missing unknown none

runtime=$tmp/success
mkdir "$runtime"
args=("$runtime/config.json" fixed "$runtime/work tree" synthetic-key sha256:synthetic)
run_product_build product_build "$runtime/receipt" "${args[@]}" >"$runtime/stdout" 2>"$runtime/stderr"
[[ ! -s $runtime/stdout && ! -s $runtime/stderr ]]
printf 'synthetic-result\n' | cmp -s - "$runtime/receipt"
printf '%s\0' 7 dev build-empty-sum "${args[@]}" | cmp -s - "$runtime/calls"
printf 'empty_sum_build_diagnostics=passed input=synthetic\n'
