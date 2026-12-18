#!/usr/bin/env bash
#
# scripts/greptime-test.sh — run the crate's Greptime integration tests against a
# THROWAWAY standalone instance.
#
# Why: the Greptime integration tests skip themselves when GREPTIME_PG is unset,
# and setting it by hand means pointing a test run at a database that may hold
# real transcripts. This script owns the whole lifecycle instead — a fresh
# data_home under a temp dir, random free ports, the `e_agent_test` database
# created from scratch — so a test run can never read or write a production
# store and never needs a manually exported GREPTIME_PG.
#
# Port ownership: a "free" port is only free at the moment it is probed, so the
# script never trusts the number alone. It starts the child, then proves BOTH
# endpoints are the child's before any DDL or test runs:
#   * the child process is still alive (`kill -0`);
#   * the HTTP `/v1/sql` endpoint answers `select 1`;
#   * the postgres endpoint answers `select 1` on `public`, and — after the HTTP
#     endpoint created `e_agent_test` — answers `select 1` on `e_agent_test`,
#     which only the SAME server can do. A port owned by someone else therefore
#     cannot receive our `CREATE DATABASE` or our tests.
# A bind that fails this way (the child exits, or an endpoint is not ours) is
# retried ONCE with a whole fresh group of ports: the race is transient, so one
# retry fixes it, and a second failure is structural and stops the run.
#
# Usage: scripts/greptime-test.sh [--keep] [cargo test args...]
#   --keep   keep the temp dir (instance stopped) and print its path
#   args     passed to `cargo test` verbatim; use `--` to reach the test binary:
#              scripts/greptime-test.sh -- --nocapture history_search
#            Without an explicit `--test-threads`, the suite runs SERIALLY: the
#            Greptime tests share one database, and a few readers
#            (`usage_summary`, `all_subagent_labels`) aggregate workspace-wide.
#
# Environment:
#   GREPTIME_BIN  greptime binary to start
#                 (default: $HOME/.local/share/e-agent/greptimedb/greptime);
#                 a relative path is resolved before any `cd`
#   TMPDIR        where the temp dir is created (default: /tmp)
#
# Exit code: the `cargo test` status. A setup/startup failure exits 1 (2 for a
# usage error), after printing the instance log tail.

set -u

DEFAULT_GREPTIME_BIN="${HOME:-}/.local/share/e-agent/greptimedb/greptime"
GREPTIME_BIN="${GREPTIME_BIN:-$DEFAULT_GREPTIME_BIN}"
DATABASE="e_agent_test"
READY_TIMEOUT_SECS=120
PG_CHECK_TIMEOUT_SECS=15

die() {
  echo "[FAIL] $*" >&2
  exit 1
}

KEEP=0
while [ "${1:-}" = "--keep" ]; do
  KEEP=1
  shift
done
CARGO_ARGS=("$@")

command -v curl >/dev/null 2>&1 || die "curl is required"
command -v python3 >/dev/null 2>&1 || die "python3 is required (ports, the pg probe)"
command -v cargo >/dev/null 2>&1 || die "cargo is required"

# An absolute binary path survives the `cd` into the temp dir below.
GREPTIME_BIN="$(python3 -c 'import os,sys; print(os.path.abspath(sys.argv[1]))' "$GREPTIME_BIN")"
[ -x "$GREPTIME_BIN" ] || die "greptime binary not found/executable: $GREPTIME_BIN (set GREPTIME_BIN)"

cd "$(dirname "$0")/.." || die "cannot enter the repository root"

TMP="$(mktemp -d "${TMPDIR:-/tmp}/e-agent-greptime-test.XXXXXX")" || die "cannot create a temp dir"
PID=""
HTTP_PORT=""
GRPC_PORT=""
PG_PORT=""
MYSQL_PORT=""

log_tail() {
  echo "----- $TMP/greptime.log (tail) -----" >&2
  # `> &2` only: `2>/dev/null >&2` would send BOTH streams to /dev/null (the
  # redirections apply left to right) and print nothing at all.
  tail -n 50 "$TMP/greptime.log" >&2
  echo "-----------------------------------" >&2
}

stop_instance() {
  if [ -n "$PID" ] && kill -0 "$PID" 2>/dev/null; then
    kill "$PID" 2>/dev/null || true
    wait "$PID" 2>/dev/null || true
  fi
  PID=""
}

cleanup() {
  stop_instance
  if [ "$KEEP" = "1" ]; then
    echo "kept: $TMP" >&2
  else
    rm -rf "$TMP"
  fi
}
trap cleanup EXIT

free_port() {
  python3 - <<'PY'
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
}

