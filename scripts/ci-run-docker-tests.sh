#!/usr/bin/env bash
# Run a Docker-backed (`#[ignore]`d) cargo test target and fail when it ran
# no test at all, so a renamed target, a filter that matches nothing or a
# test binary that silently skips everything cannot pass as green.
#
# Usage: scripts/ci-run-docker-tests.sh <package> <test-target> [extra libtest args...]
# Example: scripts/ci-run-docker-tests.sh aeterna e2e_authz --include-ignored
set -euo pipefail

if [[ $# -lt 2 ]]; then
  echo "usage: $0 <package> <test-target> [libtest args...]" >&2
  exit 2
fi
package=$1
target=$2
shift 2

log=$(mktemp)
trap 'rm -f "$log"' EXIT

status=0
cargo test -p "$package" --test "$target" -- "$@" 2>&1 | tee "$log" || status=$?

# Sum the "N passed; M failed" counts of every libtest summary line.
read -r passed failed < <(
  grep -E '^test result: ' "$log" |
    sed -E 's/.* ([0-9]+) passed; ([0-9]+) failed.*/\1 \2/' |
    awk '{p += $1; f += $2} END {print p + 0, f + 0}'
)
ran=$((passed + failed))
echo "ci-run-docker-tests: ${package}/${target}: ${ran} ran, ${passed} passed, ${failed} failed"

if [[ $status -ne 0 ]]; then
  exit "$status"
fi
if [[ $ran -eq 0 ]]; then
  echo "ci-run-docker-tests: no test ran in ${package}/${target}; refusing to pass" >&2
  exit 1
fi
