"""M1 contracts across real sessions, without SDK retries masking SQL errors."""
import os
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from uuid import uuid4

if os.environ.get("PGDATABASE") != "agenttrace_test_contract" or not __debug__:
    raise SystemExit("Use tests/run.sh m1 with Python assertions enabled")

PSQL = ["psql", "-XqAt", "-v", "ON_ERROR_STOP=1", "-v", "VERBOSITY=verbose"]


def setup(role):
    return (f"SET ROLE agenttrace_{role}; SET search_path=agenttrace,pg_catalog;"
            " SET statement_timeout='5s'; SET lock_timeout='2s';")


def sql(statement, role="app", error=None):
    result = subprocess.run(PSQL, input=setup(role) + statement + ";\n",
                            capture_output=True, text=True, timeout=10)
    if error:
        assert result.returncode and error in result.stderr, result.stderr
        return
    assert result.returncode == 0, result.stderr
    return result.stdout.strip()


@contextmanager
def held(statement):
    """Wait for the statement to finish but keep the writer's transaction open."""
    with subprocess.Popen(PSQL, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          text=True) as proc:
        proc.stdin.write(setup("app") + " BEGIN; " + statement + ";\n")
        proc.stdin.flush()
        assert proc.stdout.readline().strip(), "writer did not acquire lock"
        try:
            yield
        finally:
            proc.communicate("COMMIT;\n", timeout=10)
            assert proc.returncode == 0


actor = uuid4()
meta = '{"agent_name":"m1","agent_version":"1","model_name":"mock","model_provider":"local","model_params":{},"config_snapshot":{}}'


def user_input(c):
    return f"SELECT append_conversation_event('{c}',gen_random_uuid(),'USER_INPUT','{actor}','user','{{}}','question',NULL)"


def start(c, i):
    return sql(f"SELECT start_agent_run('{c}',gen_random_uuid(),gen_random_uuid(),'{meta}',NULL,NULL,'{{}}','{{}}',NULL,'{i}','{actor}','user')")


def event(r, kind, call, q=None):
    return f"SELECT append_agent_event('{r}','{q or uuid4()}','{kind}','{call}','{{}}','data','{actor}','agent')"


def contiguous(c):
    assert sql(f"SELECT min(seq_no)=1 AND max(seq_no)=count(*) FROM conversation_events WHERE conversation_id='{c}'") == "t"


c = sql(f"SELECT create_root_conversation(gen_random_uuid(),'{actor}','user')")
i = sql(user_input(c))
r = start(c, i)
sql(user_input(c), error="AT003")
sql(f"SELECT fork_conversation(gen_random_uuid(),'{c}','{i}','{actor}','user')", error="AT005")
sql(event(r, "TOOL_CALL", "first"))
sql(event(r, "ERROR", "first"))
retry = uuid4()
original = sql(event(r, "RETRY", "second", retry))
sql(event(r, "RETRY", "changed", retry), error="AT001")
seal = f"SELECT seal_agent_run('{r}',gen_random_uuid(),'cancelled','{{}}',NULL,'{actor}','user')"
sql(seal)
assert sql(event(r, "RETRY", "second", retry)) == original
sql(event(r, "ERROR", "second"), error="AT002")
assert sql(f"""SELECT array_agg(event_type ORDER BY step_no)=
 ARRAY['AGENT_STARTED','TOOL_CALL','ERROR','RETRY','AGENT_SEALED']
 AND min(step_no)=1 AND max(step_no)=5 AND bool_or(payload->>'outcome'='cancelled')
 FROM agent_events WHERE agent_run_id='{r}'""") == "t"
boundary = sql(f"SELECT end_conversation_block('{c}',gen_random_uuid(),'{actor}','user','{{}}','{i}')")
task = sql(f"""SELECT id,attempt_count FROM claim_archive_tasks('m1',100,60)
 WHERE agent_run_id='{r}'""", "archiver")
task_id, attempt = task.split("|")
with held(user_input(c)):
    branch = sql(f"SELECT fork_conversation(gen_random_uuid(),'{c}','{boundary}','{actor}','user')")
    sql(f"""SELECT record_archive_receipt('{task_id}','m1',{attempt},'test','v1',10,NULL,
        'COMPLIANCE',now()+interval '1 year')""", "archiver")
assert sql(f"SELECT status FROM v_agent_run_status WHERE agent_run_id='{r}'") == "ARCHIVED"
contiguous(c)
print("M1 cancellation, replay, fork and receipt under parent lock passed")

j = sql(user_input(branch))
run = start(branch, j)
with ThreadPoolExecutor(max_workers=8) as workers:
    writes = list(workers.map(lambda n: sql(event(run, "LLM_CALL", str(n))), range(32)))
    assert len(set(writes)) == 32
    end = f"SELECT end_conversation_block('{branch}',gen_random_uuid(),'{actor}','user','{{}}','{j}')"
    # Commit the seal while the competing requests contend for the same heads.
    with held(f"SELECT seal_agent_run('{run}',gen_random_uuid(),'completed','{{}}',NULL,'{actor}','user')"):
        late = workers.submit(sql, event(run, "ERROR", "late"), error="AT002")
        ending = workers.submit(sql, end)
        # Require both sessions to actually be waiting before releasing the seal.
        deadline = time.monotonic() + 1.5
        while subprocess.check_output(PSQL + ["-c", """SELECT count(*) FROM pg_stat_activity
                     WHERE datname=current_database() AND wait_event_type='Lock'
                     AND cardinality(pg_blocking_pids(pid))>0"""], text=True, timeout=3).strip() != "2":
            if time.monotonic() >= deadline:
                raise AssertionError("both contenders must overlap the sealing transaction")
            time.sleep(0.01)
    late.result()
    assert ending.result()
contiguous(branch)
assert sql(f"""SELECT count(*)=34 AND min(step_no)=1 AND max(step_no)=34
 AND max(step_no) FILTER(WHERE event_type='AGENT_SEALED')=34
 FROM agent_events WHERE agent_run_id='{run}'""") == "t"
print("M1 concurrent append, seal and block end passed")