# The strongest ownership proof available without extra tooling: the LISTENING
# socket for `port` must be one of THIS child's open socket inodes. `/proc/net/tcp`
# maps the port to a socket inode (state 0A = LISTEN) and `/proc/<pid>/fd` lists
# the inodes the process holds, so a port answered by somebody else's server can
# never pass, even while our child is still alive. Unreadable /proc counts as
# "not proven", which fails the attempt instead of risking a foreign write.
port_owned_by_child() {
  local port="$1"
  local hex inode fd target
  hex=$(printf '%04X' "$port")
  # EXACTLY one listener may hold the port: two sockets on one port would make
  # "the child owns the endpoint" ambiguous (SO_REUSEPORT), so refuse it rather
  # than pick the first line.
  inode=$(awk -v want="0100007F:$hex" '$2 == want && $4 == "0A" { print $10 }' /proc/net/tcp 2>/dev/null)
  [ -n "$inode" ] || return 1
  [ "$(printf '%s\n' "$inode" | grep -c .)" -eq 1 ] || return 1
  for fd in /proc/"$PID"/fd/*; do
    target=$(readlink "$fd" 2>/dev/null) || continue
    [ "$target" = "socket:[$inode]" ] && return 0
  done
  return 1
}

# One `select 1` over the postgres wire protocol against `dbname`, proving a live
# server and (when it succeeds) that the DATABASE exists there. Exits non-zero on
# a refused connection, an error response, or a non-trust authentication request
# — the crate itself connects the same way (NoTls, user `postgres`), so anything
# else means this driver cannot exercise that server anyway.
pg_select_one() {
  local port="$1"
  local db="$2"
  python3 - "$port" "$db" "$PG_CHECK_TIMEOUT_SECS" <<'PY'
import socket, struct, sys

port = int(sys.argv[1])
db = sys.argv[2].encode()
timeout = float(sys.argv[3])

try:
    sock = socket.create_connection(("127.0.0.1", port), timeout=timeout)
except OSError as error:
    print(f"cannot connect to postgres port {port}: {error}", file=sys.stderr)
    sys.exit(1)

buffer = bytearray()


def recv_exact(count):
    while len(buffer) < count:
        chunk = sock.recv(65536)
        if not chunk:
            raise SystemExit("postgres closed the connection")
        buffer.extend(chunk)
    out = bytes(buffer[:count])
    del buffer[:count]
    return out


def read_message():
    kind = recv_exact(1)
    (length,) = struct.unpack("!i", recv_exact(4))
    return kind, recv_exact(length - 4)


try:
    # StartupMessage: protocol 3.0, then the parameters.
    params = b"user\x00postgres\x00database\x00" + db + b"\x00\x00"
    sock.sendall(struct.pack("!ii", 8 + len(params), 196608) + params)
    while True:
        kind, body = read_message()
        if kind == b"E":
            print("postgres rejected the startup: %r" % body[:200], file=sys.stderr)
            sys.exit(1)
        if kind == b"R":
            # AuthenticationOk (0) only: no password is configured, and the
            # crate's own connections are passwordless too.
            (method,) = struct.unpack("!i", body[:4])
            if method != 0:
                print(f"postgres asked for auth method {method}", file=sys.stderr)
                sys.exit(1)
        if kind == b"Z":
            break
    query = b"select 1\x00"
    sock.sendall(b"Q" + struct.pack("!i", 4 + len(query)) + query)
    saw_row = False
    while True:
        kind, body = read_message()
        if kind == b"D":
            saw_row = True
        if kind == b"E":
            print("postgres error: %r" % body[:200], file=sys.stderr)
            sys.exit(1)
        if kind == b"Z":
            break
    sys.exit(0 if saw_row else 1)
finally:
    sock.close()
PY
}

sql_body() {
  curl -q -sS --noproxy '*' -m 30 -X POST "http://127.0.0.1:$HTTP_PORT/v1/sql?db=$2" \
    --data-urlencode "sql=$1"
}

# Succeeds when the server reports no error for the statement.
sql_ok() {
  local body
  body="$(sql_body "$1" "$2")" || return 1
  printf '%s' "$body" | python3 -c '
import json, sys
try:
    d = json.load(sys.stdin)
except Exception:
    sys.exit(1)
sys.exit(0 if isinstance(d, dict) and not d.get("error") and d.get("code", 0) == 0 else 1)
'
}

pick_ports() {
  HTTP_PORT="$(free_port)" || return 1
  GRPC_PORT="$(free_port)" || return 1
  PG_PORT="$(free_port)" || return 1
  # MySQL stays disabled, but the section still carries an unused (free) port so
  # the config never points two services at the same number.
  MYSQL_PORT="$(free_port)" || return 1
}

write_config() {
  mkdir -p "$TMP/data"
  cat >"$TMP/standalone.toml" <<EOF
# Generated by scripts/greptime-test.sh — a throwaway instance, never a
# production data_home.
[storage]
data_home = "$TMP/data"

[wal]
provider = "raft_engine"
sync_write = true

[http]
addr = "127.0.0.1:$HTTP_PORT"

[grpc]
bind_addr = "127.0.0.1:$GRPC_PORT"

[mysql]
enable = false
addr = "127.0.0.1:$MYSQL_PORT"

[postgres]
enable = true
addr = "127.0.0.1:$PG_PORT"
EOF
}

start_child() {
  (
    cd "$TMP" && exec "$GREPTIME_BIN" standalone start \
      -c "$TMP/standalone.toml" \
      --data-home "$TMP/data" \
      >"$TMP/greptime.log" 2>&1
  ) &
  PID=$!
}

# Wait for `/v1/sql` `select 1`: the frontend, query engine and catalog are up.
# Fails fast when the child died (a bind conflict shows up this way).
wait_http_ready() {
  local deadline=$((READY_TIMEOUT_SECS * 2))
  local i=0
  while [ "$i" -lt "$deadline" ]; do
    if curl -q -fsS --noproxy '*' -m 3 -X POST "http://127.0.0.1:$HTTP_PORT/v1/sql?db=public" \
      --data-urlencode "sql=select 1" >/dev/null 2>&1; then
      return 0
    fi
    if ! kill -0 "$PID" 2>/dev/null; then
      echo "[greptime-test] the instance exited before answering (port conflict?)" >&2
      return 1
    fi
    i=$((i + 1))
    sleep 0.5
  done
  echo "[greptime-test] no answer to select 1 within ${READY_TIMEOUT_SECS}s" >&2
  return 1
}

# Prove both endpoints are THIS child before any DDL: alive, HTTP answers, the
# postgres endpoint answers on `public`, and the child is STILL alive after a
# settle pause (a bind conflict kills it within milliseconds, and an answer that
# arrives from a stranger's server in that window must not reach our DDL). Only
# then is `e_agent_test` created over HTTP and read back over the same postgres
# endpoint — a database that exists only there is the identity proof for the rest
# of the run, because the tests connect through exactly that string.
own_endpoints() {
  kill -0 "$PID" 2>/dev/null || {
    echo "[greptime-test] the instance is not running" >&2
    return 1
  }
  # Before ANY DDL: both ports must be held by this child (port_owned_by_child).
  port_owned_by_child "$HTTP_PORT" || {
    echo "[greptime-test] http port 127.0.0.1:$HTTP_PORT is not held by the child" >&2
    return 1
  }
  port_owned_by_child "$PG_PORT" || {
    echo "[greptime-test] postgres port 127.0.0.1:$PG_PORT is not held by the child" >&2
    return 1
  }
  pg_select_one "$PG_PORT" "public" || {
    echo "[greptime-test] postgres endpoint 127.0.0.1:$PG_PORT is not ours (no select 1 on public)" >&2
    return 1
  }
  sleep 1
  kill -0 "$PID" 2>/dev/null || {
    echo "[greptime-test] the instance died while the endpoints were being checked" >&2
    return 1
  }
  sql_ok "CREATE DATABASE IF NOT EXISTS $DATABASE" public || {
    echo "[greptime-test] cannot create database $DATABASE over http" >&2
    return 1
  }
  pg_select_one "$PG_PORT" "$DATABASE" || {
    echo "[greptime-test] postgres endpoint 127.0.0.1:$PG_PORT does not see the database created over http" >&2
    return 1
  }
  kill -0 "$PID" 2>/dev/null
}

start_owned_instance() {
  local attempt
  for attempt in 1 2; do
    pick_ports || {
      echo "[greptime-test] cannot pick free ports" >&2
      return 1
    }
    write_config
    echo "[greptime-test] starting instance (attempt $attempt: http $HTTP_PORT, grpc $GRPC_PORT, postgres $PG_PORT)"
    start_child
    if wait_http_ready && own_endpoints; then
      return 0
    fi
    log_tail
    stop_instance
    echo "[greptime-test] attempt $attempt failed; retrying with a fresh port group" >&2
  done
  return 1
}

echo "[greptime-test] greptime: $("$GREPTIME_BIN" --version 2>/dev/null | tr '\n' ' ' || echo "$GREPTIME_BIN")"
echo "[greptime-test] temp dir: $TMP"
start_owned_instance || die "could not start an instance that owns both endpoints"
echo "[greptime-test] server version: $(sql_body "select version()" "$DATABASE")"

# Serial by default: the Greptime tests share one database, and a few readers
# (`usage_summary`, `all_subagent_labels`) aggregate workspace-wide, so parallel
# runs would contaminate each other's counts. An explicit `--test-threads` wins.
TEST_ARGS=("${CARGO_ARGS[@]-}")
has_test_threads=0
has_separator=0
for argument in ${TEST_ARGS[@]+"${TEST_ARGS[@]}"}; do
  [ "$argument" = "--" ] && has_separator=1
  case "$argument" in
    --test-threads*) has_test_threads=1 ;;
  esac
done
if [ "$has_test_threads" = 0 ]; then
  if [ "$has_separator" = 1 ]; then
    TEST_ARGS+=(--test-threads=1)
  else
    TEST_ARGS+=(-- --test-threads=1)
  fi
fi

# The integration tests create their own tables on connect; the connection
# string is the only thing they need from us, and it names THIS port.
GREPTIME_PG="host=127.0.0.1 port=$PG_PORT dbname=$DATABASE user=postgres" \
  cargo test ${TEST_ARGS[@]+"${TEST_ARGS[@]}"}
STATUS=$?

if [ "$STATUS" -eq 0 ]; then
  echo "[greptime-test] cargo test: ok"
else
  echo "[greptime-test] cargo test: FAILED ($STATUS)" >&2
fi
exit "$STATUS"
