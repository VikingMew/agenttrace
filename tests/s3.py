"""Optional S3 transport test. Runs only against a loopback Moto instance."""
import json
import os
import subprocess
import time
import zipfile
from pathlib import Path

import boto3
from moto.server import ThreadedMotoServer

server = ThreadedMotoServer(ip_address="127.0.0.1", port=0)
server.start()
worker = None
try:
    host, port = server.get_host_and_port()
    endpoint = f"http://127.0.0.1:{port}"
    bucket = "agenttrace-integration"
    work = Path(os.environ["PGHOST"])
    cli = [os.environ.get("CARGO_TARGET_DIR", "target") + "/debug/agenttrace"]
    env = dict(os.environ, AWS_ACCESS_KEY_ID="test", AWS_SECRET_ACCESS_KEY="test",
               AWS_REGION="us-east-1", AWS_ENDPOINT_URL=endpoint, AWS_ENDPOINT_URL_S3=endpoint,
               AWS_EC2_METADATA_DISABLED="true", AGENTTRACE_BUCKET=bucket, NO_PROXY="127.0.0.1")
    client = boto3.client("s3", region_name="us-east-1", endpoint_url=endpoint,
                          aws_access_key_id="test", aws_secret_access_key="test")
    client.create_bucket(Bucket=bucket, ObjectLockEnabledForBucket=True)
    def query(sql):
        return subprocess.check_output(["psql", "-XAt", "-v", "ON_ERROR_STOP=1", "-c", sql], text=True).strip()
    query("CREATE ROLE worker_login LOGIN IN ROLE agenttrace_archiver; CREATE ROLE verifier_login LOGIN IN ROLE agenttrace_verifier")
    worker = subprocess.Popen(cli+["archiver","run","--retain-days","1","--alert-seconds","30"],
        env=dict(env,DATABASE_URL=env["DATABASE_URL"].replace("test_login@", "worker_login@")))
    for _ in range(60):
        assert worker.poll() is None
        if query("select count(*) from agenttrace.archive_outbox where state <> 'ARCHIVED'") == "0":
            break
        time.sleep(1)
    else:
        raise AssertionError("archive timeout")
    env["DATABASE_URL"] = env["DATABASE_URL"].replace("test_login@", "verifier_login@")
    version_count = len(client.list_object_versions(Bucket=bucket)["Versions"])
    assert version_count == int(query("select count(*) from agenttrace.seals")) > 0
    report = json.loads(subprocess.check_output(cli+["verify"],env=env))
    assert report == {"verdict":"VERIFIED","findings":[],"checked":version_count}, report
    branch = query("select id from agenttrace.conversations where parent_conversation_id is not null and exists(select from agenttrace.agent_runs where conversation_id=conversations.id) limit 1")
    path = work / "branch.zip"
    report = json.loads(subprocess.check_output(cli+["export","--conversation",branch,"--output",str(path)],env=env))
    with zipfile.ZipFile(path) as z:
        assert z.testzip() is None
        manifest = json.loads(z.read("manifest.json"))
        assert manifest["report"] == report and manifest["path"][-1] == branch
        assert len(manifest["path"]) == 2 and report["checked"] == 5
        assert b"raw-audit-canary" in z.read("report.html")
        assert all(name in z.namelist() for name in manifest["attachments"])
        assert any(z.getinfo(name).file_size == 256*1024 for name in manifest["attachments"] if name.endswith(".bin"))
    print(f"S3 transport verified {version_count} fixed versions, branch export verified",flush=True)
finally:
    if worker:
        worker.terminate()
        worker.wait(timeout=10)
    server.stop()
