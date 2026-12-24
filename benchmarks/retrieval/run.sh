#!/usr/bin/env bash
# Retrieval benchmark: context needed per question, without vs with TokenSave.
#
# Reproduces the December 6, 2026 retrieval benchmark methodology on pinned
# public repositories with verified commit SHAs, isolated HOME/XDG/registry
# directories, telemetry/updates disabled, and explicit failure reporting.
#
# Supports both the standalone `tokensave-bench` runner and the production
# `tokensave` CLI binary (pass as arg 1 or set TOKENSAVE_BIN).
#
# Usage:
#   [RUNS=5] [TOKENSAVE_CPU_USAGE=balanced] benchmarks/retrieval/run.sh <binary> <work-dir> <output-dir>
#   python3 benchmarks/retrieval/summarize.py <output-dir> [--website-out website.json]
set -euo pipefail
if [ $# -ne 3 ]; then
  echo "usage: $0 <tokensave-binary> <work-dir> <output-dir>" >&2
  exit 2
fi
BIN=$(realpath "$1")
WORK=$(realpath -m "$2")
OUT=$(realpath -m "$3")
RUNS=${RUNS:-5}

# name|clone URL|tag|expected commit SHA (pinned: change together with baseline)
# The history of tokensave-cli was rewritten after the December 6 run, which had
# commit 52f8a3c8f22a4c8df818b5244faecd5ecdb92dcd. Both commits have the same tree
# (5c06eadd097d8f4f634e477e2c3c0782eaff8500), so results stay comparable.
REPOS=(
  "tokensave|https://github.com/tokensave-dev/tokensave-cli.git|v7.19.1|8efb470c5322f76ad12100474070ed60260355c8"
  "fastapi|https://github.com/fastapi/fastapi.git|0.165.2|0124309edd2a59c8413716739e267c4f4e6e2d14"
  "ripgrep|https://github.com/BurntSushi/ripgrep.git|16.0.0|669cb4c755db20b26c3af3d923c042ae224c7496"
  "vue-core|https://github.com/vuejs/core.git|v3.5.47|4d464dc86a2861b6bc2aff36c3a5850ccb2d3f7c"
)

mkdir -p "$WORK/repos" "$OUT"
if [ -n "$(ls -A "$OUT")" ]; then
  echo "refusing to overwrite: $OUT is not empty" >&2
  exit 1
fi

export TOKENSAVE_CPU_USAGE=${TOKENSAVE_CPU_USAGE:-balanced}
unset TOKENSAVE_TOOLS TOKENSAVE_REPORT_SAVINGS TOKENSAVE_WORKERS RAYON_NUM_THREADS TOKENSAVE_DISABLE_SUBPROCESS

# Isolated environment for version probe
ISO_PROBE="$WORK/home-probe"
mkdir -p "$ISO_PROBE/.tokensave" "$ISO_PROBE/xdg-config" "$ISO_PROBE/xdg-cache" "$ISO_PROBE/xdg-data"
printf 'upload_enabled = false\ncpu_usage = "%s"\n' "$TOKENSAVE_CPU_USAGE" > "$ISO_PROBE/.tokensave/config.toml"

{
  echo "date: $(date -u +%FT%TZ)"
  echo "binary: $(HOME="$ISO_PROBE" "$BIN" --version) sha256 $(sha256sum "$BIN" | cut -d' ' -f1)"
  echo "host: $(uname -srm), $(nproc) CPUs"
  echo "runs: $RUNS"
  echo "profiles: cpu_usage=$TOKENSAVE_CPU_USAGE memory_usage=balanced (project default)"
} > "$OUT/run-info.txt"

for entry in "${REPOS[@]}"; do
  IFS='|' read -r name url ref expected_commit <<<"$entry"
  dir="$WORK/repos/$name"
  if [ ! -d "$dir/.git" ]; then
    git -c advice.detachedHead=false clone --quiet --depth 1 --branch "$ref" "$url" "$dir"
  fi
  commit=$(git -C "$dir" rev-parse HEAD)
  if [ "$commit" != "$expected_commit" ]; then
    echo "ERROR: $name at $dir has commit $commit, expected pinned commit $expected_commit ($ref)" >&2
    exit 1
  fi
  files=$(git -C "$dir" ls-files | wc -l)
  for run in $(seq 1 "$RUNS"); do
    # Fresh isolated HOME/XDG per run so global DB/caches never leak across builds.
    run_home="$WORK/home-$name-run$run"
    rm -rf "$run_home" "$dir/.tokensave"
    mkdir -p "$run_home/.tokensave" "$run_home/xdg-config" "$run_home/xdg-cache" "$run_home/xdg-data"
    printf 'upload_enabled = false\ncpu_usage = "%s"\n\n[benchmark]\nenabled = false\nauto_run = false\n' \
      "$TOKENSAVE_CPU_USAGE" > "$run_home/.tokensave/config.toml"

    export HOME="$run_home"
    export USERPROFILE="$run_home"
    export XDG_CONFIG_HOME="$run_home/xdg-config"
    export XDG_CACHE_HOME="$run_home/xdg-cache"
    export XDG_DATA_HOME="$run_home/xdg-data"
    export TOKENSAVE_UPDATE_CHECK=off
    export TOKENSAVE_SKIP_AGENT_MAINTENANCE=1
    export TOKENSAVE_AUTO_INIT=0
    export TOKENSAVE_TELEMETRY=off
    export DO_NOT_TRACK=1

    start=$(date +%s.%N)
    if ! (cd "$dir" && "$BIN" init --no-git-hook --cpu-usage "$TOKENSAVE_CPU_USAGE" >/dev/null 2>"$OUT/$name-run$run.init.err"); then
      echo "ERROR: $name run=$run init failed; see $OUT/$name-run$run.init.err" >&2
      exit 1
    fi
    init_s=$(python3 -c "import sys; print(f'{float(sys.argv[2]) - float(sys.argv[1]):.9f}')" "$start" "$(date +%s.%N)")
    if ! (cd "$dir" && "$BIN" bench --json > "$OUT/$name-run$run.json" 2>"$OUT/$name-run$run.bench.err"); then
      echo "ERROR: $name run=$run bench failed; see $OUT/$name-run$run.bench.err" >&2
      exit 1
    fi
    rm -f "$OUT/$name-run$run.init.err" "$OUT/$name-run$run.bench.err"
    echo "$name run=$run ref=$ref commit=$commit files=$files init_s=$init_s" >> "$OUT/run-info.txt"
  done
done
echo "done" >> "$OUT/run-info.txt"
