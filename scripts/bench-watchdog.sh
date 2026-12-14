#!/usr/bin/env bash
# Watches a memory-benchmark run from beside it.
#
# A server that stops answering, or a link queue that stops draining, used to
# cost the whole job timeout and leave nothing to diagnose. This loop notices
# either within minutes, prints what every server thread was doing, stops the
# benchmark so the step fails, and meanwhile publishes progress as a commit
# status that the REST API can read while the job log is still unreadable.
#
# Usage: bench-watchdog.sh <server-pid-file> <bench-pid-file> <bench-log> <server-log>
#
# Environment:
#   READY_URL            server readiness URL
#   PGPASSWORD           database password (psql reads it)
#   PG_DSN_ARGS          psql connection arguments
#   UNREADY_LIMIT        consecutive failed readiness probes before stopping (default 6)
#   STALL_LIMIT_SECS     seconds the link queue may sit unchanged with work pending (default 900)
#   PROBE_INTERVAL_SECS  seconds between probes (default 30)
#   STATUS_EVERY         probes between progress statuses (default 10)
#   GH_TOKEN, GITHUB_REPOSITORY, GITHUB_SHA  when all are set, progress is posted
set -u

server_pid_file="$1"
bench_pid_file="$2"
bench_log="$3"
server_log="$4"

ready_url="${READY_URL:-http://127.0.0.1:8080/ready}"
unready_limit="${UNREADY_LIMIT:-6}"
stall_limit="${STALL_LIMIT_SECS:-900}"
interval="${PROBE_INTERVAL_SECS:-30}"
status_every="${STATUS_EVERY:-10}"

link_counts() {
  # "done pending leased", or nothing when the database does not answer.
  # shellcheck disable=SC2086
  psql ${PG_DSN_ARGS:-} -At -F ' ' -c "SELECT count(*) FILTER (WHERE status = 'done'), count(*) FILTER (WHERE status = 'pending'), count(*) FILTER (WHERE status = 'leased') FROM graph_link_jobs" 2>/dev/null
}

post_status() {
  local state="$1" description="$2"
  echo "watchdog: ${state}: ${description}"
  if [ -n "${GH_TOKEN:-}" ] && [ -n "${GITHUB_REPOSITORY:-}" ] && [ -n "${GITHUB_SHA:-}" ]; then
    gh api "repos/${GITHUB_REPOSITORY}/statuses/${GITHUB_SHA}" \
      -f state="${state}" -f context="memory-benchmark/progress" \
      -f description="${description:0:140}" >/dev/null 2>&1 || true
  fi
}

stop_run() {
  local reason="$1"
  echo "::error::benchmark watchdog: ${reason}"
  local server_pid
  server_pid="$(cat "${server_pid_file}" 2>/dev/null || true)"
  if [ -n "${server_pid}" ] && kill -0 "${server_pid}" 2>/dev/null; then
    echo "## Server threads when the watchdog stopped the run"
    command -v gdb >/dev/null 2>&1 || sudo apt-get install -y -q gdb >/dev/null 2>&1
    sudo gdb -p "${server_pid}" -batch -ex 'thread apply all bt 40' 2>&1 \
      | grep -vE '^\[(New LWP|Thread debugging)|^Using host' | head -n 1500
  else
    echo "## The server process is gone"
  fi
  echo "## Last server log lines"
  tail -n 200 "${server_log}" 2>/dev/null
  post_status failure "stopped: ${reason}"
  local bench_pid
  bench_pid="$(cat "${bench_pid_file}" 2>/dev/null || true)"
  if [ -n "${bench_pid}" ]; then kill "${bench_pid}" 2>/dev/null || true; fi
  exit 0
}

unready=0
probes=0
last_counts=""
last_change="$(date +%s)"

while true; do
  sleep "${interval}"
  bench_pid="$(cat "${bench_pid_file}" 2>/dev/null || true)"
  if [ -z "${bench_pid}" ] || ! kill -0 "${bench_pid}" 2>/dev/null; then
    exit 0
  fi
  probes=$((probes + 1))

  if curl -sf -m 10 "${ready_url}" >/dev/null 2>&1; then
    unready=0
  else
    unready=$((unready + 1))
    echo "watchdog: readiness probe failed (${unready}/${unready_limit})"
    if [ "${unready}" -ge "${unready_limit}" ]; then
      stop_run "the server has not answered ${unready_limit} readiness probes in a row"
    fi
  fi

  counts="$(link_counts)"
  now="$(date +%s)"
  if [ -n "${counts}" ]; then
    if [ "${counts}" != "${last_counts}" ]; then
      last_counts="${counts}"
      last_change="${now}"
    else
      read -r _done pending leased <<<"${counts}"
      if [ $((pending + leased)) -gt 0 ] && [ $((now - last_change)) -ge "${stall_limit}" ]; then
        stop_run "the link queue has not moved for $((now - last_change))s with ${pending} pending and ${leased} leased"
      fi
    fi
  fi

  if [ $((probes % status_every)) -eq 0 ]; then
    questions="$(grep -c 'phase 1 question finished' "${bench_log}" 2>/dev/null || true)"
    phase="$(grep -oE 'phase [0-9]+' "${bench_log}" 2>/dev/null | tail -n 1)"
    read -r done_jobs pending leased <<<"${counts:-? ? ?}"
    post_status pending "${phase:-starting}; ingested ${questions:-0} questions; link jobs ${done_jobs} done, ${pending} pending, ${leased} leased"
  fi
done
