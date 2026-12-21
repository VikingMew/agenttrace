"""Check that DDL, public functions and verifier findings stay aligned with V1."""
import json
import re
from pathlib import Path

docs = Path("docs")
physical = (docs / "pg-schema-and-functions.md").read_text()
schema = Path("migrations/0001_schema_and_tables.sql").read_text()
assert schema.strip() == "\n".join(re.findall(r"```sql\n(.*?)```", physical, re.S)[:2]).strip()
contracts = dict(re.findall(r"^\| `(\w+)\((.*?)\)`", physical, re.M))
functions = dict(re.findall(r"CREATE FUNCTION agenttrace\.(\w+)\(([^)]*)\)", Path("migrations/0003_controlled_functions.sql").read_text()))
assert len(contracts) == 13
for name, params in contracts.items():
    assert len(params.split(",")) == len(functions[name].split(",")), name
protocol = (docs / "worm-archival-and-verification.md").read_text()
codes = re.findall(r"^\| `([A-Z_]+)`", protocol.split("核心异常码（")[1], re.M)
assert len(codes) == 10
for code in codes:
    for f in ["lib.rs","tests.rs"]:
        assert code in (Path("crates/agenttrace-verifier/src") / f).read_text(), (code, f)
for path in [Path("README.md"), *docs.glob("*.md")]:
    body = path.read_text()
    for example in re.findall(r"```json\n(.*?)```",body,re.S):
        json.loads(example)
    for link in re.findall(r"\]\(([^)]+)\)",body):
        if "://" in link:
            continue
        file, _, anchor = link.partition("#")
        target = path.parent / file if file else path
        assert target.is_file(), link
        if anchor:
            heads = re.findall("^#+ (.+)",target.read_text(),re.M)
            assert anchor in [re.sub(r"[^\w -]", "", h.lower()).replace(" ", "-") for h in heads], link
print("V1 DDL, 13 function arities, 10 verifier codes and documentation links checked")
