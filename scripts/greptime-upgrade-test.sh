#!/usr/bin/env bash
#
# scripts/greptime-upgrade-test.sh — rehearse a GreptimeDB upgrade against the
# SAME data_home, and prove the crate still reads what the old server wrote.
#
# Why: the persistence layer is a GreptimeDB instance the binary does not own.
# An upgrade (old greptime binary → new one, same data_home) is exactly where a
# schema or JSON-function change bites, and it cannot be exercised by a single
# test run against one server. This script drives the two-phase rehearsal:
#
#   1. OLD binary: throwaway data_home, `e_agent_test` database, the crate's
#      Greptime integration tests (they create the tables and write real rows).
#      Records `version()` and `count(*) FROM session_entries`.
#   2. Stop the OLD instance, KEEPING its data_home.
#   3. NEW binary on that same data_home: records `version()` and the row count
#      (checked BEFORE the new tests write anything, so it is the migration's
#      own count), runs the same tests again (they must pass), then probes the
#      newer JSON surface. A server that does not support it is REPORTED as
#      unsupported, not failed — the check answers "does this version have it".
#   4. Tears both instances down and prints one comparison report.
#
# Port ownership: exactly as in `greptime-test.sh` — each phase's child must own
# BOTH endpoints before any DDL or test runs (alive, HTTP `select 1`, postgres
# `select 1` on `public`, and postgres `select 1` on the database the HTTP
# endpoint just created). A phase that cannot prove it retries ONCE with a fresh
# port group and otherwise fails.
#
# Both phases run the suite SERIALLY (unless the caller passes `--test-threads`):
# the tests share one database, and readers like `usage_summary` /
# `all_subagent_labels` aggregate workspace-wide, so parallel contamination would
# make the rehearsal lie. Tests with such readers own a per-run unique workspace.
#
# Usage: scripts/greptime-upgrade-test.sh --from <old-greptime> --to <new-greptime>
#                                          [--keep] [cargo test args...]
#   --keep   keep the temp dir (instances stopped) and print its path
#   args     passed to `cargo test` verbatim; use `--` for test-binary args:
#              scripts/greptime-upgrade-test.sh --from OLD --to NEW -- \
#                  --test-threads=4 history
#   Relative `--from`/`--to` paths are resolved before the script changes
#   directory.
#
# Exit code: 0 only when both test runs pass, the row count matches, and the new
# server answers. Any of those failing exits 1 (2 for a usage error).
#
# Prerequisites: bash, curl, python3, cargo.

set -u

DATABASE="e_agent_test"
READY_TIMEOUT_SECS=120
PG_CHECK_TIMEOUT_SECS=15

die() {
  echo "[FAIL] $*" >&2
  exit 1
}

usage() {
  echo "usage: $0 --from <old-greptime-binary> --to <new-greptime-binary> [--keep] [cargo test args...]" >&2
}

FROM_BIN=""
TO_BIN=""
KEEP=0
while [ $# -gt 0 ]; do
  case "$1" in
    --from)
      FROM_BIN="${2:-}"
      shift 2 || die "usage: --from needs a path"
      ;;
    --to)
      TO_BIN="${2:-}"
      shift 2 || die "usage: --to needs a path"
      ;;
    --keep)
      KEEP=1
      shift
      ;;
    --help | -h)
      usage
      exit 0
      ;;
    *)
      break
      ;;
  esac
done
CARGO_ARGS=("$@")

[ -n "$FROM_BIN" ] || {
  usage
  die "--from is required"
}
[ -n "$TO_BIN" ] || {
  usage
  die "--to is required"
}
command -v curl >/dev/null 2>&1 || die "curl is required"
command -v python3 >/dev/null 2>&1 || die "python3 is required"
command -v cargo >/dev/null 2>&1 || die "cargo is required"

