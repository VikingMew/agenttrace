#!/usr/bin/env bash
# All mutations including the privileged fault tests run on a private scratch cluster.
set -euo pipefail
cd "$(dirname "$0")/.."
python3 tests/design.py
work=$(mktemp -d)
export PGHOST="$work" PGUSER="$(id -un)" PGDATABASE=postgres PGPORT=5432
unset PGHOSTADDR PGSERVICE PGOPTIONS
trap 'pg_ctl -D "$work/data" -m fast stop >/dev/null && rm -rf "$work"' EXIT
initdb --no-sync -D "$work/data" --locale=C -E UTF8 -A trust > /dev/null
cat config/pgaudit.conf >> "$work/data/postgresql.conf"
pg_ctl -D "$work/data" -l "$work/log" -o "-k $work -c listen_addresses=''" start
if [[ ${1:-} == m1 ]]; then
 export PGDATABASE=agenttrace_test_contract
 createdb "$PGDATABASE"
 psql -Xq -v ON_ERROR_STOP=1 -c 'CREATE EXTENSION pgaudit'
 for migration in migrations/*.sql; do
  psql -Xq -1 -v ON_ERROR_STOP=1 -f "$migration"
 done
 psql -X -f tests/contract.sql
 python3 tests/m1.py
 exit 0
fi
databases=(contract sdk m2 integrity)
if [[ ${1:-} == m2 ]]; then
 databases=(sdk m2)
 cargo test --locked -p agenttrace-core -p agenttrace-pg -p agenttrace-sdk --lib
else
 cargo build --locked -p agenttrace-cli
 cargo test --locked --workspace --quiet
fi
for db in "${databases[@]}";do
 export PGDATABASE="agenttrace_test_$db"
 createdb "$PGDATABASE"
 export DATABASE_URL="postgresql:///$PGDATABASE?host=$PGHOST"
 psql -Xq -v ON_ERROR_STOP=1 -c 'CREATE EXTENSION pgaudit'
 if [[ $db == m2 ]]; then
  cargo test --locked -p agenttrace-sdk --test m2 -- --ignored
  continue
 elif [[ ${1:-} == m2 ]]; then
  for migration in migrations/*.sql; do
   psql -Xq -1 -v ON_ERROR_STOP=1 -f "$migration"
  done
 else
  cargo run -q --locked -p agenttrace-cli -- migrate
  cargo run -q --locked -p agenttrace-cli -- migrate
 fi
 case "$db" in
 contract) psql -X -f tests/contract.sql; python3 tests/m1.py;;
 sdk)
 psql -Xq -v ON_ERROR_STOP=1 -c 'CREATE ROLE test_login LOGIN IN ROLE agenttrace_app'
 export DATABASE_URL="postgresql://test_login@localhost/$PGDATABASE?host=$PGHOST"
 cargo test --locked -p agenttrace-sdk --test lifecycle -- --ignored
 read -r request actor xid < <(psql -XAt -F " " -c "SELECT request_id,actor_id,xmin FROM agenttrace.conversation_events WHERE event_type='USER_INPUT' ORDER BY recorded_at LIMIT 1")
 test -n "$actor" && test -n "$request" && test "$xid" -gt 0
 grep -F "at:$request " "$work/log" | grep 'AUDIT:.*append_conversation_event' >/dev/null
 if grep -q 'raw-audit-canary' "$work/log";then echo 'raw data leaked to log';exit 1;fi
 grep -F " $xid test_login $PGDATABASE at:$request " "$work/log" | grep 'AUDIT:' >/dev/null
 echo "pgAudit request $request, transaction $xid linked to actor $actor, canary absent"
 if [[ ${WITH_MOTO:-0} == 1 && ${1:-} != m2 ]]; then python3 tests/s3.py; fi;;
 integrity) cargo test --locked -p agenttrace-verifier -- --ignored;;
 esac
done
