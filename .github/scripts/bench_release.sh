#!/usr/bin/env bash
set -euo pipefail
# Only compare to a stable release in the candidate's own history.
base=$(git tag --merged HEAD^ --list 'v[0-9]*' --sort=-version:refname |
  awk '/^v[0-9]+\.[0-9]+\.[0-9]+$/ && !seen++ {print}')
test -n "$base" || { echo "No previous stable ancestor" >&2; exit 1; }
git worktree add --detach "$RUNNER_TEMP/previous" "$base"
export CARGO_TARGET_DIR="$RUNNER_TEMP/release-build"
mkdir -p evidence
(
  cd "$RUNNER_TEMP/previous"
  cargo build --release --locked -p hexdb_api --bin hexdb_api
)
cp "$CARGO_TARGET_DIR/release/hexdb_api" "$RUNNER_TEMP/previous-api"
cargo build --locked --release -p hexdb_api -p hexdb_bench
cp "$CARGO_TARGET_DIR/release/hexdb_api" "$RUNNER_TEMP/candidate-api"
{
  echo "Base $base $(git rev-parse "$base^{commit}")"
  echo "Candidate $(git rev-parse HEAD)"
  rustc -Vv
  lscpu
  sha256sum "$RUNNER_TEMP/previous-api" "$RUNNER_TEMP/candidate-api"
} > evidence/environment.txt
export HEXDB_BENCH_ROUNDS="$PWD/evidence"
"$CARGO_TARGET_DIR/release/hexdb_bench" compare "$RUNNER_TEMP/previous-api" "$RUNNER_TEMP/candidate-api" 4 | tee evidence/compare.txt
test "$(find evidence -name 'round-*.json' | wc -l)" -eq 8
