#!/usr/bin/env bash
set -euo pipefail
umask 077

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
tmp=$(mktemp -d /tmp/steerbox-install-XXXXXXXX)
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

fail() {
    printf 'verify_local_install: %s\n' "$1" >&2
    exit 1
}

# Share only cached dependencies, not the user's Cargo config or credentials.
mkdir "$tmp/home" "$tmp/cargo" "$tmp/workspace"
cache=${CARGO_HOME:-$HOME/.cargo}
ln -s -- "$(cd "$cache/registry" && pwd -P)" "$tmp/cargo/registry"
cd "$tmp"
env -i PATH="$PATH" HOME="$tmp/home" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" \
    CARGO_HOME="$tmp/cargo" CARGO_TARGET_DIR="$tmp/target" \
    cargo install --offline --locked --debug --path "$repo" --root "$tmp/install" --bin steerbox

cli() {
    env -i HOME="$tmp/home" "$tmp/install/bin/steerbox" "$@"
}

# The CLI requires the runtime to be a direct child of /temp/steerbox.
mkdir -p /temp/steerbox
runtime=$(mktemp -d /temp/steerbox/install-check-XXXXXXXX)
project=${runtime##*/}
config="$runtime/config.json"
template="$repo/examples/relay-profile.json"
touch "$tmp/workspace/README.md"

status=0
cli runtime init "$project" --template "$template" >"$tmp/out" 2>"$tmp/err" || status=$?
[[ $status == 1 && ! -s $tmp/out ]] || fail 'runtime init accepted extra arguments or returned an unexpected status'
grep -Fq 'unexpected init argument' "$tmp/err" || fail 'wrong runtime init error'
[[ -z $(ls -A "$runtime") ]] || fail 'rejected runtime init wrote project files'
printf 'runtime_init_extra_args=rejected exit=1 directory=empty\n'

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
printf '%s\nlocal_install=passed\n' "$result"
