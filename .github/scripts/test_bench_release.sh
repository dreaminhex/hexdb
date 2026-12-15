#!/usr/bin/env bash
# Exercise version selection and missing-evidence rejection without compiling Rust.
set -euo pipefail
script="$PWD/.github/scripts/bench_release.sh"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
git init -q
git config user.email test@example.invalid
git config user.name test
git commit --allow-empty -qm first
git tag v3.1.9
git tag v3.1.10
git tag v3.2.0-beta
git commit --allow-empty -qm second
git tag v3.2.0
export PATH="$tmp:$PATH"
cat >cargo <<'SH'
#!/usr/bin/env bash
mkdir -p "$CARGO_TARGET_DIR/release"
touch "$CARGO_TARGET_DIR/release/hexdb_api"
cat >"$CARGO_TARGET_DIR/release/hexdb_bench" <<'BENCH'
#!/usr/bin/env bash
for i in $(seq 1 "$COUNT"); do echo '{}' > "$HEXDB_BENCH_ROUNDS/round-$i.json"; done
BENCH
chmod +x "$CARGO_TARGET_DIR/release/hexdb_bench"
SH
ln -s /bin/true rustc
ln -s /bin/true lscpu
chmod +x cargo
mkdir good bad
RUNNER_TEMP="$tmp/good" COUNT=8 bash "$script"
grep -q '^Base v3.1.10 ' evidence/environment.txt
mv evidence good/
if RUNNER_TEMP="$tmp/bad" COUNT=7 bash "$script"; then exit 1; fi
test "$(find evidence -name 'round-*.json' | wc -l)" -eq 7
