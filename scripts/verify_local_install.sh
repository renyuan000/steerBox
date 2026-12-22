#!/usr/bin/env bash
set -euo pipefail
umask 077
mode=${1-}
calibrate=false
model_source=false
if [[ $# == 7 && $6 == --authorize-model-source && $7 == once ]]; then
    model_source=true
    set -- "${@:1:5}"
fi
if [[ $# == 5 && ( $mode == --committed || $mode == --release-package ) &&
      $2 == --authorize-build && $3 == once && $4 == --authorize-tests && $5 == once ]]; then
    calibrate=true
elif [[ $# -gt 1 || ( $# -eq 1 && $mode != --committed && $mode != --release-package ) ]]; then
    printf 'usage: %s [--committed | --release-package] [--authorize-build once --authorize-tests once [--authorize-model-source once]]\n' "${0##*/}" >&2
    exit 2
fi
if [[ $mode == --release-package ]]; then
    unset TAR_OPTIONS
fi
command -v jq >/dev/null || { printf 'jq required\n' >&2; exit 1; }

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
tmp=$(mktemp -d /tmp/steerbox-install-XXXXXXXX)
runtime=
append_runtime=
draft_runtime=
import_runtime=
dev_runtime=
cleanup() {
    if [[ -n $dev_runtime ]]; then
        rm -rf -- "$dev_runtime"
    fi
    if [[ -n $append_runtime ]]; then
        rm -rf -- "$append_runtime"
    fi
    if [[ -n $import_runtime ]]; then
        rm -rf -- "$import_runtime"
    fi
    if [[ -n $draft_runtime ]]; then
        rm -rf -- "$draft_runtime"
    fi
    if [[ -n $runtime ]]; then
        rm -rf -- "$runtime"
    fi
    rm -rf -- "$tmp"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

fail() {
    printf 'verify_local_install: %s\n' "$1" >&2
    exit 1
}

# Share only cached dependencies, not the user's Cargo config or credentials.
mkdir "$tmp/home" "$tmp/cargo" "$tmp/workspace"
if [[ -n $mode ]]; then
    # Pin both the install source and the example template to one local commit.
    snapshot_git() {
        env -i PATH="$PATH" HOME="$tmp/home" GIT_CONFIG_NOSYSTEM=1 \
            GIT_ALLOW_PROTOCOL=file GIT_NO_REPLACE_OBJECTS=1 git -C "$repo" "$@"
    }
    sha=$(snapshot_git rev-parse --verify 'HEAD^{commit}')
    snapshot_git archive --format=tar --output="$tmp/source.tar" "$sha"
    archived_sha=$(snapshot_git get-tar-commit-id <"$tmp/source.tar")
    [[ $archived_sha == "$sha" ]] || fail 'committed snapshot SHA mismatch'
    mkdir "$tmp/source"
    tar -xf "$tmp/source.tar" -C "$tmp/source"
    repo="$tmp/source"
    printf 'install_source=committed sha=%s\n' "$sha"
fi
cache=${CARGO_HOME:-$HOME/.cargo}
ln -s -- "$(cd "$cache/registry" && pwd -P)" "$tmp/cargo/registry"
cd "$tmp"
isolated_cargo() {
    local -a test_env=()
    if [[ $1 == test ]]; then
        test_env=(STEERBOX_TEST_INSTALLED_BIN="$binary" GIT_CONFIG_NOSYSTEM=1 GIT_ALLOW_PROTOCOL=file)
        if [[ $calibrate == true && -n ${sum_manifest-} ]]; then
            test_env+=(STEERBOX_TEST_SUM_MANIFEST="$sum_manifest")
        fi
    fi
    env -i PATH="$PATH" HOME="$tmp/home" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" \
        CARGO_HOME="$tmp/cargo" CARGO_TARGET_DIR="$tmp/target" "${test_env[@]}" cargo "$@"
}

if [[ $mode == --release-package ]]; then
    package="$tmp/steerbox.tar"
    stage="$tmp/stage"
    unpacked="$tmp/unpacked"
    mkdir -p "$stage/bin" "$stage/examples" "$unpacked"
    source_template="$repo/examples/relay-profile.json"
    [[ ! -L $repo/examples && -f $source_template && ! -L $source_template ]] || fail 'invalid committed template'
    template_hash=$(sha256sum <"$source_template")
    install -m 600 -- "$source_template" "$stage/examples/relay-profile.json"

    isolated_cargo build --offline --locked --release --jobs 2 --bin steerbox --manifest-path "$repo/Cargo.toml"
    built="$tmp/target/release/steerbox"
    [[ -f $built && ! -L $built && -x $built ]] || fail 'invalid release binary'
    binary_hash=$(sha256sum <"$built")
    install -m 700 -- "$built" "$stage/bin/steerbox"

    # Only these two regular members may be extracted. Keep the reference hashes outside the package.
    tar -cf "$package" -C "$stage" bin/steerbox examples/relay-profile.json
    tar -tf "$package" --absolute-names --quoting-style=escape >"$tmp/members"
    printf '%s\n' bin/steerbox examples/relay-profile.json | cmp -s - "$tmp/members" || fail 'unexpected release package members'
    types=$(LC_ALL=C tar -tvf "$package" | cut -c 1)
    [[ $types == $'-\n-' ]] || fail 'non-regular release package member'
    package_hash=$(sha256sum <"$package")
    tar -xf "$package" -C "$unpacked"
    binary="$unpacked/bin/steerbox"
    template="$unpacked/examples/relay-profile.json"
    [[ -f $binary && ! -L $binary && -x $binary && -f $template && ! -L $template ]] || fail 'invalid unpacked files'
    [[ $(sha256sum <"$binary") == "$binary_hash" ]] || fail 'release binary SHA-256 mismatch'
    [[ $(sha256sum <"$template") == "$template_hash" ]] || fail 'release template SHA-256 mismatch'
else
    isolated_cargo install --offline --locked --debug --path "$repo" --root "$tmp/install" --bin steerbox
    binary="$tmp/install/bin/steerbox"
    template="$repo/examples/relay-profile.json"
fi

cli() {
    env -i HOME="$tmp/home" "$binary" "$@"
}

# Check installed tool discovery before initializing any project or credentials.
cli tool search rg_fixed >"$tmp/tool-search.out"
grep -Eq '^rg_fixed .*side_effect_class=none risk_level=Low$' "$tmp/tool-search.out" ||
    fail 'installed fixed search metadata unavailable'
cli tool search edit_markdown >"$tmp/tool-edit.out"
grep -Eq '^edit_markdown .*side_effect_class=workspace_write risk_level=Medium$' "$tmp/tool-edit.out" ||
    fail 'installed Markdown side effect metadata unavailable'
cli tool recipe shell-safe-quoting >"$tmp/tool-recipe.json"
jq -es '
    length == 1 and (.[0] | .recipe_id == "shell-safe-quoting" and .version == 1
        and .scope == "posix-shell-word" and has("tool_id") and .tool_id == null
        and .execution_authorized == false and (.examples | type == "array" and length > 0))
' "$tmp/tool-recipe.json" >/dev/null || fail 'unexpected installed quoting recipe'
cli tool search shell >"$tmp/tool-shell.out"
grep -Fxq 'no matching tools' "$tmp/tool-shell.out" || fail 'unexpected installed shell tool'
printf 'tool_discovery=passed quoting=guidance_only\n'

# Independent byte-level check of the installed preview, without running candidate code.
mkdir -p "$tmp/preview/src"
printf 'fn value() -> i32 { 1 }\n' >"$tmp/preview/src/value.rs"
cp -a -- "$tmp/preview" "$tmp/preview-before"
before_digest=$(sha256sum <"$tmp/preview/src/value.rs")
after_digest=$(printf 'fn value() -> i32 { 2 }\n' | sha256sum)
source_before="sha256:${before_digest%% *}"
source_after="sha256:${after_digest%% *}"
printf '%s\n' '{"expected":"{ 1 }","replacement":"{ 2 }"}' >"$tmp/source-patch.json"
cli dev preview-source "$tmp/preview" src/value.rs "$source_before" <"$tmp/source-patch.json" >"$tmp/preview.json"
jq -es --arg before "$source_before" --arg after "$source_after" '
    . == [{status:"preview",before_sha256:$before,after_sha256:$after,start_line:1,written:false,tests_run:false}]
' "$tmp/preview.json" >/dev/null || fail 'unexpected source preview'
diff -qr -- "$tmp/preview-before" "$tmp/preview" || fail 'source preview changed workspace'
printf 'source_preview=passed workspace=unchanged tests_run=false\n'

# Review a synthetic response offline. Approval below still uses the independent patch.
jq '{
    decision:"complete_loop", summary:"private-review-summary",
    action:{
        schema_version:1, action_id:"fix", tool_id:"propose_source_patch",
        parameters:(. + {path:"src/value.rs"}),
        path_scope:{root:"/workspace", allowed_paths:["src/value.rs"]},
        verification:{verifier_tool_id:"preview_source", parameters:{path:"src/value.rs"}}
    }
}' "$tmp/source-patch.json" >"$tmp/source-response.json"
review_args=(dev review-source "$tmp/preview" src/value.rs "$source_before")
cli "${review_args[@]}" <"$tmp/source-response.json" >"$tmp/proposal.json" 2>"$tmp/review.err"
[[ ! -s $tmp/review.err ]] || fail 'unexpected source review diagnostics'
jq -es --arg before "$source_before" --arg after "$source_after" --slurpfile patch "$tmp/source-patch.json" '
    . == [{status:"proposed",written:false,tests_run:false,before_sha256:$before,
           after_sha256:$after,start_line:1,patch:$patch[0]}]
' "$tmp/proposal.json" >/dev/null || fail 'unexpected source proposal'
diff -qr -- "$tmp/preview-before" "$tmp/preview" || fail 'source review changed workspace'

jq '.action.tool_id = "edit_source"' "$tmp/source-response.json" >"$tmp/direct-edit.json"
status=0
cli "${review_args[@]}" <"$tmp/direct-edit.json" >"$tmp/out" 2>"$tmp/err" || status=$?
[[ $status == 1 && ! -s $tmp/out && -s $tmp/err ]] || fail 'source review did not reject edit_source'
[[ $(head -n 1 "$tmp/err") == 'steerbox: invalid source patch input' ]] || fail 'wrong source rejection reason'
if grep -Fq -e '{ 1 }' -e '{ 2 }' "$tmp/err"; then
    fail 'source review exposed patch in diagnostics'
fi
if grep -Fq 'private-review-summary' "$tmp/proposal.json" "$tmp/review.err" "$tmp/out" "$tmp/err"; then
    fail 'source review exposed response summary'
fi
diff -qr -- "$tmp/preview-before" "$tmp/preview" || fail 'rejected source review changed workspace'
printf 'source_review=proposed edit_source=rejected workspace=unchanged tests_run=false\n'

# Select the second source with the same decision, then invalidate only the first.
cp -a -- "$tmp/preview" "$tmp/review-set"
printf 'fn other() -> i32 { 3 }\n' >"$tmp/review-set/src/other.rs"
other_digest=$(sha256sum <"$tmp/review-set/src/other.rs")
review_set_args=(dev review-source-set "$tmp/review-set"
    --source src/other.rs "sha256:${other_digest%% *}" --source src/value.rs "$source_before")
cp -a -- "$tmp/review-set" "$tmp/review-set-before"
cli "${review_set_args[@]}" <"$tmp/source-response.json" >"$tmp/proposal-set.json" 2>"$tmp/review-set.err"
[[ ! -s $tmp/review-set.err ]] || fail 'unexpected source set review diagnostics'
jq -es --slurpfile proposal "$tmp/proposal.json" '
    . == [($proposal[0] + {path:"src/value.rs",source_binding:"unbound_manual"})]
' "$tmp/proposal-set.json" >/dev/null || fail 'unexpected source set proposal'
diff -qr -- "$tmp/review-set-before" "$tmp/review-set" || fail 'source set review changed workspace'

printf 'fn other() -> i32 { 4 }\n' >"$tmp/review-set/src/other.rs"
cp -a -- "$tmp/review-set" "$tmp/review-set-stale"
status=0
cli "${review_set_args[@]}" <"$tmp/source-response.json" >"$tmp/out" 2>"$tmp/err" || status=$?
[[ $status == 1 && ! -s $tmp/out && -s $tmp/err ]] || fail 'source set review did not reject stale unselected source'
[[ $(head -n 1 "$tmp/err") == 'steerbox: source path or version unavailable' ]] || fail 'wrong stale source rejection reason'
diff -qr -- "$tmp/review-set-stale" "$tmp/review-set" || fail 'rejected source set review changed workspace'
printf 'source_review_set=proposed stale_unselected=rejected workspace=unchanged tests_run=false\n'

# The CLI requires the runtime to be a direct child of /temp/steerbox.
mkdir -p /temp/steerbox
runtime=$(mktemp -d /temp/steerbox/install-check-XXXXXXXX)
project=${runtime##*/}
config="$runtime/config.json"
touch "$tmp/workspace/README.md"

status=0
cli runtime init "$project" --template "$template" >"$tmp/out" 2>"$tmp/err" || status=$?
[[ $status == 1 && ! -s $tmp/out ]] || fail 'runtime init accepted extra arguments or returned an unexpected status'
grep -Fq 'unexpected init argument' "$tmp/err" || fail 'wrong runtime init error'
[[ -z $(ls -A "$runtime") ]] || fail 'rejected runtime init wrote project files'
printf 'runtime_init_extra_args=rejected exit=1 directory=empty\n'

# Import the first profile into a default project, independently of template init.
import_runtime=$(mktemp -d /temp/steerbox/install-import-XXXXXXXX)
import_project=${import_runtime##*/}
import_config="$import_runtime/config.json"
cli init "$import_project"
validation=$(cli config validate "$import_config")
[[ $validation == "valid project=$import_project data_root=$import_runtime model_profiles=0" ]] || fail 'default project should have no profiles'
import_args=(config import-profile "$import_config" --template "$template" --model relay-chat)
result=$(cli "${import_args[@]}")
[[ " $result " == *" profile=imported "* ]] || fail 'first profile import did not report imported'
cp -a -- "$import_runtime" "$tmp/import-before"
cp -a -- "$tmp/workspace" "$tmp/import-workspace-before"
result=$(cli "${import_args[@]}")
[[ " $result " == *" profile=unchanged "* ]] || fail 'repeated profile import did not report unchanged'
diff -qr -- "$tmp/import-before" "$import_runtime" || fail 'repeated profile import changed the project'
cli config profiles "$import_config" | jq -e '
    length == 1 and .[0].model_id == "relay-chat" and .[0].credential_ref_configured == true
' >/dev/null || fail 'expected exactly one imported relay-chat profile'
diff -qr -- "$tmp/import-before" "$import_runtime" || fail 'listing imported profiles changed the project'
status=0
result=$(cli config check-credential "$import_config" relay-chat 2>"$tmp/err") || status=$?
[[ $status == 1 && ! -s $tmp/err && $result == '{"credential":"missing","network_used":false}' ]] || fail 'unexpected missing credential result'
result=$(env -i HOME="$tmp/home" STEERBOX_EXAMPLE_RELAY_KEY=synthetic-only \
    "$binary" config check-credential "$import_config" relay-chat 2>"$tmp/err")
[[ ! -s $tmp/err && $result == '{"credential":"ready","network_used":false}' ]] || fail 'unexpected synthetic credential result'
diff -qr -- "$tmp/import-before" "$import_runtime" || fail 'checking credentials changed the project'
printf 'credential_check=passed input=synthetic network_used=false\n'
result=$(cli loop preflight-markdown "$import_config" "$import_project" goal-import loop-import task-import \
    relay-chat "Add a heading" "The synthetic README.md is empty." \
    --workspace "$tmp/workspace" --path README.md)
[[ $result == 'preflight=passed scope=markdown execution=disabled credentials=not_checked transport=not_checked history=not_checked' ]] || fail 'unexpected imported profile preflight result'
diff -qr -- "$tmp/import-before" "$import_runtime" || fail 'import preflight changed the project'
diff -qr -- "$tmp/import-workspace-before" "$tmp/workspace" || fail 'import checks changed the workspace'
printf 'profile=imported repeat_profile=unchanged model=relay-chat preflight=passed content=unchanged\n'
result=$(cli config token-limit "$import_config")
[[ $result == 'reported_token_limit=unset' ]] || fail 'expected unset token limit after first import'
diff -qr -- "$tmp/import-before" "$import_runtime" || fail 'token limit query changed the project'
result=$(cli config token-limit "$import_config" --expect unset --set 4096)
[[ $result == 'reported_token_limit=4096' ]] || fail 'failed to set imported project token limit'
printf '%s\n' "$result"

cli init "$project" --template "$template"
validation=$(cli config validate "$config")
[[ $validation == "valid project=$project data_root=$runtime model_profiles=1" ]] || fail 'wrong initialized configuration'
printf '%s\n' "$validation"
cp -a -- "$runtime" "$tmp/before"
status=0
cli setup "$project" >"$tmp/out" 2>"$tmp/err" || status=$?
[[ $status == 1 && ! -s $tmp/out ]] || fail 'setup did not reject an existing configuration'
grep -Fq 'configuration already exists' "$tmp/err" || fail 'wrong setup error'
diff -qr -- "$tmp/before" "$runtime" || fail 'setup changed an initialized project'
printf 'setup_existing_config=rejected exit=1 content=unchanged\n'
result=$(cli loop preflight-markdown "$config" "$project" goal-preview loop-preview task-preview \
    relay-chat "Add a heading" "The synthetic README.md is empty." \
    --workspace "$tmp/workspace" --path README.md)
[[ $result == 'preflight=passed scope=markdown execution=disabled credentials=not_checked transport=not_checked history=not_checked' ]] || fail 'unexpected preflight result'
diff -qr -- "$tmp/before" "$runtime" || fail 'preflight changed runtime files'
[[ -f $tmp/workspace/README.md && ! -s $tmp/workspace/README.md ]] || fail 'preflight changed README.md'
printf '%s\n' "$result"

# Check the same source scope before any command or run history is created.
source_scope=("$config" "$project" goal-source-check loop-source-check task-source-check
    relay-chat "Inspect the synthetic function" "The fixture contains one Rust file."
    --workspace "$tmp/preview" --max-iterations 2
    --share-source-with synthetic-relay --source src/value.rs "$source_before")
result=$(cli loop preflight-readonly "${source_scope[@]}" 2>"$tmp/err") || fail 'source preflight failed'
[[ ! -s $tmp/err && $result == 'preflight=passed scope=source-readonly credentials=not_checked transport=not_checked history=not_checked' ]] \
    || fail 'unexpected source preflight output'
diff -qr -- "$tmp/before" "$runtime" || fail 'source preflight changed runtime files'
diff -qr -- "$tmp/preview-before" "$tmp/preview" || fail 'source preflight changed workspace'

status=0
cli loop provider-readonly "${source_scope[@]}" >"$tmp/out" 2>"$tmp/err" || status=$?
[[ $status == 1 && ! -s $tmp/out ]] || fail 'expected provider-readonly to reject source inspection'
[[ $(head -n 1 "$tmp/err") == 'steerbox: source inspection is available only in preflight-readonly' ]] \
    || fail 'wrong source inspection rejection reason'
diff -qr -- "$tmp/before" "$runtime" || fail 'rejected source inspection changed runtime files'
diff -qr -- "$tmp/preview-before" "$tmp/preview" || fail 'rejected source inspection changed workspace'
printf '%s\n' "$result"
printf 'source_provider_readonly=rejected history=unchanged workspace=unchanged\n'

# Check the installed proposal commands without passing the preflight digest to execution.
proposal_dir="$tmp/private-proposal"
mkdir -m 700 -- "$proposal_dir"
proposal_scope=("${source_scope[@]}" --proposal-dir "$proposal_dir" --credential-source env)
check_proposal_unchanged() {
    local entries
    [[ -d $proposal_dir && ! -L $proposal_dir ]] || fail 'source proposal directory replaced'
    entries=$(ls -A -- "$proposal_dir") || fail 'cannot inspect source proposal directory'
    [[ -z $entries ]] || fail 'unexpected private proposal files'
    diff -qr -- "$tmp/before" "$runtime" || fail 'source proposal check changed runtime files'
    diff -qr -- "$tmp/preview-before" "$tmp/preview" || fail 'source proposal check changed workspace'
}
cli loop preflight-source-proposal "${proposal_scope[@]}" 2>"$tmp/err" | jq -es --arg source "$source_before" '
    .[0].authorization_sha256 as $digest
    | ($digest | type == "string" and length == 71 and test("^sha256:[0-9a-f]{64}$"))
      and $digest != $source
      and . == [{status:"ready", authorization_sha256:$digest, max_calls:2, source_files:1,
                 reported_token_limit:null, credentials_checked:false, history_checked:false,
                 network_used:false, workspace_write_authorized:false}]
' >/dev/null || fail 'unexpected source proposal preflight result'
[[ ! -s $tmp/err ]] || fail 'unexpected source proposal preflight diagnostics'
check_proposal_unchanged

status=0
cli loop provider-source-proposal "${proposal_scope[@]}" >"$tmp/out" 2>"$tmp/err" || status=$?
[[ $status == 1 && ! -s $tmp/out ]] || fail 'expected rejection without source proposal authorization'
[[ $(head -n 1 "$tmp/err") == 'steerbox: matching source proposal authorization required' ]] \
    || fail 'wrong missing source proposal authorization error'
if grep -Eq 'fn value|src/value[.]rs|sha256:[0-9a-f]{64}' "$tmp/err"; then
    fail 'source proposal rejection exposed source or digest'
fi
check_proposal_unchanged
printf 'source_proposal_preflight=passed missing_authorization=rejected private_files=0 history=unchanged workspace=unchanged\n'

# Queue before the loop exists. Keep credential resolution disabled.
cli config profiles "$config" | jq -e '
    length == 1 and .[0].model_id == "relay-chat" and .[0].credential_ref_configured == true
' >/dev/null || fail 'expected a synthetic profile requiring credentials'
cancel=$(jq -nc --arg project "$project" '{
    command_id:"cancel-preview", actor_ref:"install-check", project_id:$project,
    goal_id:"goal-preview", loop_run_id:"loop-preview", task_run_id:"task-preview",
    command_kind:"cancel", correlation_id:"cancel-preview", expected_object_version:null,
    requested_at:(now | todateiso8601), payload:{}
}')
check_command() {
    jq -e --arg status "$1" --argjson request "${2:-$cancel}" '
        . as $entry | .status == $status and .payload_omitted == true
        and all($request | del(.payload) | to_entries[]; $entry[.key] == .value)
    ' >/dev/null || fail "expected command receipt $1"
}
cli command submit "$config" "$cancel" | check_command pending
cp -a -- "$tmp/workspace" "$tmp/original"
status=0
cli loop provider-markdown "$config" "$project" goal-preview loop-preview task-preview \
    relay-chat "Add a heading" "The synthetic README.md is empty." \
    --workspace "$tmp/workspace" --path README.md --authorize-markdown once \
    >"$tmp/out" 2>"$tmp/err" || status=$?
[[ $status == 1 ]] || fail 'unexpected exit status for cancelled run'
grep -Fq 'cause=cancelled close_failed=false projection_failed=false' "$tmp/err" || fail 'wrong cancellation cause'
cli command show "$config" cancel-preview | check_command applied
commands="$runtime/.steerbox/commands.jsonl"
cp -- "$commands" "$tmp/commands-before-replay"
cli command cancel "$config" loop-preview cancel-preview install-check | check_command applied
cmp -s -- "$tmp/commands-before-replay" "$commands" || fail 'cancel replay changed command history'
status=0
cli command cancel "$config" loop-preview cancel-after-terminal install-check \
    >"$tmp/out" 2>"$tmp/err" || status=$?
[[ $status == 1 && ! -s $tmp/out ]] || fail 'expected rejection of new cancellation on terminal run'
grep -Fq 'execution is already terminal' "$tmp/err" || fail 'wrong terminal cancellation error'
cmp -s -- "$tmp/commands-before-replay" "$commands" || fail 'terminal rejection changed command history'
printf 'cancel_replay=applied terminal_cancel=rejected command_history=unchanged\n'
cli execution show "$config" loop-preview | jq -e '
    .execution.loop_run_id == "loop-preview" and .execution.task_run_id == "task-preview"
    and .execution.status == "cancelled"
    and ([.events[].event_type] | index("loop_cancelled") != null and index("user_command_applied") != null
        and all(. != "model_call_started" and . != "model_action_started" and . != "loop_completed"))
' >/dev/null || fail 'missing cancellation or unexpected execution events'
cli model-call coverage "$config" | jq -e '
    type == "object" and length == 9 and all(.[]; . == 0)
' >/dev/null || fail 'expected zero call evidence'
cli model-call coverage "$config" --by-task | jq -e '. == []' >/dev/null || fail 'unexpected task coverage after cancellation'
cli model-call usage "$config" --by-task | jq -e '. == []' >/dev/null || fail 'unexpected usage'
diff -qr -- "$tmp/original" "$tmp/workspace" || fail 'cancelled execution changed workspace'
printf 'cancel_before_send=applied recorded_calls=0 workspace=unchanged\n'

# D88: use a fresh command queue, call ledgers and nonempty source.
append_runtime=$(mktemp -d /temp/steerbox/install-append-XXXXXXXX)
append_project=${append_runtime##*/}
append_config="$append_runtime/config.json"
cli init "$append_project" --template "$template"
mkdir "$tmp/append-workspace"
printf '%s\n' '# Synthetic append source' >"$tmp/append-workspace/README.md"
cp -a -- "$tmp/append-workspace" "$tmp/append-original"
cancel=$(jq -c --arg project "$append_project" '.project_id = $project | .requested_at = (now | todateiso8601)' <<<"$cancel")
cli command submit "$append_config" "$cancel" | check_command pending
status=0
cli loop provider-markdown "$append_config" "$append_project" goal-preview loop-preview task-preview \
    relay-chat "Append a paragraph" "The synthetic README.md contains a heading." \
    --workspace "$tmp/append-workspace" --path README.md --authorize-markdown once --append-only once \
    >"$tmp/out" 2>"$tmp/err" || status=$?
[[ $status == 1 ]] || fail 'unexpected exit status for cancelled append'
grep -Fq 'cause=cancelled close_failed=false projection_failed=false' "$tmp/err" || fail 'wrong append cancellation cause'
cli command show "$append_config" cancel-preview | check_command applied
cli execution show "$append_config" loop-preview | jq -e '
    .execution.loop_run_id == "loop-preview" and .execution.task_run_id == "task-preview"
    and .execution.status == "cancelled"
    and ([.events[].event_type] | index("loop_cancelled") != null and index("user_command_applied") != null
        and all(. != "file_change_recorded" and . != "loop_completed"
            and (test("^(model_call_|model_action_|tool_)") | not)))
' >/dev/null || fail 'unexpected append cancellation lifecycle'
cli model-call coverage "$append_config" | jq -e '
    type == "object" and length == 9 and all(.[]; . == 0)
' >/dev/null || fail 'unexpected append call evidence'
cli model-call coverage "$append_config" --by-task | jq -e '. == []' >/dev/null || fail 'unexpected append task coverage'
cli model-call usage "$append_config" --by-task | jq -e '. == []' >/dev/null || fail 'unexpected append usage'
for ledger in model-calls.jsonl model-calls.failures.jsonl tool-calls.jsonl; do
    [[ ! -s $append_runtime/.steerbox/$ledger ]] || fail "unexpected append evidence in $ledger"
done
diff -qr -- "$tmp/append-original" "$tmp/append-workspace" || fail 'cancelled append changed workspace'
printf 'append_only_cancel_before_send=applied recorded_calls=0 tool_calls=0 workspace=unchanged\n'

# Keep cross-protocol correction evidence separate from the single-model checks.
draft_runtime=$(mktemp -d /temp/steerbox/install-draft-XXXXXXXX)
draft_project=${draft_runtime##*/}
draft_config="$draft_runtime/config.json"
jq -e --arg project "$draft_project" --arg root "$draft_runtime" '
    select(.model_profiles[0].endpoint_protocol == "openai-compatible-chat")
    | .project_ref = $project | .data_root = $root | .reported_token_limit = 4096
    | .model_profiles += [(.model_profiles[0] + {
        model_id:"relay-draft", provider:"draft-relay", endpoint_protocol:"anthropic-messages",
        endpoint:"https://draft.example.invalid/v1"
    })]
' "$config" >"$tmp/draft-template.json" || fail 'could not build cross-protocol configuration'

# A different template limit makes accidental budget replacement observable.
jq '.reported_token_limit = 8192' "$tmp/draft-template.json" >"$tmp/import-draft-template.json"
result=$(cli config import-profile "$import_config" --template "$tmp/import-draft-template.json" --model relay-draft)
[[ " $result " == *" profile=imported "* ]] || fail 'draft profile import did not report imported'
cp -a -- "$import_runtime" "$tmp/import-draft-before"
result=$(cli loop preflight-markdown "$import_config" "$import_project" goal-import loop-import task-import \
    relay-chat "Add a heading" "The synthetic README.md is empty." \
    --workspace "$tmp/workspace" --path README.md --check-draft-model relay-draft)
[[ $result == 'preflight=passed scope=markdown execution=disabled credentials=not_checked transport=not_checked history=not_checked draft_model=checked' ]] || fail 'unexpected imported draft preflight'
result=$(cli config token-limit "$import_config")
[[ $result == 'reported_token_limit=4096' ]] || fail 'draft import did not preserve the project token limit'
diff -qr -- "$tmp/import-draft-before" "$import_runtime" || fail 'imported draft checks changed the project'
diff -qr -- "$tmp/import-workspace-before" "$tmp/workspace" || fail 'imported draft checks changed the workspace'
printf 'profile=imported model=relay-draft draft_model=checked reported_token_limit=4096\n'

# The import checks are complete. Use their empty history, separate from cancellation and failure counts.
# The shortcut needs an existing loop: queue JSON first, then replay the same intent after the hold.
takeover=$(jq -nc --arg project "$import_project" '{
    command_id:"take-preview", actor_ref:"install-check", project_id:$project,
    goal_id:"goal-take", loop_run_id:"loop-take", task_run_id:"task-take",
    command_kind:"takeover", correlation_id:"take-preview", expected_object_version:null,
    requested_at:(now | todateiso8601), payload:{}
}')
cli command submit "$import_config" "$takeover" | check_command pending "$takeover"
status=0
cli loop provider-markdown "$import_config" "$import_project" goal-take loop-take task-take \
    relay-chat "Add a heading" "The synthetic README.md is empty." \
    --workspace "$tmp/workspace" --path README.md --authorize-markdown once \
    >"$tmp/out" 2>"$tmp/err" || status=$?
[[ $status == 1 ]] || fail 'unexpected exit status for pre-send takeover'
grep -Fxq 'steerbox: provider-markdown execution failed; audit or workspace may have changed; no automatic rollback' "$tmp/err" || fail 'wrong takeover stop summary'
if grep -Fq 'decision=' "$tmp/out"; then
    fail 'unexpected decision after takeover'
fi
cli command show "$import_config" take-preview | check_command applied "$takeover"
cp -a -- "$import_runtime" "$tmp/takeover-before-replay"
cli command takeover "$import_config" loop-take take-preview install-check | check_command applied "$takeover"
cli execution show "$import_config" loop-take | jq -e --slurpfile log "$import_runtime/.steerbox/events.jsonl" '
    .execution.loop_run_id == "loop-take" and .execution.task_run_id == "task-take"
    and .execution.status == "paused" and .execution.manual_takeover == true and .execution.finished_at == null
    and ([.events[].event_type] == [$log[].event_type])
    and all(.events[].event_type; test("^(model_call_|model_action_|tool_|task_run_model_|task_run_tool_|file_change_recorded$|loop_(paused|resumed|cancelled|completed|failed)$)") | not)
    and ([$log[] | select(.event_type | test("^(interrupt_|human_takeover_requested$|user_command_)"))] as $chain
        | [$chain[].event_type] == ["interrupt_requested", "human_takeover_requested", "interrupt_applied", "user_command_applied"]
        and $chain[1].event_id == "take-preview:takeover"
        and all($chain[]; .loop_run_id == "loop-take" and .payload.command_id == "take-preview")
        and all($chain[:3][]; .payload.interrupt_id == "take-preview:interrupt")
        and $chain[0].payload.kind == "takeover" and $chain[0].payload.status == "requested"
        and $chain[2].payload.kind == "takeover" and $chain[2].payload.status == "applied"
        and $chain[3].payload.command_kind == "takeover")
' >/dev/null || fail 'unexpected takeover lifecycle or projection'
status=0
cli recovery report "$import_config" >"$tmp/takeover-report" || status=$?
[[ $status == 2 ]] || fail 'expected manual review after takeover'
jq -e '
    .mode == "diagnostic_only" and .review_required == true and .sources.state == "matches"
    and .execution_resumed == false and .resume_authorized == false
    and (.loops | length == 1) and .loops[0].status == "paused" and .loops[0].manual_takeover == true
    and (.commands | length == 1) and .commands[0].kind == "takeover" and .commands[0].status == "applied"
' "$tmp/takeover-report" >/dev/null || fail 'takeover did not survive cold start'
diff -qr -- "$tmp/takeover-before-replay" "$import_runtime" || fail 'takeover replay or inspection changed runtime'
cli model-call coverage "$import_config" | jq -e '
    type == "object" and length == 9 and all(.[]; . == 0)
' >/dev/null || fail 'unexpected takeover call evidence'
for ledger in model-calls.jsonl model-calls.failures.jsonl tool-calls.jsonl; do
    [[ ! -s $import_runtime/.steerbox/$ledger ]] || fail "unexpected takeover evidence in $ledger"
done
diff -qr -- "$tmp/original" "$tmp/workspace" || fail 'takeover changed workspace'
printf 'takeover_before_send=applied status=paused manual_takeover=true recorded_calls=0 tool_calls=0 workspace=unchanged\n'

cli init "$draft_project" --template "$tmp/draft-template.json"
validation=$(cli config validate "$draft_config")
[[ $validation == "valid project=$draft_project data_root=$draft_runtime model_profiles=2" ]] || fail 'invalid draft configuration'
digest=$(sha256sum "$tmp/workspace/README.md")
draft_args=(loop provider-markdown "$draft_config" "$draft_project" goal-preview loop-preview task-preview
    relay-chat "Add a heading" "The synthetic README.md is empty."
    --workspace "$tmp/workspace" --path README.md --authorize-markdown once
    --authorize-source-sha256 "${digest%% *}" --draft-correction-model relay-draft)
cp -a -- "$draft_runtime" "$tmp/draft-before"
result=$(cli loop preflight-markdown "$draft_config" "$draft_project" goal-preview loop-preview task-preview \
    relay-chat "Add a heading" "The synthetic README.md is empty." \
    --workspace "$tmp/workspace" --path README.md --check-draft-model relay-draft)
[[ $result == 'preflight=passed scope=markdown execution=disabled credentials=not_checked transport=not_checked history=not_checked draft_model=checked' ]] || fail 'unexpected draft preflight'
diff -qr -- "$tmp/draft-before" "$draft_runtime" || fail 'draft preflight changed runtime'
diff -qr -- "$tmp/original" "$tmp/workspace" || fail 'draft preflight changed workspace'
printf '%s\n' "$result"
status=0
cli "${draft_args[@]}" >"$tmp/out" 2>"$tmp/err" || status=$?
[[ $status == 1 && ! -s $tmp/out ]] || fail 'expected rejection without draft correction authorization'
grep -Fxq 'steerbox: invalid provider-markdown arguments' "$tmp/err" || fail 'wrong draft argument error'
diff -qr -- "$tmp/draft-before" "$draft_runtime" || fail 'invalid draft arguments changed runtime'
diff -qr -- "$tmp/original" "$tmp/workspace" || fail 'invalid draft arguments changed workspace'
printf 'draft_correction_unauthorized=rejected exit=1 content=unchanged\n'

cancel=$(jq -c --arg project "$draft_project" '.project_id = $project | .requested_at = (now | todateiso8601)' <<<"$cancel")
cli command submit "$draft_config" "$cancel" | check_command pending
status=0
cli "${draft_args[@]}" --authorize-draft-correction once >"$tmp/out" 2>"$tmp/err" || status=$?
[[ $status == 1 ]] || fail 'unexpected exit status for cancelled draft correction'
grep -Fq 'cause=cancelled close_failed=false projection_failed=false' "$tmp/err" || fail 'wrong draft cancellation cause'
cli command show "$draft_config" cancel-preview | check_command applied
cli execution show "$draft_config" loop-preview | jq -e '
    .execution.loop_run_id == "loop-preview" and .execution.task_run_id == "task-preview"
    and .execution.status == "cancelled"
    and ([.events[].event_type] | index("loop_cancelled") != null and index("user_command_applied") != null
        and all(. != "model_call_started" and . != "model_action_started" and . != "file_change_recorded"
            and . != "markdown_draft_attempt_switched" and . != "loop_completed"))
' >/dev/null || fail 'unexpected draft cancellation lifecycle'
cli model-call coverage "$draft_config" | jq -e '
    type == "object" and length == 9 and all(.[]; . == 0)
' >/dev/null || fail 'unexpected draft call evidence'
cli model-call coverage "$draft_config" --by-task | jq -e '. == []' >/dev/null || fail 'unexpected draft task coverage'
cli model-call usage "$draft_config" --by-task | jq -e '. == []' >/dev/null || fail 'unexpected draft usage'
diff -qr -- "$tmp/original" "$tmp/workspace" || fail 'cancelled draft correction changed workspace'
printf 'cross_protocol_draft_cancel_before_send=applied recorded_calls=0 workspace=unchanged\n'

# A disabled resolver fails inside the model attempt, unlike pre-send cancellation.
status=0
cli loop provider-markdown "$config" "$project" goal-disabled loop-disabled task-disabled \
    relay-chat "Add a heading" "The synthetic README.md is empty." \
    --workspace "$tmp/workspace" --path README.md --authorize-markdown once \
    >"$tmp/out" 2>"$tmp/err" || status=$?
[[ $status == 1 ]] || fail 'unexpected exit status with credentials disabled'
grep -Fxq 'steerbox: provider-markdown execution failed; audit or workspace may have changed; no automatic rollback' "$tmp/err" || fail 'wrong failure summary'
if grep -Fq 'decision=' "$tmp/out"; then
    fail 'unexpected decision with credentials disabled'
fi
cli execution show "$config" loop-disabled | jq -e '
    .execution.loop_run_id == "loop-disabled" and .execution.task_run_id == "task-disabled"
    and .execution.status == "failed"
    and ([.events[].event_type] | index("loop_failed") != null
        and index("model_call_failed") != null
        and all(. != "model_action_started" and . != "file_change_recorded" and . != "loop_completed"))
' >/dev/null || fail 'unexpected failure lifecycle'
jq -es '
    length == 1 and .[0].task_run_id == "task-disabled"
    and .[0].failure_class == "authentication"
' "$runtime/.steerbox/model-calls.failures.jsonl" >/dev/null || fail 'wrong failure classification'
cli model-call failures "$config" --by-task | jq -e '
    length == 1 and .[0].task_run_id == "task-disabled"
    and .[0].failure_class == "authentication" and .[0].count == 1
' >/dev/null || fail 'wrong task failure report'
coverage=$(cli model-call coverage "$config") || fail 'failed to read call coverage'
jq -e '
    .resolved_started_calls == 1 and .matched_failure_calls == 1
    and (del(.resolved_started_calls, .matched_failure_calls) | length == 7 and all(.[]; . == 0))
' <<<"$coverage" >/dev/null || fail 'unmatched failed attempt'
cli model-call coverage "$config" --by-task | jq -e --argjson total "$coverage" '
    . == [{task_run_id: "task-disabled", coverage: $total}]
' >/dev/null || fail 'unexpected task coverage after authentication failure'
cli model-call usage "$config" --by-task | jq -e '
    length == 1 and .[0].task_run_id == "task-disabled"
    and .[0].usage.failed_calls == 1 and .[0].usage.successful_calls == 0
    and .[0].usage.cache_measured_calls == 0
    and (.[0].usage | has("estimated_usd") and .estimated_usd == null)
' >/dev/null || fail 'unexpected failure usage'
diff -qr -- "$tmp/original" "$tmp/workspace" || fail 'failed execution changed workspace'

# dev markdown edits the runtime itself, so snapshot the whole isolated project.
dev_runtime=$(mktemp -d /temp/steerbox/install-dev-XXXXXXXX)
dev_project=${dev_runtime##*/}
cli runtime init "$dev_project"
printf 'old' >"$dev_runtime/README.md"
cp -a -- "$dev_runtime" "$tmp/dev-before"
dev_args=(dev markdown "$dev_runtime/config.json" "$dev_project" goal-dev loop-dev task-dev step-dev
    README.md old new approved)
status=0
cli "${dev_args[@]}" --dry-run >"$tmp/out" 2>"$tmp/err" || status=$?
[[ $status == 1 && ! -s $tmp/out && -s $tmp/err ]] || fail 'dev markdown did not reject trailing --dry-run'
grep -Fxq 'steerbox: unexpected dev markdown argument' "$tmp/err" || fail 'wrong dev markdown argument error'
diff -qr -- "$tmp/dev-before" "$dev_runtime" || fail 'rejected dev markdown changed runtime'

cli "${dev_args[@]}"
printf 'new' | cmp -s - "$dev_runtime/README.md" || fail 'dev markdown wrote unexpected content'
jq -e '
    .loop_run_id == "loop-dev" and .task_run_id == "task-dev"
    and .final_status == "completed" and .verification_status == "passed"
    and .file_changes == ["README.md"]
' "$dev_runtime/.steerbox/runs/loop-dev/summary.json" >/dev/null || fail 'unexpected dev markdown summary'
jq -e --slurpfile events "$dev_runtime/.steerbox/events.jsonl" \
    --slurpfile state "$dev_runtime/.steerbox/state.json" \
    --slurpfile traces "$dev_runtime/.steerbox/traces.jsonl" \
    --arg project "$dev_project" '
    . as $summary
    | [$events[] | select(.loop_run_id == "loop-dev")] as $run_events
    | [$run_events[] | select(.event_type == "goal_created")] as $goal_events
    | [$run_events[] | select(.event_type == "verification_completed")] as $verification_events
    | [$traces[] | select(.loop_run_id == "loop-dev" or .trace_id == "goal-dev:created")] as $run_traces
    | ($summary | keys | sort) == [
        "checkpoint_ids", "event_count", "event_ids", "file_changes", "final_status",
        "generated_at", "goal_id", "loop_run_id", "project_id", "schema_version",
        "side_effect_ids", "step_ids", "task_run_id", "trace_ids",
        "verification_event_ids", "verification_status"
      ]
      and $summary.schema_version == 1
      and $summary.project_id == $project
      and $summary.goal_id == "goal-dev" and $summary.loop_run_id == "loop-dev"
      and $summary.task_run_id == "task-dev" and $summary.step_ids == ["step-dev"]
      and $summary.final_status == "completed" and $summary.verification_status == "passed"
      and $summary.file_changes == ["README.md"]
      and $summary.checkpoint_ids == ["step-dev:checkpoint:before-write"]
      and $summary.side_effect_ids == ["step-dev:side-effect"]
      and $summary.event_count == 9 and ($run_events | length) == 9
      and ($run_events | map(.event_type)) == [
        "goal_created", "loop_started", "step_started", "policy_decision",
        "checkpoint_created", "file_change_recorded", "verification_completed",
        "step_completed", "loop_completed"
      ]
      and ($run_events | map(.sequence_no) == [1,2,3,4,5,6,7,8,9])
      and ($run_events | map(.event_id)) == $summary.event_ids
      and ($goal_events | length) == 1
      and $goal_events[0].project_id == $summary.project_id
      and $goal_events[0].goal_id == $summary.goal_id
      and $goal_events[0].sequence_no < ($run_events[] | select(.event_type == "loop_started") | .sequence_no)
      and $goal_events[0].payload.goal.goal_id == $summary.goal_id
      and $goal_events[0].payload.goal.project_id == $summary.project_id
      and $goal_events[0].payload.goal.objective == "update a Markdown document and verify links"
      and $goal_events[0].payload.goal.scope == ["."]
      and $goal_events[0].payload.goal.out_of_scope == [".steerbox"]
      and $goal_events[0].payload.goal.success_criteria == ["markdown_link_check"]
      and $goal_events[0].payload.goal.verification_plan == ["markdown_link_check"]
      and $goal_events[0].payload.goal.allowed_tools == ["write_file"]
      and $goal_events[0].payload.goal.human_steering_mode == "human_steerable_loop"
      and $state[0].goals["goal-dev"] == $goal_events[0].payload.goal
      and $state[0].loops["loop-dev"].loop_run_id == "loop-dev"
      and $state[0].loops["loop-dev"].goal_id == "goal-dev"
      and $state[0].loops["loop-dev"].task_run_id == "task-dev"
      and $state[0].loops["loop-dev"].status == "completed"
      and $state[0].loops["loop-dev"].last_sequence_no == $run_events[-1].sequence_no
      and ($verification_events | length) == 1
      and ($verification_events | map(.event_id)) == $summary.verification_event_ids
      and $summary.verification_event_ids == ["README.md:verification_completed"]
      and $verification_events[0].payload.check_type == "markdown_links"
      and $verification_events[0].payload.status == "passed"
      and $run_events[-1].event_type == "loop_completed"
      and $run_events[-1].payload.verification_sequence == $verification_events[0].sequence_no
      and ($run_traces | length) == 2
      and ($run_traces | map(.trace_id)) == $summary.trace_ids
      and any($run_traces[]; .trace_id == "goal-dev:created" and .kind == "goal"
        and .goal_id == "goal-dev" and .loop_run_id == "loop-dev" and .step_id == null
        and .summary == "Goal created: update a Markdown document and verify links")
      and any($run_traces[]; .trace_id == "step-dev:verification" and .kind == "verification"
        and .goal_id == "goal-dev" and .loop_run_id == "loop-dev" and .step_id == "step-dev"
        and .summary == "markdown links passed")
' "$dev_runtime/.steerbox/runs/loop-dev/summary.json" >/dev/null || fail 'unexpected dev markdown audit records'
printf 'dev_markdown_dry_run=rejected runtime=unchanged dev_markdown=completed verification=passed\n'

apply_source() {
    cli dev apply-source "$dev_runtime/config.json" "$1" "$tmp/preview" src/value.rs \
        "$source_before" --approve-once "$2" <"$tmp/source-patch.json"
}
check_source_reverification() {
    local receipt=$1 key=$2 workspace=$3 status=0
    shift 3
    local snapshot="$tmp/verify-$key" target="$workspace/src/value.rs"
    local args=(dev verify-source "$dev_runtime/config.json" "$key" "$workspace" "$@")
    cp -a -- "$workspace" "$snapshot"
    cp -a -- "$dev_runtime" "$snapshot-runtime"
    cli "${args[@]}" </dev/null >"$tmp/out" || fail "source verification failed: $key"
    jq -es --slurpfile applied "$receipt" '
        length == 1 and (.[0] | .status == "verified" and .bytes_verified == true
            and .tests_run == false
            and .source_binding == "unbound_manual" and (has("proposal_source") | not)
            and .source_binding == $applied[0].source_binding
            and .verification_event_id == $applied[0].verification_event_id
            and .verification_sequence == $applied[0].verification_sequence)
    ' "$tmp/out" >/dev/null || fail "source verification receipt mismatch: $key"
    diff -qr -- "$snapshot" "$workspace" || fail "source verification changed workspace: $key"
    diff -qr -- "$snapshot-runtime" "$dev_runtime" || fail "source verification changed runtime: $key"

    # Keep the workspace identity and verification arguments; change only the target bytes.
    cp -- "$tmp/preview-before/src/value.rs" "$target"
    cli "${args[@]}" </dev/null >"$tmp/out" 2>"$tmp/err" || status=$?
    [[ $status == 1 && ! -s $tmp/out ]] || fail "expected changed target rejection: $key"
    [[ $(head -n 1 "$tmp/err") == 'steerbox: source publication could not be verified' ]] ||
        fail "unexpected source verification error: $key"
    cmp -s -- "$tmp/preview-before/src/value.rs" "$target" || fail "verification rewrote target: $key"
    cp -- "$snapshot/src/value.rs" "$target"
    diff -qr -- "$snapshot" "$workspace" || fail "rejected verification changed workspace: $key"
    diff -qr -- "$snapshot-runtime" "$dev_runtime" || fail "source verification changed runtime: $key"
}
reject_source() {
    local status=0 snapshot="$tmp/dev-before-$1"
    cp -a -- "$dev_runtime" "$snapshot"
    apply_source "$1" "$2" >"$tmp/out" 2>"$tmp/err" || status=$?
    [[ $status == 1 && ! -s $tmp/out ]] || fail "expected source rejection: $1"
    [[ $(head -n 1 "$tmp/err") == "steerbox: $3" ]] || fail "wrong source rejection error: $1"
    diff -qr -- "$snapshot" "$dev_runtime" || fail "source rejection changed runtime: $1"
    diff -qr -- "$tmp/preview-before" "$tmp/preview" || fail "source rejection changed workspace: $1"
}
reject_source wrong-approval "$source_before" 'source patch or approved version does not match'
apply_source install-source "$source_after" >"$tmp/applied.json"
jq -es --arg before "$source_before" --arg after "$source_after" \
    --slurpfile events "$dev_runtime/.steerbox/events.jsonl" '
    ($events | map(select(.loop_run_id == "loop-install-source"))) as $run
    | ($run | map(select(.event_type == "source_patch_authorized"))) as $auth
    | ($run | map(select(.event_type == "source_bytes_verified"))) as $verified
    | .[0].verification_result as $result
    | length == 1 and (.[0] | .status == "applied" and .written == true
        and .bytes_verified == true and .tests_run == false
        and .before_sha256 == $before and .after_sha256 == $after
        and .loop_run_id == "loop-install-source" and .task_run_id == "task-install-source")
    and ($auth | length == 1) and ($verified | length == 1)
    and (.[0].verification_event_id | type == "string" and length > 0)
    and (.[0].verification_sequence | type == "number" and . > 0 and floor == .)
    and .[0].verification_event_id == $verified[0].event_id
    and .[0].verification_sequence == $verified[0].sequence_no
    and $auth[0].sequence_no < $verified[0].sequence_no
    and $auth[0].task_run_id == $verified[0].task_run_id
    and $auth[0].attempt_id == $verified[0].attempt_id
    and $auth[0].payload.verification_required == "source_readback_v1"
    and $auth[0].payload.after_sha256 == $after
    and ($verified[0] | .task_run_id == "task-install-source"
        and .attempt_id == "loop-install-source:attempt:1"
        and .payload.after_sha256 == $after and .payload.tests_run == false
        and .payload.verification_result == $result)
    and ($result | .verification_id == "loop-install-source:step-1:source_bytes"
        and .task_id == "task-install-source" and .task_run_id == "task-install-source"
        and .attempt_id == "loop-install-source:attempt:1"
        and .artifact_refs == [$after] and .check_type == "source_bytes"
        and .command_or_evaluator_ref == "source_readback_v1" and .status == "passed"
        and (.started_at | type == "string") and (.finished_at | type == "string")
        and (has("exit_code") or has("output_summary") or has("failure_category") | not))
' "$tmp/applied.json" >/dev/null 2>&1 || fail 'unexpected source publication result'
printf 'fn value() -> i32 { 2 }\n' | cmp -s - "$tmp/preview/src/value.rs" || fail 'unexpected published source bytes'
check_source_reverification "$tmp/applied.json" install-source "$tmp/preview"
# Restore only the fixture bytes so a stale source digest cannot mask run-key reuse.
cp -- "$tmp/preview-before/src/value.rs" "$tmp/preview/src/value.rs"
reject_source install-source "$source_after" 'source patch history unavailable or run key already used'
printf 'source_apply=passed wrong_approval=rejected replay=rejected bytes_verified=true tests_run=false\n'

set_workspace="$tmp/review-set-before"
set_config="$dev_runtime/config.json"
set_key=install-source-set
set_versions=(--source src/other.rs "sha256:${other_digest%% *}" --source src/value.rs "$source_before")
cp -a -- "$set_workspace" "$tmp/source-set-expected"
cp -a -- "$dev_runtime" "$tmp/dev-before-source-set"
cli dev review-source-set "$set_workspace" --bind-approval "$set_config" "$set_key" \
    --unbound-manual "${set_versions[@]}" <"$tmp/source-response.json" >"$tmp/bound-source-set.json" 2>"$tmp/err"
[[ ! -s $tmp/err ]] || fail 'unexpected bound source set review diagnostics'
set_approval=$(jq -ers --slurpfile proposal "$tmp/proposal-set.json" '
    select(length == 1) | .[0] | select(del(.approval_sha256) == $proposal[0]) | .approval_sha256
' "$tmp/bound-source-set.json") || fail 'unexpected bound source set proposal'
[[ $set_approval =~ ^sha256:[0-9a-f]{64}$ ]] || fail 'invalid source set approval digest'
diff -qr -- "$tmp/source-set-expected" "$set_workspace" || fail 'bound source set review changed workspace'
diff -qr -- "$tmp/dev-before-source-set" "$dev_runtime" || fail 'bound source set review changed runtime'

apply_source_set() {
    cli dev apply-source-set "$set_config" "$1" "$set_workspace" --approve-once "$set_approval" \
        --unbound-manual "${set_versions[@]}" <"$tmp/source-response.json"
}
status=0
apply_source_set "$set_key-other" >"$tmp/out" 2>"$tmp/err" || status=$?
[[ $status == 1 && ! -s $tmp/out ]] || fail 'source set approval accepted a different run key'
[[ $(head -n 1 "$tmp/err") == 'steerbox: source patch or approved version does not match' ]] \
    || fail 'wrong source set rejection reason'
diff -qr -- "$tmp/source-set-expected" "$set_workspace" || fail 'source set rejection changed workspace'
diff -qr -- "$tmp/dev-before-source-set" "$dev_runtime" || fail 'source set rejection changed runtime'

apply_source_set "$set_key" >"$tmp/applied-source-set.json"
jq -es --arg approval "$set_approval" --arg before "$source_before" --arg after "$source_after" \
    --slurpfile events "$dev_runtime/.steerbox/events.jsonl" \
    --arg key "$set_key" '
    def unbound_manual: .source_binding == "unbound_manual" and (has("proposal_source") | not);
    ($events | map(select(.loop_run_id == ("loop-" + $key)))) as $run
    | ($run | map(select(.event_type == "source_patch_authorized"))) as $auth
    | ($run | map(select(.event_type == "source_bytes_verified"))) as $verified
    | length == 1 and ($verified | length == 1) and ($auth | length == 1)
    and (.[0] | unbound_manual)
    and ($auth[0].payload | unbound_manual and .approval_sha256 == $approval)
    and ($verified[0].payload | unbound_manual)
    and (.[0].verification_event_id | type == "string" and length > 0)
    and (.[0].verification_sequence | type == "number" and . > 0 and floor == .)
    and .[0].verification_event_id == $verified[0].event_id
    and .[0].verification_sequence == $verified[0].sequence_no
    and .[0].verification_result == $verified[0].payload.verification_result
    and (.[0] | .status == "applied" and .written == true
        and .bytes_verified == true and .tests_run == false and .approval_sha256 == $approval
        and .before_sha256 == $before and .after_sha256 == $after
        and .loop_run_id == ("loop-" + $key) and .task_run_id == ("task-" + $key))
' "$tmp/applied-source-set.json" >/dev/null || fail 'unexpected source set publication result'
printf 'fn value() -> i32 { 2 }\n' >"$tmp/source-set-expected/src/value.rs"
diff -qr -- "$tmp/source-set-expected" "$set_workspace" || fail 'unexpected source set publication bytes'
check_source_reverification "$tmp/applied-source-set.json" "$set_key" "$set_workspace" "${set_versions[@]}"
printf 'source_apply_set=passed wrong_run_key=rejected bytes_verified=true tests_run=false\n'

if [[ $calibrate == true ]]; then
    env -i PATH=/usr/bin:/bin bash "$repo/scripts/test_empty_sum_results.sh"
    env -i PATH=/usr/bin:/bin bash "$repo/scripts/test_empty_sum_publication.sh"
    env -i PATH=/usr/bin:/bin bash "$repo/scripts/test_empty_sum_oracle.sh"
    sum_log="$tmp/empty-sum.out"
    env -i PATH=/usr/bin:/bin bash "$repo/scripts/verify_empty_sum.sh" "$binary" "${@:2}" | tee "$sum_log"
    sum_manifest="$tmp/empty-sum-deliveries.jsonl"
    awk '/^\{/ {print}' "$sum_log" >"$sum_manifest"
    for label in original comment fixed; do
        report=$(awk -v target="case=$label" '$1 == target {
            for (i=2; i<=NF; i++) if ($i ~ /^report=/) print substr($i, 8)
        }' "$sum_log")
        [[ $report =~ ^[a-f0-9]{64}$ ]] || fail 'missing or duplicate sum report'
        evidence="$tmp/$label.evidence"
        awk -v prefix="evidence=$label " 'index($0,prefix)==1 {print substr($0,length(prefix)+1)}' "$sum_log" >"$evidence"
        actual=$(sha256sum <"$evidence")
        [[ ${actual%% *} == "$report" ]] || fail 'sum evidence digest mismatch'
        grep -q "^empty_sum_external_v1 case=$label " "$evidence" || fail 'sum evidence label mismatch'
        tail -n 5 "$evidence" >"$tmp/$label.rows"
        expected=defect
        outcome=failed
        if [[ $label == fixed ]]; then
            expected=fixed
            outcome=accepted
        fi
        bash "$repo/scripts/check_empty_sum_oracle.sh" --suite "$expected" "$tmp/$label.rows" ||
            fail 'sum external result mismatch'
        if [[ $label == original ]]; then
            baseline_report=$report
            continue
        fi
        if [[ $label == fixed ]]; then fixed_report=$report; fi
        jq -es --arg run "task-$label" --arg ref "sha256:$report" --arg outcome "$outcome" '
            length == 2 and ([.[] | select(.task_run_ids[-1] == $run) | [.evidence_ref,.outcome]] == [[$ref,$outcome]])
        ' "$sum_manifest" >/dev/null || fail 'sum delivery does not match test report'
    done
    # Pair only the original failure and the published repair, never the
    # comment control. Pair metadata is separate from the delivery manifest.
    fixed_suite=$(sha256sum <"$tmp/fixed.rows")
    awk '/^empty_sum_pair=/ {print substr($0, length("empty_sum_pair=")+1)}' "$sum_log" |
        jq -es --rawfile before "$tmp/original.evidence" --rawfile after "$tmp/fixed.evidence" \
            --arg baseline "$baseline_report" --arg fixed "$fixed_report" --arg suite "sha256:${fixed_suite%% *}" '
            def digest: type == "string" and test("^sha256:[0-9a-f]{64}\\z");
            def hex: type == "string" and test("^[0-9a-f]{64}\\z");
            def fields: split(" ") | map(split("=") | select(length == 2) | {(.[0]): .[1]}) | add;
            def header($case):
                startswith("empty_sum_external_v1 case=" + $case + " ")
                and (split(" ") | length == 10)
                and (fields | .case == $case and (.project | type == "string" and length > 0)
                    and (.workspace | digest) and all(.source,.interface,.checks,.probe,.oracle,.results; hex));
            ($before | split("\n")) as $a | ($after | split("\n")) as $b
            | ($a[0] | fields) as $old | ($b[0] | fields) as $new
            | ($b[2] | fromjson) as $pub
            | length == 1 and ($a | length == 8) and ($b | length == 9)
            and ($a[0] | header("original")) and ($b[0] | header("fixed"))
            and ($old | del(.case,.source)) == ($new | del(.case,.source)) and $old.source != $new.source
            and ($a[1] | fields | .test_exit == "101") and ($b[1] | fields | .test_exit == "0")
            and $pub[:3] == ["loop-fixed","task-fixed","loop-fixed:attempt:1"]
            and ($pub[3] | type == "string" and length > 0)
            and ($pub[4] | type == "number" and . > 0 and . == floor)
            and $pub[5:] == [$old.workspace,"src/totals.rs","sha256:" + $old.source,"sha256:" + $new.source]
            and (.[0] | .fixture == "empty-sum-v1" and .project == $old.project and .workspace == $old.workspace
                and .publication == $pub and .baseline_external == $baseline and .fixed_external == $fixed
                and .test_exit == 0 and .suite == $suite and (.transcript | digest)
                and (.built | digest) and (.tested | digest) and .built != .tested)
        ' >/dev/null || fail 'empty-sum baseline and independent retest do not match'
    printf 'empty_sum_pair_verified=passed baseline=external retest=product input=synthetic\n'
    sum_test=reconcile::bills::installed_empty_sum_delivery_cost
    sum_test_log="$tmp/installed-sum-delivery.out"
    isolated_cargo test --offline --locked --jobs 2 --manifest-path "$repo/Cargo.toml" --test task_usage_cli \
        -- --exact "$sum_test" --nocapture --test-threads=1 --color never --format pretty | tee "$sum_test_log"
    grep -Fxq 'running 1 test' "$sum_test_log" || fail 'expected exactly one sum delivery test'
    grep -Fq "test $sum_test ..." "$sum_test_log" || fail 'missing installed sum delivery test'
    grep -Fq 'test result: ok. 1 passed; 0 failed; 0 ignored;' "$sum_test_log" || fail 'sum delivery test did not pass'
    [[ $(grep -Fo 'installed_sum_delivery=passed billing=synthetic' "$sum_test_log" | wc -l) -eq 1 ]] ||
        fail 'expected exactly one installed sum delivery check'
    unset sum_manifest
fi

if [[ $model_source == true ]]; then
    source_test=model_fixed_and_comment_run_isolated_build_and_test_once
    source_log="$tmp/installed-model-source.out"
    isolated_cargo test --offline --locked --jobs 2 --manifest-path "$repo/Cargo.toml" --test empty_sum_model_source_cli \
        -- --exact "$source_test" --nocapture --test-threads=1 --color never --format pretty | tee "$source_log"
    grep -Fxq 'running 1 test' "$source_log" || fail 'expected one model source test'
    grep -Fq "test $source_test ..." "$source_log" || fail 'missing model source test'
    grep -Fq 'test result: ok. 1 passed; 0 failed; 0 ignored;' "$source_log" || fail 'model source test did not pass'
    for verdict in passed failed; do
        [[ $(grep -Fo "installed_model_source=verified proposal=synthetic verdict=$verdict" "$source_log" | wc -l) -eq 1 ]] ||
            fail 'missing or duplicate installed model source verdict'
    done
fi

# The test process drives loopback HTTP; the installed binary independently queries the evidence.
command -v git >/dev/null || fail 'git required for installed Markdown verification'
[[ $binary == /* && -x $binary ]] || fail 'expected an absolute installed binary path'
check_installed_markdown() {
    local test_name="provider_markdown_cli::tests::http_tests::$1" marker=$2 expected=$3
    local log="$tmp/$marker.out"
    isolated_cargo test --offline --locked --jobs 2 --manifest-path "$repo/Cargo.toml" --bin steerbox \
        -- --exact "$test_name" --nocapture --test-threads=1 --color never --format pretty | tee "$log"
    # Neither a zero-match filter nor a skipped installed-binary hook is a pass.
    grep -Fxq 'running 1 test' "$log" || fail "expected exactly one test for $marker"
    grep -Fq "test $test_name ..." "$log" || fail "missing test for $marker"
    grep -Fq 'test result: ok. 1 passed; 0 failed; 0 ignored;' "$log" || fail "$marker test did not pass"
    [[ $(grep -Fo "$marker=passed" "$log" | wc -l) -eq $expected ]] || \
        fail "expected exactly $expected checks for $marker"
}
check_installed_markdown cross_protocol_draft_correction_writes_once_and_preserves_attempts \
    installed_draft_delivery 6
check_installed_markdown real_http_cancel_during_first_request_preserves_usage_and_prevents_edit \
    installed_inflight_cancel 3
check_installed_markdown real_http_failed_markdown_verification_preserves_edit_without_retry_or_false_success \
    installed_post_write_failure 3
# Append HTTP runs in the test; each marker requires an independent installed CLI evidence check.
check_installed_markdown real_http_markdown_append_only_three_protocols_preserve_private_source \
    installed_append_success 3
check_installed_markdown real_http_markdown_append_only_broken_links_fail_after_write_without_retry \
    installed_append_failure 3
check_installed_markdown real_http_partial_expected_is_audited_without_edit_or_draft_retry \
    installed_partial_refusal_redaction 3
# Companion controller regression from the same source, not a binary invocation.
route_test=high_risk_route_requires_approval_without_invoking_adapter
route_log="$tmp/installed-route-approval.out"
isolated_cargo test --offline --locked --jobs 2 --manifest-path "$repo/Cargo.toml" --test loop_model_routing \
    -- --exact "$route_test" --nocapture --test-threads=1 --color never --format pretty | tee "$route_log"
grep -Fxq 'running 1 test' "$route_log" || fail 'expected exactly one route approval test'
grep -Fq "test $route_test ..." "$route_log" || fail 'missing route approval test'
grep -Fq 'test result: ok. 1 passed; 0 failed; 0 ignored;' "$route_log" || fail 'route approval test did not pass'

if [[ $mode == --release-package ]]; then
    printf 'release_package=passed sha=%s package_sha256=%s binary_sha256=%s template_sha256=%s published=false\n' \
        "$sha" "${package_hash%% *}" "${binary_hash%% *}" "${template_hash%% *}"
fi
printf 'credentials_disabled=failed recorded_failures=1 workspace=unchanged\nlocal_install=passed\n'
