#!/usr/bin/env bash
# Write a state fixture for tests/upgrade.rs with the gateway at an older
# commit: a workspace and daemon state directory after a short conversation.
#
#   scripts/make-state-fixture.sh COMMIT NAME
#
# builds COMMIT in a temporary worktree with this checkout's
# tests/write_state_fixture.rs copied in, and writes the result to
# tests/fixtures/state/NAME. Then add NAME to FIXTURES in tests/upgrade.rs.
set -euo pipefail

if [[ $# -ne 2 ]]; then
  sed -n '2,/^set -e/p' "$0" | sed '$d; s/^# \{0,1\}//' >&2
  exit 2
fi
commit="$1"
name="$2"
repository="$(cd "$(dirname "$0")/.." && pwd)"
output="$repository/tests/fixtures/state/$name"
if [[ -e "$output" ]]; then
  echo "make-state-fixture: $output already exists" >&2
  exit 1
fi

worktree="$(mktemp -d)/gateway"
git -C "$repository" worktree add --quiet --detach "$worktree" "$commit"
trap 'git -C "$repository" worktree remove --force "$worktree"' EXIT
cp "$repository/tests/write_state_fixture.rs" "$worktree/tests/"
(
  cd "$worktree"
  SYBIL_FIXTURE_OUT="$output" CARGO_TARGET_DIR="$repository/target/fixture-build" \
    cargo test --test write_state_fixture -- --ignored
)
xshell="$(grep -A2 'name = "xshell-session"' "$worktree/Cargo.lock" | sed -n 's/^source = .*#//p')"
printf 'gateway %s\nxshell %s\n' "$(git -C "$repository" rev-parse --short "$commit")" "${xshell:0:7}" \
  >"$output/VERSION"
echo "make-state-fixture: wrote $output" >&2
