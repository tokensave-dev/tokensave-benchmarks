#!/usr/bin/env bash
# Builds the FTS comparison corpora listed in ../corpora.tsv.
#
#   [TOKENSAVE_BIN=/path/to/tokensave-bench] scripts/prepare-fts-corpora.sh <cache-dir>
#
# Clones each repository at its pinned ref into <cache-dir>, verifies the exact
# pinned commit SHA, indexes it in an isolated HOME (telemetry/updates off), and
# exports FTS-relevant rows to target/corpora/<name>.jsonl.
set -euo pipefail

cache=${1:?usage: prepare-fts-corpora.sh <cache-dir>}
crate=$(cd "$(dirname "$0")/.." && pwd)
out="$crate/target/corpora"
iso_home="$cache/.isolated-home"
mkdir -p "$cache" "$out" "$iso_home/.tokensave" "$iso_home/xdg-config" "$iso_home/xdg-cache" "$iso_home/xdg-data"

TOKENSAVE_BIN="${TOKENSAVE_BIN:-tokensave}"
export HOME="$iso_home"
export USERPROFILE="$iso_home"
export XDG_CONFIG_HOME="$iso_home/xdg-config"
export XDG_CACHE_HOME="$iso_home/xdg-cache"
export XDG_DATA_HOME="$iso_home/xdg-data"
export TOKENSAVE_UPDATE_CHECK="off"
export TOKENSAVE_TELEMETRY="off"
export DO_NOT_TRACK="1"
export TOKENSAVE_SKIP_AGENT_MAINTENANCE="1"
export TOKENSAVE_AUTO_INIT="0"
export TOKENSAVE_CPU_USAGE="${TOKENSAVE_CPU_USAGE:-balanced}"
printf 'upload_enabled = false\ncpu_usage = "%s"\n' "$TOKENSAVE_CPU_USAGE" > "$iso_home/.tokensave/config.toml"

version=$("$TOKENSAVE_BIN" --version | awk '{print $2}')
[ "$version" = "7.15.0" ] || echo "note: using $TOKENSAVE_BIN $version (historical reference hashes used 7.15.0)" >&2

(cd "$crate" && cargo build --release --bin fts_compare)
bin="$crate/target/release/fts_compare"

grep -v '^#' "$crate/corpora.tsv" | while IFS=$'\t' read -r name _lang _size source ref commit sha; do
    dir="$cache/$name"
    if [ ! -d "$dir/.tokensave" ]; then
        rm -rf "$dir"
        if [ "$name" = tokensave ]; then
            git -c advice.detachedHead=false clone -q https://github.com/tokensave-dev/tokensave-cli.git "$dir"
            git -C "$dir" checkout -q "$commit"
            rm -rf "$dir/vendor" "$dir/codegraph"
        else
            git -c advice.detachedHead=false clone -q --depth 1 --branch "$ref" "$source" "$dir"
            [ "$(git -C "$dir" rev-parse HEAD)" = "$commit" ] || { echo "$name: $ref is not $commit" >&2; exit 1; }
        fi
        "$TOKENSAVE_BIN" init --no-git-hook --cpu-usage "$TOKENSAVE_CPU_USAGE" "$dir" < /dev/null > "$cache/$name.init.log" 2>&1
    fi
    "$bin" export "$dir/.tokensave/tokensave.db" "$out/$name.jsonl"
    got=$(sha256sum "$out/$name.jsonl" | awk '{print $1}')
    if [ "$got" = "$sha" ]; then echo "$name: sha256 matches"; else echo "$name: sha256 differs ($got)"; fi
done