# Absolute paths survive the `cd` into the (moved) working directories below.
FROM_BIN="$(python3 -c 'import os,sys; print(os.path.abspath(sys.argv[1]))' "$FROM_BIN")"
TO_BIN="$(python3 -c 'import os,sys; print(os.path.abspath(sys.argv[1]))' "$TO_BIN")"
[ -x "$FROM_BIN" ] || die "--from binary not executable: $FROM_BIN"
[ -x "$TO_BIN" ] || die "--to binary not executable: $TO_BIN"

cd "$(dirname "$0")/.." || die "cannot enter the repository root"

TMP="$(mktemp -d "${TMPDIR:-/tmp}/e-agent-greptime-upgrade.XXXXXX")" || die "cannot create a temp dir"
DATA_HOME="$TMP/data"
PID=""
PHASE=""
HTTP_PORT=""
PG_PORT=""

log_tail() {
  echo "----- $TMP/greptime-$PHASE.log (tail) -----" >&2
  # `> &2` only: `2>/dev/null >&2` applies left to right and would silence both.
  tail -n 50 "$TMP/greptime-$PHASE.log" >&2
  echo "------------------------------------------" >&2
}

stop_instance() {
  if [ -n "$PID" ] && kill -0 "$PID" 2>/dev/null; then
    # SIGTERM, not SIGKILL: the data_home must be flushed before the next
    # version opens it.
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

# One `select 1` over the postgres wire protocol against `dbname` — the identity
# probe shared with `greptime-test.sh` (see its header for the reasoning).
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
    params = b"user\x00postgres\x00database\x00" + db + b"\x00\x00"
    sock.sendall(struct.pack("!ii", 8 + len(params), 196608) + params)
    while True:
        kind, body = read_message()
        if kind == b"E":
            print("postgres rejected the startup: %r" % body[:200], file=sys.stderr)
            sys.exit(1)
        if kind == b"R":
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

# Succeeds when the server reports no error (an empty result set is fine: DDL
# answers with an affected-row count).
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

# First row of a statement against the test database as `a|b`; fails when the
# server rejects it or the result set is empty.
sql_row() {
  local body
  body="$(sql_body "$1" "$DATABASE")" || return 1
  printf '%s' "$body" | python3 -c '
import json, sys
try:
    d = json.load(sys.stdin)
except Exception:
    sys.exit(1)
if not isinstance(d, dict) or d.get("error") or d.get("code", 0) != 0:
    sys.exit(1)
rows = [r for stmt in (d.get("output") or []) for r in ((stmt.get("records") or {}).get("rows") or [])]
if not rows:
    sys.exit(1)
print("|".join("" if cell is None else str(cell) for cell in rows[0]))
'
}

write_config() {
  local grpc_port="$1"
  local mysql_port="$2"
  mkdir -p "$DATA_HOME"
  cat >"$TMP/standalone.toml" <<EOF
# Generated by scripts/greptime-upgrade-test.sh — throwaway data_home, reused
# across the upgrade on purpose.
[storage]
data_home = "$DATA_HOME"

[wal]
provider = "raft_engine"
sync_write = true

[http]
addr = "127.0.0.1:$HTTP_PORT"

[grpc]
bind_addr = "127.0.0.1:$grpc_port"

[mysql]
enable = false
addr = "127.0.0.1:$mysql_port"

[postgres]
enable = true
addr = "127.0.0.1:$PG_PORT"
EOF
}

start_child() {
  local bin="$1"
  (
    cd "$TMP" && exec "$bin" standalone start \
      -c "$TMP/standalone.toml" \
      --data-home "$DATA_HOME" \
      >"$TMP/greptime-$PHASE.log" 2>&1
  ) &
  PID=$!
}

wait_http_ready() {
  local deadline=$((READY_TIMEOUT_SECS * 2))
  local i=0
  while [ "$i" -lt "$deadline" ]; do
    if curl -q -fsS --noproxy '*' -m 3 -X POST "http://127.0.0.1:$HTTP_PORT/v1/sql?db=public" \
      --data-urlencode "sql=select 1" >/dev/null 2>&1; then
      return 0
    fi
    if ! kill -0 "$PID" 2>/dev/null; then
      echo "[upgrade] ($PHASE) the instance exited before answering (port conflict?)" >&2
      return 1
    fi
    i=$((i + 1))
    sleep 0.5
  done
  echo "[upgrade] ($PHASE) no answer to select 1 within ${READY_TIMEOUT_SECS}s" >&2
  return 1
}

# Alive, HTTP answers, and the postgres endpoint is the SAME server (it sees the
# database the HTTP endpoint owns). Phase 2 reuses the database it inherits, so
# `create_db` is only run by phase 1.
own_endpoints() {
  local create_db="$1"
  kill -0 "$PID" 2>/dev/null || {
    echo "[upgrade] ($PHASE) the instance is not running" >&2
    return 1
  }
  # Before ANY DDL: both ports must be held by this child (port_owned_by_child).
  port_owned_by_child "$HTTP_PORT" || {
    echo "[upgrade] ($PHASE) http port 127.0.0.1:$HTTP_PORT is not held by the child" >&2
    return 1
  }
  port_owned_by_child "$PG_PORT" || {
    echo "[upgrade] ($PHASE) postgres port 127.0.0.1:$PG_PORT is not held by the child" >&2
    return 1
  }
  pg_select_one "$PG_PORT" "public" || {
    echo "[upgrade] ($PHASE) postgres endpoint 127.0.0.1:$PG_PORT is not ours" >&2
    return 1
  }
  # A bind conflict kills the child within milliseconds; an answer that arrived
  # from a stranger's server in that window must not reach the DDL below.
  sleep 1
  kill -0 "$PID" 2>/dev/null || {
    echo "[upgrade] ($PHASE) the instance died while the endpoints were being checked" >&2
    return 1
  }
  if [ "$create_db" = "1" ]; then
    sql_ok "CREATE DATABASE IF NOT EXISTS $DATABASE" public || {
      echo "[upgrade] ($PHASE) cannot create database $DATABASE over http" >&2
      return 1
    }
  fi
  pg_select_one "$PG_PORT" "$DATABASE" || {
    echo "[upgrade] ($PHASE) postgres endpoint 127.0.0.1:$PG_PORT does not see database $DATABASE" >&2
    return 1
  }
  kill -0 "$PID" 2>/dev/null
}

start_phase() {
  local bin="$1"
  local phase="$2"
  local create_db="$3"
  local attempt
  PHASE="$phase"
  for attempt in 1 2; do
    HTTP_PORT="$(free_port)" || return 1
    PG_PORT="$(free_port)" || return 1
    local grpc_port mysql_port
    grpc_port="$(free_port)" || return 1
    mysql_port="$(free_port)" || return 1
    write_config "$grpc_port" "$mysql_port"
    echo "[upgrade] ($PHASE) starting (attempt $attempt: http $HTTP_PORT, postgres $PG_PORT)"
    start_child "$bin"
    if wait_http_ready && own_endpoints "$create_db"; then
      return 0
    fi
    log_tail
    stop_instance
    echo "[upgrade] ($PHASE) attempt $attempt failed; retrying with a fresh port group" >&2
  done
  return 1
}

# Serial by default (see the header); an explicit `--test-threads` wins.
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

run_tests() {
  local status
  GREPTIME_PG="host=127.0.0.1 port=$PG_PORT dbname=$DATABASE user=postgres" \
    cargo test ${TEST_ARGS[@]+"${TEST_ARGS[@]}"}
  status=$?
  return "$status"
}

START=$(date +%s)
OVERALL=0
OLD_VERSION="unknown"
NEW_VERSION="unknown"
ROWS_BEFORE="n/a"
ROWS_AFTER="n/a"
OLD_TESTS="not run"
NEW_TESTS="not run"
JSON_SUPPORT="not checked"

echo "[upgrade] phase 1: OLD binary $FROM_BIN"
"$FROM_BIN" --version 2>/dev/null | sed 's/^/[upgrade]   /' || true
start_phase "$FROM_BIN" "old" 1 || exit 1
OLD_VERSION="$(sql_row "select version()")" || OLD_VERSION="unknown"
echo "[upgrade] OLD version: $OLD_VERSION"
if run_tests; then
  OLD_TESTS="PASS"
else
  OLD_TESTS="FAIL"
  OVERALL=1
fi
if ! ROWS_BEFORE="$(sql_row "select count(*) from session_entries")"; then
  ROWS_BEFORE="n/a"
  echo "[FAIL] cannot read count(*) from session_entries before the upgrade" >&2
  OVERALL=1
fi
echo "[upgrade] rows before upgrade: $ROWS_BEFORE"
# Stop the OLD server but KEEP the data_home: that is the artifact under test.
stop_instance

echo "[upgrade] phase 2: NEW binary $TO_BIN on the same data_home"
"$TO_BIN" --version 2>/dev/null | sed 's/^/[upgrade]   /' || true
start_phase "$TO_BIN" "new" 0 || exit 1
NEW_VERSION="$(sql_row "select version()")" || NEW_VERSION="unknown"
echo "[upgrade] NEW version: $NEW_VERSION"
# Read BEFORE the new tests write anything: this is the migration's own count.
if ! ROWS_AFTER="$(sql_row "select count(*) from session_entries")"; then
  ROWS_AFTER="n/a"
  echo "[FAIL] cannot read count(*) from session_entries after the upgrade" >&2
  OVERALL=1
fi
echo "[upgrade] rows after upgrade:  $ROWS_AFTER"
if [ "$ROWS_BEFORE" != "$ROWS_AFTER" ]; then
  echo "[FAIL] row count changed across the upgrade ($ROWS_BEFORE -> $ROWS_AFTER)" >&2
  OVERALL=1
fi
if run_tests; then
  NEW_TESTS="PASS"
else
  NEW_TESTS="FAIL"
  OVERALL=1
fi
# Does this server have the JSON functions at all? "No" is a fact to report,
# never a failure of the rehearsal. Two spellings are probed, because they fail
# differently: a server can reject `CAST(payload AS JSON)` and still answer
# `json_get_string(TRY_CAST(payload AS BYTEA), <path>)`, which is the form the
# crate itself uses (`session_greptime`'s projections).
if json_row="$(sql_row "select json_get_string(cast(payload as json), 'content') from session_entries limit 1")"; then
  JSON_SUPPORT="available via cast(payload as json) (first value: ${json_row:-<null>})"
elif json_row="$(sql_row "select json_get_string(try_cast(payload as bytea), 'message.User.content') from session_entries limit 1")"; then
  JSON_SUPPORT="available via json_get_string(try_cast(payload as bytea), …) (first value: ${json_row:-<null>}); cast(payload as json) is not"
else
  JSON_SUPPORT="not supported by this server"
fi
echo "[upgrade] json_get_string: $JSON_SUPPORT"

END=$(date +%s)
if [ "$KEEP" = "1" ]; then
  DATA_NOTE="kept at $TMP (instances stopped)"
else
  DATA_NOTE="removed with $TMP"
fi
cat <<EOF

==== greptime upgrade report ====
old binary     : $FROM_BIN
new binary     : $TO_BIN
old version    : $OLD_VERSION
new version    : $NEW_VERSION
rows before    : $ROWS_BEFORE
rows after     : $ROWS_AFTER  (equal: $([ "$ROWS_BEFORE" = "$ROWS_AFTER" ] && echo yes || echo NO))
tests old      : $OLD_TESTS
tests new      : $NEW_TESTS
json functions : $JSON_SUPPORT
elapsed        : $((END - START))s
data home      : $DATA_NOTE
result         : $([ "$OVERALL" -eq 0 ] && echo PASS || echo FAIL)
EOF

exit "$OVERALL"
