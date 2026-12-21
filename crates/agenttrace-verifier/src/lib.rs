use agenttrace_core::{Finding, RawBytes, RawPayload, Report, TraceError, Verdict, canonical};
use agenttrace_pg::bundle;
use agenttrace_worm::WormStore;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{FromRow, PgPool};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::Write,
    path::Path,
};
use uuid::Uuid;

#[derive(Clone, Copy)]
pub enum Scope {
    Global,
    Root(Uuid),
    Conversation(Uuid),
    Run(Uuid),
}
pub struct Audit {
    pub report: Report,
    pub objects: BTreeMap<String, (String, Vec<u8>)>,
    pub path: Vec<Uuid>,
}
#[derive(FromRow)]
struct Receipt {
    object_key: String,
    worm_version_id: String,
    worm_bucket: String,
    retention_mode: String,
    retain_until: DateTime<Utc>,
    content_length: i64,
    entity_type: String,
    seal_event_id: Uuid,
    conversation_id: Uuid,
    agent_run_id: Option<Uuid>,
}
impl Audit {
    fn flag(&mut self, code: &str, location: impl ToString) {
        let weak = matches!(
            code,
            "NO_EVIDENCE" | "STORE_UNAVAILABLE" | "OPEN" | "MISSING_RECEIPT"
        );
        if !weak {
            self.report.verdict = Verdict::Mismatch
        } else if self.report.verdict == Verdict::Verified {
            self.report.verdict = Verdict::Unverifiable
        }
        self.report.findings.push(Finding {
            code: code.to_owned(),
            location: location.to_string(),
        });
    }
    fn structure(&mut self, key: &str, v: &Value) -> Result<()> {
        let run = v["entity_type"] == "agent_run";
        if let Some(events) = v["events"].as_array() {
            let summary = &v["seal_summary"];
            let (seq, first, last, head, tail) = if run {
                (
                    "step_no",
                    1,
                    summary["total_steps"].as_i64(),
                    "AGENT_STARTED",
                    "AGENT_SEALED",
                )
            } else {
                (
                    "seq_no",
                    summary["first_seq_no"].as_i64().unwrap_or_default(),
                    summary["last_seq_no"].as_i64(),
                    "USER_INPUT",
                    "CONVERSATION_BLOCK_ENDED",
                )
            };
            if events.first().is_none_or(|e| e["event_type"] != head)
                || events.last().is_none_or(|e| e["event_type"] != tail)
            {
                self.flag("UNEXPECTED_HEAD_OR_TAIL", key);
            }
            if last != first.checked_add(events.len() as i64 - 1)
                || events
                    .iter()
                    .enumerate()
                    .any(|(i, e)| e[seq].as_i64() != first.checked_add(i as i64))
                || (run
                    && (summary["first_step_no"] != 1
                        || summary["last_step_no"] != summary["total_steps"]))
            {
                self.flag("SEQUENCE_GAP_OR_DUPLICATE", key);
            }
            if !run {
                let refs = v["agent_run_refs"]
                    .as_array()
                    .context("missing references")?;
                if summary["agent_count"] != refs.len()
                    || summary["last_agent_run_id"]
                        != refs
                            .last()
                            .map_or(Value::Null, |r| r["agent_run_id"].clone())
                {
                    self.flag("LOWER_LAYER_VERSION_MISMATCH", key)
                }
            }
            for e in events {
                let raw = RawPayload {
                    payload: e["payload"].clone(),
                    raw: RawBytes::decode(e)?,
                };
                if raw.validate().is_err() {
                    self.flag("RAW_PARTS_OUT_OF_BOUNDS", &e["id"])
                }
            }
        } else {
            let mut n = Some(1);
            for b in v["block_refs"].as_array().context("missing blocks")? {
                if b["first_seq_no"].as_i64() != n {
                    self.flag("SEQUENCE_GAP_OR_DUPLICATE", key)
                }
                n = b["last_seq_no"].as_i64().and_then(|x| x.checked_add(1));
            }
            let e = &v["close_event"];
            if n != e["seq_no"].as_i64()
                || e["payload"]["total_events"] != e["seq_no"]
                || e["payload"]["last_seq_no"] != e["seq_no"]
            {
                self.flag("SEQUENCE_GAP_OR_DUPLICATE", key)
            }
        }
        Ok(())
    }
}
pub async fn verify(pool: &PgPool, store: &dyn WormStore, scope: Scope) -> Result<Audit> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let audit = inspect(&mut tx, store, scope).await?;
    tx.commit().await?;
    Ok(audit)
}
async fn inspect(
    db: &mut sqlx::PgConnection,
    store: &dyn WormStore,
    scope: Scope,
) -> Result<Audit> {
    let mut audit = Audit {
        report: Report {
            verdict: Verdict::Verified,
            findings: vec![],
            checked: 0,
        },
        objects: BTreeMap::new(),
        path: vec![],
    };
    // Ancestor segments are bounded by the actual fork, never by the current parent tip.
    let (root, conv, run) = match scope {
        Scope::Global => (None, None, None),
        Scope::Root(x) => (Some(x), None, None),
        Scope::Conversation(x) => (None, Some(x), None),
        Scope::Run(x) => (None, None, Some(x)),
    };
    let paths:Vec<(Uuid,Option<i64>,bool)>=sqlx::query_as("WITH RECURSIVE path AS (
 SELECT c.*,NULL::bigint cut,ARRAY[c.id] visited FROM agenttrace.conversations c
 WHERE ($1::uuid IS NULL OR c.root_conversation_id=$1) AND ($2::uuid IS NULL OR c.id=$2)
 AND ($3::uuid IS NULL OR EXISTS(SELECT FROM agenttrace.agent_runs WHERE id=$3 AND conversation_id=c.id))
 UNION ALL SELECT p.*,e.seq_no,h.visited||p.id FROM path h JOIN agenttrace.conversations p ON h.parent_conversation_id=p.id
 JOIN agenttrace.conversation_events e ON e.id=h.fork_after_event_id WHERE $2 IS NOT NULL AND NOT p.id=ANY(h.visited))
 SELECT h.id,cut,(CASE WHEN parent_conversation_id IS NULL THEN root_conversation_id=h.id ELSE EXISTS(
 SELECT FROM agenttrace.conversations p JOIN agenttrace.conversation_events e ON e.conversation_id=p.id
 WHERE p.id=h.parent_conversation_id AND p.root_conversation_id=h.root_conversation_id AND e.id=h.fork_after_event_id AND e.event_type='CONVERSATION_BLOCK_ENDED' AND NOT p.id=ANY(h.visited)) END)
 AND (redo_of_event_id IS NULL OR EXISTS(SELECT FROM agenttrace.conversation_events e WHERE e.id=h.redo_of_event_id AND e.conversation_id<>h.id AND e.event_type='CONVERSATION_BLOCK_ENDED' AND e.payload->>'first_seq_no'='1')) FROM path h ORDER BY cardinality(visited) DESC,h.id")
 .bind(root).bind(conv).bind(run).fetch_all(&mut *db).await?;
    let mut limits = HashMap::new();
    for (id, cut, ok) in paths {
        audit.path.push(id);
        limits.insert(id, cut);
        if !ok {
            audit.flag("BROKEN_FORK_OR_PARENT_REF", id)
        }
    }
    if limits.is_empty() {
        audit.flag("NO_EVIDENCE", "scope")
    }
    let ids = audit.path.clone();
    // Validate complete ancestry even in a single-run or global review.
    let cycles:Vec<Uuid>=sqlx::query_scalar("WITH RECURSIVE walk AS (
      SELECT id,parent_conversation_id,ARRAY[id] AS seen FROM agenttrace.conversations WHERE id=ANY($1)
      UNION ALL SELECT p.id,p.parent_conversation_id,w.seen||p.id FROM walk w
      JOIN agenttrace.conversations p ON p.id=w.parent_conversation_id WHERE NOT p.id=ANY(w.seen))
      SELECT DISTINCT id FROM walk WHERE parent_conversation_id=ANY(seen)").bind(&ids).fetch_all(&mut *db).await?;
    for id in cycles {
        audit.flag("BROKEN_FORK_OR_PARENT_REF", id);
    }

    let runs:Vec<(Uuid,Uuid,Option<i64>,String,bool)>=sqlx::query_as("SELECT h.id,h.conversation_id,m.seq_no,s.status,
 m.id IS NOT NULL AND (h.parent_agent_run_id IS NULL OR EXISTS(SELECT FROM agenttrace.conversation_events pm JOIN agenttrace.agent_events t ON t.agent_run_id=pm.agent_run_id
 WHERE pm.agent_run_id=h.parent_agent_run_id AND pm.conversation_id=m.conversation_id AND t.id=h.trigger_event_id AND pm.seq_no<m.seq_no
 AND NOT EXISTS(SELECT FROM agenttrace.conversation_events z WHERE z.conversation_id=m.conversation_id AND z.seq_no BETWEEN pm.seq_no AND m.seq_no AND z.event_type='CONVERSATION_BLOCK_ENDED')))
 FROM agenttrace.agent_runs h LEFT JOIN agenttrace.conversation_events m ON m.agent_run_id=h.id JOIN agenttrace.v_agent_run_status s ON s.agent_run_id=h.id
 WHERE h.conversation_id=ANY($1) AND ($2::uuid IS NULL OR h.id=$2)").bind(&ids).bind(run).fetch_all(&mut *db).await?;
    let mut selected = HashSet::new();
    for (r, c, n, status, valid) in runs {
        if limits[&c].is_some_and(|cut| n.is_some_and(|n| n > cut)) {
            continue;
        }
        selected.insert(r);
        if !valid {
            audit.flag("BROKEN_FORK_OR_PARENT_REF", r)
        }
        if status == "OPEN" {
            audit.flag("OPEN", r)
        }
    }
    if run.is_none() {
        for (id,status,tail) in sqlx::query_as::<_,(Uuid,String,bool)>("SELECT s.conversation_id,s.status,EXISTS(SELECT FROM agenttrace.conversation_events e JOIN agenttrace.conversation_events z USING(conversation_id) WHERE e.conversation_id=s.conversation_id AND z.event_type='CONVERSATION_CLOSED' AND e.seq_no>z.seq_no) FROM agenttrace.v_conversation_status s WHERE conversation_id=ANY($1)").bind(&ids).fetch_all(&mut *db).await?{
 if limits[&id].is_some(){continue}
 if status=="OPEN"{audit.flag("OPEN",id)}
 if tail{audit.flag("UNEXPECTED_HEAD_OR_TAIL",id)}
 }
    }
    let in_scope = |key: &str| -> bool {
        if matches!(scope, Scope::Global) {
            return true;
        }
        if let Some(r) = run {
            return key.ends_with(&format!("/agent_runs/{r}.json"));
        }
        let seg: Vec<_> = key.split('/').collect();
        let Some(c) = seg.get(2).and_then(|v| v.parse::<Uuid>().ok()) else {
            return false;
        };
        if conv == Some(c) || root == Some(c) {
            return true;
        }
        match limits.get(&c) {
            None => false,
            Some(None) => true,
            Some(Some(cut)) => match seg.get(3).copied() {
                Some("blocks") => seg
                    .get(4)
                    .and_then(|s| s.split_once('-'))
                    .and_then(|(_, s)| s.split_once('_'))
                    .and_then(|(s, _)| s.parse::<i64>().ok())
                    .is_some_and(|n| n <= *cut),
                Some("agent_runs") => seg
                    .get(4)
                    .and_then(|s| s.trim_end_matches(".json").parse().ok())
                    .is_some_and(|r: Uuid| selected.contains(&r)),
                _ => false,
            },
        }
    };
    let mut remote = HashMap::new();
    match store.list_versions("v1/conversations/").await {
        Ok(versions) => {
            // A missing child conversation cannot be discovered through a database tree walk.
            // Recover its root from fixed WORM block or close headers.
            let mut removed = HashSet::new();
            if let Some(target) = root {
                for v in &versions {
                    if in_scope(&v.key) || v.deleted || v.key.contains("/agent_runs/") {
                        continue;
                    }
                    match store.get_version(&v.key, &v.id).await {
                        Ok(bytes) => {
                            let header: Value = serde_json::from_slice(&bytes).unwrap_or_default();
                            if (header["conversation"]["root_conversation_id"]
                                == target.to_string()
                                || header["conversation_ref"]["root_conversation_id"]
                                    == target.to_string())
                                && let Some(c) = v.key.split('/').nth(2)
                            {
                                removed.insert(c.to_owned());
                            }
                        }
                        Err(_) => audit.flag("STORE_UNAVAILABLE", &v.key),
                    }
                }
            }
            for v in versions.into_iter().filter(|v| {
                in_scope(&v.key) || v.key.split('/').nth(2).is_some_and(|c| removed.contains(c))
            }) {
                let list = remote.entry(v.key.clone()).or_insert_with(Vec::new);
                list.push(v);
            }
        }
        Err(_) => {
            audit.flag("STORE_UNAVAILABLE", store.bucket());
            return Ok(audit);
        }
    }
    let mut receipts: HashMap<_, _> =
        sqlx::query_as::<_, Receipt>("SELECT * FROM agenttrace.archive_receipts")
            .fetch_all(&mut *db)
            .await?
            .into_iter()
            .filter(|r| in_scope(&r.object_key))
            .map(|r| (r.object_key.clone(), r))
            .collect();
    for s in bundle::seals(db)
        .await?
        .into_iter()
        .filter(|s| in_scope(&s.object_key))
    {
        let key = &s.object_key;
        let Some(r) = receipts.remove(key) else {
            audit.flag("MISSING_RECEIPT", key);
            continue;
        };
        if (
            r.entity_type,
            r.seal_event_id,
            r.conversation_id,
            r.agent_run_id,
        ) != (
            s.entity_type.clone(),
            s.seal_event_id,
            s.conversation_id,
            s.agent_run_id,
        ) || r.worm_bucket != store.bucket()
        {
            audit.flag("CONTENT_MISMATCH", key)
        }
        let versions = remote.remove(key).unwrap_or_default();
        if versions.len() > 1 {
            audit.flag("MULTIPLE_WORM_VERSIONS", key)
        }
        let id = r.worm_version_id;
        if id.is_empty() || id == "null" || !versions.iter().any(|v| v.id == id && !v.deleted) {
            audit.flag("MISSING_WORM_VERSION", key);
            continue;
        }
        match store.get_retention(key, &id).await {
            Ok(Some(x))
                if x.mode == r.retention_mode
                    && x.until >= r.retain_until
                    && x.until > Utc::now() => {}
            Ok(_) => audit.flag("RETENTION_POLICY_VIOLATION", key),
            Err(_) => audit.flag("STORE_UNAVAILABLE", key),
        }
        let Ok(bytes) = store.get_version(key, &id).await else {
            audit.flag("STORE_UNAVAILABLE", key);
            continue;
        };
        let current = match bundle::build(db, &s).await {
            Ok(v) => v,
            Err(e)
                if matches!(
                    e.downcast_ref::<TraceError>(),
                    Some(TraceError::WaitingDeps)
                ) =>
            {
                audit.flag("LOWER_LAYER_VERSION_MISMATCH", key);
                continue;
            }
            Err(e) if e.is::<sqlx::Error>() => return Err(e),
            Err(_) => {
                audit.flag("CONTENT_MISMATCH", key);
                continue;
            }
        };
        audit.structure(key, &current)?;
        if bytes.len() as i64 != r.content_length || canonical(current.clone())? != bytes {
            let archived: Value = serde_json::from_slice(&bytes).unwrap_or_default();
            if archived["block_refs"] != current["block_refs"]
                || archived["agent_run_refs"] != current["agent_run_refs"]
            {
                audit.flag("LOWER_LAYER_VERSION_MISMATCH", key)
            }
            audit.flag("CONTENT_MISMATCH", key)
        }
        audit.report.checked += 1;
        audit.objects.insert(key.clone(), (id, bytes));
    }
    for key in remote.keys() {
        audit.flag("ORPHAN_WORM_OBJECT", key)
    }
    for key in receipts.keys() {
        audit.flag("CONTENT_MISMATCH", key)
    }

    Ok(audit)
}

impl Audit {
    pub fn export(&self, path: &Path) -> Result<()> {
        use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};
        let mut manifest =
            json!({"bundle_version":1,"path":self.path,"objects":[],"report":self.report});
        let mut html = String::from(
            "<!doctype html><meta charset=utf-8><title>AgentTrace V1</title><style>body{max-width:80ch;margin:auto}pre{white-space:pre-wrap;overflow-wrap:anywhere}</style><h1>AgentTrace V1</h1>",
        );
        fn escape(s: &str) -> String {
            s.replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
        }
        html.push_str(&format!(
            "<pre>{}</pre>",
            escape(&serde_json::to_string_pretty(&self.report)?)
        ));
        let mut files = Vec::new();
        let mut attachments = Vec::new();
        for (key, (version, bytes)) in &self.objects {
            let index = files.len();
            let name = format!("bundles/{index}.json");
            let v: Value = serde_json::from_slice(bytes).unwrap_or_default();
            manifest["objects"].as_array_mut().unwrap().push(json!({"file":name,"object_key":key,"worm_version_id":version,
 "conversation":v["conversation"],"conversation_ref":v["conversation_ref"],"agent_run":v["agent_run"],"seal_summary":v["seal_summary"],"block_refs":v["block_refs"],"agent_run_refs":v["agent_run_refs"]}));
            let mut ndjson = Vec::new();
            for (offset, event) in v["events"]
                .as_array()
                .into_iter()
                .flatten()
                .chain(v.get("close_event"))
                .enumerate()
            {
                let mut row = event.clone();
                if let Ok(raw) = RawBytes::decode(event)
                    && let Some(data) = raw.bytes()
                {
                    // Never use untrusted archived strings directly as ZIP paths.
                    let id = event["id"]
                        .as_str()
                        .and_then(|s| s.parse::<Uuid>().ok())
                        .map(|u| u.to_string())
                        .unwrap_or_else(|| offset.to_string());
                    let path = format!("bundles/{index}/raw/{id}.bin");
                    row["raw_file"] = json!(path);
                    attachments.push((path, data.to_vec()));
                }
                if let Some(obj) = row.as_object_mut() {
                    obj.remove("raw_base64");
                }
                ndjson.extend(canonical(row)?);
                ndjson.push(b'\n');
            }
            attachments.push((format!("bundles/{index}/events.ndjson"), ndjson));
            files.push((name, bytes));
        }
        html.push_str(&format!(
            "<h2>Conversation path</h2><pre>{}</pre>",
            escape(&serde_json::to_string_pretty(&self.path)?)
        ));
        // Block sequence is authoritative. Insert each execution after its mount,
        // preserving its own step order even if database timestamps coincide.
        for id in &self.path {
            html.push_str(&format!("<h2>Conversation {id}</h2>"));
            let mut by_run = HashMap::new();
            let mut blocks = Vec::new();
            for item in manifest["objects"].as_array().unwrap() {
                let key = item["object_key"].as_str().unwrap();
                if !key.starts_with(&format!("v1/conversations/{id}/")) {
                    continue;
                }
                if let Some(run) = item["agent_run"]["id"].as_str() {
                    by_run.insert(run, item);
                } else {
                    blocks.push(item);
                }
            }
            let mut sections = Vec::new();
            for block in blocks {
                sections.push(block);
                if let Some(refs) = block["agent_run_refs"].as_array() {
                    for link in refs {
                        if let Some(run) =
                            link["agent_run_id"].as_str().and_then(|s| by_run.remove(s))
                        {
                            sections.push(run);
                        }
                    }
                }
            }
            let mut remaining: Vec<_> = by_run.into_iter().collect();
            remaining.sort_by_key(|(id, _)| *id);
            sections.extend(remaining.into_iter().map(|(_, v)| v));
            for item in sections {
                let key = item["object_key"].as_str().unwrap();
                let (version, bytes) = &self.objects[key];
                html.push_str(&format!(
                    "<h3>{}</h3><p>Version {}</p>",
                    escape(key),
                    escape(version)
                ));
                if let Ok(v) = serde_json::from_slice::<Value>(bytes) {
                    for field in [
                        "conversation_ref",
                        "conversation",
                        "agent_run",
                        "seal_summary",
                    ] {
                        if let Some(info) = v.get(field) {
                            html.push_str(&format!(
                                "<pre>{}</pre>",
                                escape(&serde_json::to_string_pretty(info)?)
                            ));
                        }
                    }
                    for e in v["events"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .chain(v.get("close_event"))
                    {
                        let mut summary = e.clone();
                        if let Some(m) = summary.as_object_mut() {
                            m.remove("raw_base64");
                        }
                        html.push_str(&format!(
                            "<h4>{}</h4><pre>{}</pre>",
                            escape(e["event_type"].as_str().unwrap_or_default()),
                            escape(&serde_json::to_string_pretty(&summary)?)
                        ));
                        if let Ok(raw) = RawBytes::decode(e)
                            && let Some(b) = raw.bytes()
                        {
                            if let Ok(text) = std::str::from_utf8(b) {
                                html.push_str(&format!("<pre>{}</pre>", escape(text)));
                            } else {
                                let dir = item["file"].as_str().unwrap().trim_end_matches(".json");
                                html.push_str(&format!(
                                    "<p>Binary · {} bytes · {}/raw/{}.bin</p>",
                                    b.len(),
                                    escape(dir),
                                    escape(e["id"].as_str().unwrap_or_default())
                                ));
                            }
                        }
                    }
                }
            }
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut zip = ZipWriter::new(options.open(path)?);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for (name, bytes) in files {
            zip.start_file(name, opts)?;
            zip.write_all(bytes)?;
        }
        manifest["attachments"] =
            json!(attachments.iter().map(|(file, _)| file).collect::<Vec<_>>());
        for (name, data) in attachments {
            zip.start_file(name, opts)?;
            zip.write_all(&data)?;
        }
        zip.start_file("manifest.json", opts)?;
        zip.write_all(&canonical(manifest)?)?;
        zip.start_file("report.html", opts)?;
        zip.write_all(html.as_bytes())?;
        zip.finish()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
