#!/usr/bin/env bash
# Run the PostgreSQL revision-store integration tests against a disposable,
# private PostgreSQL 14 cluster. The cluster lives entirely inside a temporary
# directory, listens on a Unix socket only, and is removed on exit. This script
# never touches an ambient or production database.
set -euo pipefail

fss_root="$(cd "$(dirname "$0")/.." && pwd)"
fss_tmp="$(mktemp -d "${TMPDIR:-/tmp}/foxy-index-store.XXXXXX")"
fss_pgdata="$fss_tmp/data"
fss_socket="$fss_tmp/socket"
fss_log="$fss_tmp/postgres.log"
fss_port="${FSS_TEST_PG_PORT:-55432}"
fss_started=0

cleanup() {
  fss_status=$?
  if [[ "$fss_started" == 1 ]]; then
    "$fss_bin/pg_ctl" -D "$fss_pgdata" -m immediate -w stop >/dev/null 2>&1 || true
  fi
  rm -rf "$fss_tmp"
  exit "$fss_status"
}
trap cleanup EXIT INT TERM

if [[ -n "${FSS_PG_BIN:-}" ]]; then
  fss_bin="$FSS_PG_BIN"
elif command -v initdb >/dev/null 2>&1; then
  fss_bin="$(cd "$(dirname "$(command -v initdb)")" && pwd)"
elif [[ -x /opt/homebrew/opt/postgresql@14/bin/initdb ]]; then
  fss_bin=/opt/homebrew/opt/postgresql@14/bin
else
  echo "PostgreSQL 14 server tools are required (initdb, pg_ctl, psql)." >&2
  exit 1
fi

for fss_tool in initdb pg_ctl psql; do
  if [[ ! -x "$fss_bin/$fss_tool" ]]; then
    echo "missing $fss_tool in $fss_bin" >&2
    exit 1
  fi
done

fss_version="$("$fss_bin/initdb" --version)"
case "$fss_version" in
  *"(PostgreSQL) 14."*) ;;
  *)
    echo "expected PostgreSQL 14 tools, found: $fss_version" >&2
    exit 1
    ;;
esac

# Ignore any ambient libpq configuration so the tests can only reach this cluster.
unset PGHOST PGHOSTADDR PGPORT PGDATABASE PGUSER PGPASSWORD PGPASSFILE PGOPTIONS PGSERVICE PGSERVICEFILE

mkdir -p "$fss_socket"
"$fss_bin/initdb" -D "$fss_pgdata" -U foxy_scout --auth=trust --encoding=UTF8 --locale=C \
  >"$fss_tmp/initdb.log" 2>&1
"$fss_bin/pg_ctl" -D "$fss_pgdata" -l "$fss_log" -w \
  -o "-k $fss_socket -c listen_addresses='' -c fsync=off -p $fss_port" start >/dev/null
fss_started=1

fss_conninfo="host=$fss_socket port=$fss_port user=foxy_scout dbname=postgres connect_timeout=5"
fss_real_pgdata="$(cd "$fss_pgdata" && pwd -P)"
fss_actual_pgdata="$("$fss_bin/psql" "$fss_conninfo" -tAc "SELECT current_setting('data_directory')")"
fss_real_actual="$(cd "$fss_actual_pgdata" 2>/dev/null && pwd -P || true)"
if [[ "$fss_real_actual" != "$fss_real_pgdata" ]]; then
  echo "refusing to run: connected cluster ($fss_actual_pgdata) is not the disposable cluster ($fss_pgdata)" >&2
  exit 1
fi

export FSS_INDEX_STORE_PG="$fss_conninfo"
export FSS_INDEX_STORE_REQUIRED=1
export FSS_INDEX_STORE_DISPOSABLE=1
export FSS_INDEX_STORE_DATA_DIR="$fss_real_pgdata"

cd "$fss_root"
cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --features cluster-store,cluster-rpc \
  --test index_store --test scheduler --test cluster_process -- --test-threads=1

case "${FSS_BENCH:-0}" in
  0|"")
    ;;
  1)
    cargo test --release --manifest-path src-tauri/Cargo.toml --no-default-features --features cluster-store,cluster-rpc \
      --test cluster_process bench:: -- --ignored --nocapture --test-threads=1
    ;;
  *)
    echo "FSS_BENCH must be unset, 0, or 1 (got: ${FSS_BENCH})" >&2
    exit 1
    ;;
esac
