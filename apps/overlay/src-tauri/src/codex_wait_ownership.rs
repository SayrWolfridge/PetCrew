//! Bounded metadata-only projection joining sanitized RPC requests to WCT chains.
//! A process match is a candidate reference, never a request-to-thread correlation.

use crate::codex_request_trace::ALLOWED_METHODS;
use chrono::{DateTime, FixedOffset, NaiveDateTime, SecondsFormat, TimeZone, Utc};
use serde_json::{json, Value};
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

const MAX_REQUESTS: usize = 128;
const MAX_CHAINS: usize = 256;
const MAX_LINES: usize = 1027;
const MAX_BYTES: u64 = 4 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 16 * 1024;
const MAX_NODES: usize = 16;
const MAX_CANDIDATES_PER_REQUEST: usize = 16;
const MAX_OUTPUT_BYTES: usize = 512 * 1024;
// windows_sys::WctThreadType serializes as 8.
const WCT_THREAD_TYPE: i64 = 8;

fn uuid_valid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

fn process_key_pid(key: &str) -> Option<u32> {
    if key.len() > 64 {
        return None;
    }
    let mut parts = key.split(':');
    if parts.next()? != "pid" {
        return None;
    }
    let pid = parts.next()?.parse::<u32>().ok()?;
    let uuid = parts.next()?;
    if pid == 0 || !uuid_valid(uuid) || parts.next().is_some() {
        return None;
    }
    Some(pid)
}

fn value_u32(v: &Value, key: &str) -> Option<u32> {
    v.get(key)?.as_u64().and_then(|n| u32::try_from(n).ok())
}

fn normalize_time(value: &str) -> Option<DateTime<Utc>> {
    if value.len() > 64 || !value.is_ascii() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(value) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Some(inner) = value
        .strip_prefix("/Date(")
        .and_then(|s| s.strip_suffix(")/"))
    {
        let end = inner
            .char_indices()
            .find_map(|(i, c)| (c == '+' || c == '-').then_some(i))
            .unwrap_or(inner.len());
        let millis = inner[..end].parse::<i64>().ok()?;
        return DateTime::from_timestamp_millis(millis);
    }
    // CIM_DATETIME: YYYYMMDDHHMMSS.ffffff(+|-)MMM, where MMM is offset minutes.
    if value.len() == 25 && &value[14..15] == "." {
        let base = NaiveDateTime::parse_from_str(&value[..21], "%Y%m%d%H%M%S%.f").ok()?;
        let sign = value.as_bytes()[21] as char;
        if !matches!(sign, '+' | '-') {
            return None;
        }
        let offset_text = &value[22..];
        let minutes = offset_text.parse::<i32>().ok()? * if sign == '-' { -1 } else { 1 };
        let offset = FixedOffset::east_opt(minutes.checked_mul(60)?)?;
        return offset
            .from_local_datetime(&base)
            .single()
            .map(|d| d.with_timezone(&Utc));
    }
    None
}

fn normalized_birth(tree: &Value, pid: u32) -> Option<DateTime<Utc>> {
    let rows = tree.as_array()?;
    let mut found = rows
        .iter()
        .filter(|row| value_u32(row, "ProcessId") == Some(pid));
    let row = found.next()?;
    if found.next().is_some() {
        return None;
    }
    normalize_time(row.get("CreationDate")?.as_str()?)
}

fn duplicate_pid(tree: &Value, pid: u32) -> bool {
    tree.as_array().is_some_and(|rows| {
        rows.iter()
            .filter(|row| value_u32(row, "ProcessId") == Some(pid))
            .take(2)
            .count()
            > 1
    })
}

fn birth_for(tree: &Value, pid: u32) -> Option<String> {
    normalized_birth(tree, pid).map(|dt| dt.to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn add_gap(gaps: &mut Vec<String>, code: &str) {
    if gaps.len() < 32 && !gaps.iter().any(|g| g == code) {
        gaps.push(code.into());
    }
}

fn read_wait_chains(path: &Path, app_pid: Option<u32>) -> (Vec<Value>, Vec<String>, Value) {
    let mut chains = Vec::new();
    let mut gaps = Vec::new();
    let mut examined = 0usize;
    let mut failed = 0usize;
    let mut no_dependency = 0usize;
    let Some(pid) = app_pid else {
        return (
            chains,
            vec!["app_server_pid_unavailable".into()],
            json!({"examined":0,"failed":0,"no_dependency_observed":0}),
        );
    };
    let Ok(file) = File::open(path) else {
        return (
            chains,
            vec!["wait_journal_unavailable".into()],
            json!({"examined":0,"failed":0,"no_dependency_observed":0}),
        );
    };
    let mut bytes = 0u64;
    let mut started_pid = None;
    let mut invalidated = false;
    let mut finished = false;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut count = 0usize;
    loop {
        line.clear();
        let read = match (&mut reader)
            .take((MAX_LINE_BYTES + 1) as u64)
            .read_until(b'\n', &mut line)
        {
            Ok(n) => n,
            Err(_) => {
                add_gap(&mut gaps, "wait_journal_read_failed");
                break;
            }
        };
        if read == 0 {
            break;
        }
        count += 1;
        bytes = bytes.saturating_add(read as u64);
        if bytes > MAX_BYTES {
            add_gap(&mut gaps, "wait_journal_byte_limit");
            break;
        }
        if count > MAX_LINES {
            add_gap(&mut gaps, "wait_journal_line_limit");
            break;
        }
        if line.len() > MAX_LINE_BYTES {
            add_gap(&mut gaps, "wait_journal_line_limit");
            break;
        }
        let is_complete_line = line.ends_with(b"\n");
        if !is_complete_line {
            // The collector flushes each record; only a final unfinished record is recoverable as a gap.
            add_gap(&mut gaps, "wait_journal_partial_final_line");
            break;
        }
        let record: Value = match serde_json::from_slice(&line) {
            Ok(v) => v,
            Err(_) => {
                add_gap(&mut gaps, "wait_journal_malformed_record");
                continue;
            }
        };
        match record.get("event").and_then(Value::as_str) {
            Some("started") => {
                let observed = value_u32(&record, "process_id");
                if started_pid.is_some() || invalidated || finished || observed != Some(pid) {
                    add_gap(&mut gaps, "wait_journal_duplicate_or_mismatched_start");
                    started_pid = None;
                    chains.clear();
                    invalidated = true;
                } else {
                    started_pid = observed;
                }
            }
            Some("thread") if started_pid == Some(pid) && !finished && !invalidated => {
                examined = examined.saturating_add(1);
                let waiter_tid = value_u32(&record, "owner_thread_id").filter(|n| *n > 0);
                let success = record
                    .get("query_succeeded")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let raw_nodes = record
                    .get("nodes")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if raw_nodes.len() > MAX_NODES {
                    add_gap(&mut gaps, "wait_node_limit");
                }
                let nodes: Vec<Value> = raw_nodes
                    .iter()
                    .take(MAX_NODES)
                    .map(|node| {
                        let mut out = json!({
                            "object_type": node.get("object_type").and_then(Value::as_i64),
                            "object_status": node.get("object_status").and_then(Value::as_i64),
                        });
                        if node.get("object_type").and_then(Value::as_i64) == Some(WCT_THREAD_TYPE)
                        {
                            if let Some(n) = value_u32(node, "process_id") {
                                out["process_id"] = json!(n);
                            }
                            if let Some(n) = value_u32(node, "thread_id") {
                                out["thread_id"] = json!(n);
                            }
                        }
                        if let Some(n) = value_u32(node, "wait_ms") {
                            out["wait_ms"] = json!(n);
                        }
                        out
                    })
                    .collect();
                if !success {
                    failed = failed.saturating_add(1);
                }
                let root_only = success
                    && nodes.len() == 1
                    && nodes[0]["object_type"].as_i64() == Some(WCT_THREAD_TYPE)
                    && value_u32(&nodes[0], "process_id") == Some(pid)
                    && value_u32(&nodes[0], "thread_id") == waiter_tid;
                if root_only {
                    no_dependency = no_dependency.saturating_add(1);
                    continue;
                }
                if chains.len() >= MAX_CHAINS {
                    add_gap(&mut gaps, "wait_chain_output_limit");
                    continue;
                }
                let mut owners = Vec::new();
                let well_formed = success
                    && nodes.len() >= 3
                    && nodes.first().is_some_and(|n| {
                        n["object_type"].as_i64() == Some(WCT_THREAD_TYPE)
                            && value_u32(n, "process_id") == Some(pid)
                            && value_u32(n, "thread_id") == waiter_tid
                    })
                    && nodes.len() % 2 == 1
                    && nodes.iter().enumerate().all(|(i, n)| {
                        if i % 2 == 0 {
                            n["object_type"].as_i64() == Some(WCT_THREAD_TYPE)
                                && value_u32(n, "process_id").is_some_and(|n| n > 0)
                                && value_u32(n, "thread_id").is_some_and(|n| n > 0)
                        } else {
                            n["object_type"]
                                .as_i64()
                                .is_some_and(|t| (1..=12).contains(&t) && t != 8 && t != 10)
                        }
                    });
                if !success {
                    add_gap(&mut gaps, "wait_query_failed");
                } else if !well_formed {
                    add_gap(
                        &mut gaps,
                        if nodes.len() == 2 {
                            "wait_owner_chain_incomplete"
                        } else {
                            "wait_node_order_or_waiter_mismatch"
                        },
                    );
                }
                if well_formed {
                    for node in nodes.iter().skip(2).step_by(2) {
                        owners.push(
                            json!({"process_id":node["process_id"],"thread_id":node["thread_id"]}),
                        );
                    }
                }
                chains.push(json!({
                    "evidence_source": "windows_wct",
                    "waiter_process_id": pid,
                    "waiter_thread_id": waiter_tid,
                    "query_succeeded": success,
                    "cycle": record.get("cycle").and_then(Value::as_bool).unwrap_or(false),
                    "nodes": nodes,
                    "owners": owners,
                    "status": if !success { "query_failed" } else if well_formed { "observed" } else { "owner_unavailable" }
                }));
            }
            Some("finished") if started_pid == Some(pid) && !invalidated => {
                finished = true;
                if record.get("truncated").and_then(Value::as_bool) == Some(true) {
                    add_gap(&mut gaps, "wait_capture_truncated");
                }
                if record.get("error").is_some_and(|v| !v.is_null()) {
                    add_gap(&mut gaps, "wait_capture_error");
                }
            }
            Some("finished") => {
                add_gap(&mut gaps, "wait_finished_before_start_or_invalid_context");
                finished = true;
                invalidated = true;
                started_pid = None;
                chains.clear();
            }
            _ => add_gap(&mut gaps, "wait_journal_unexpected_record"),
        }
    }
    if started_pid.is_none() {
        add_gap(&mut gaps, "wait_journal_missing_start");
    }
    if !finished {
        add_gap(&mut gaps, "wait_journal_incomplete");
    }
    (
        chains,
        gaps,
        json!({"examined":examined,"failed":failed,"no_dependency_observed":no_dependency}),
    )
}

pub(crate) fn project(
    request: Option<&Value>,
    tree: &Value,
    app_server_pid: Option<u32>,
    journal: &Path,
) -> Value {
    let (mut chains, mut gaps, summary) = read_wait_chains(journal, app_server_pid);
    for chain in &mut chains {
        if let Some(owners) = chain.get_mut("owners").and_then(Value::as_array_mut) {
            for owner in owners {
                if let Some(pid) = value_u32(owner, "process_id") {
                    let birth = birth_for(tree, pid);
                    owner["process_identity_status"] = json!(if birth.is_some() {
                        "snapshot_observed"
                    } else {
                        "unavailable"
                    });
                    if birth.is_none() {
                        add_gap(&mut gaps, "wait_owner_birth_unavailable");
                    }
                    owner["process_birth"] = birth.map(Value::String).unwrap_or(Value::Null);
                    if duplicate_pid(tree, pid) {
                        add_gap(&mut gaps, "process_identity_ambiguous");
                    }
                }
            }
        }
    }
    if request.is_none() {
        add_gap(&mut gaps, "request_projection_unavailable");
    }
    let pending = request
        .and_then(|v| v.get("pending"))
        .and_then(Value::as_array);
    let request_gap = request
        .and_then(|v| v.get("gap"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut requests = Vec::new();
    if let Some(rows) = pending {
        if rows.len() > MAX_REQUESTS {
            add_gap(&mut gaps, "request_output_limit");
        }
        for row in rows.iter().take(MAX_REQUESTS) {
            let method = row.get("method").and_then(Value::as_str).unwrap_or("");
            let key = row.get("request_key").and_then(Value::as_str).unwrap_or("");
            let received_at = row
                .get("received_at")
                .and_then(Value::as_str)
                .filter(|s| s.len() <= 64)
                .and_then(normalize_time);
            let key_valid = key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit());
            let pid = value_u32(row, "handling_pid");
            let process_key = row.get("process_key").and_then(Value::as_str);
            let process_pid = process_key.and_then(process_key_pid);
            let mut process_birth = pid
                .filter(|p| process_pid == Some(*p))
                .and_then(|p| normalized_birth(tree, p));
            let process_identity_ambiguous = pid.is_some_and(|p| duplicate_pid(tree, p));
            if process_identity_ambiguous {
                add_gap(&mut gaps, "process_identity_ambiguous");
            }
            if !ALLOWED_METHODS.contains(&method) || !key_valid {
                add_gap(&mut gaps, "request_record_malformed");
                continue;
            }
            let Some(request_time) = received_at else {
                add_gap(&mut gaps, "request_timestamp_invalid");
                continue;
            };
            let mut generation_mismatch = false;
            if process_birth
                .as_ref()
                .is_some_and(|birth| request_time < *birth)
            {
                generation_mismatch = true;
                process_birth = None;
                add_gap(&mut gaps, "request_process_generation_mismatch");
            }
            let process_identity_valid = pid == app_server_pid
                && process_pid == pid
                && process_birth.is_some()
                && !process_identity_ambiguous
                && !generation_mismatch;
            if process_pid.is_none() || process_pid != pid {
                add_gap(&mut gaps, "request_process_key_invalid");
            }
            if process_birth.is_none() && !process_identity_ambiguous {
                add_gap(&mut gaps, "request_process_birth_unavailable");
            }
            let candidate_matches = |c: &&Value| {
                process_identity_valid
                    && c.get("waiter_process_id").and_then(Value::as_u64) == pid.map(u64::from)
                    && c.get("status").and_then(Value::as_str) != Some("query_failed")
                    && c.get("nodes")
                        .and_then(Value::as_array)
                        .is_some_and(|n| n.len() >= 2)
            };
            let candidate_count = if !process_identity_valid {
                0
            } else {
                chains.iter().filter(candidate_matches).count()
            };
            if candidate_count > MAX_CANDIDATES_PER_REQUEST {
                add_gap(&mut gaps, "candidate_reference_limit");
            }
            let candidates: Vec<Value> = if !process_identity_valid {
                Vec::new()
            } else {
                chains.iter().filter(candidate_matches).take(MAX_CANDIDATES_PER_REQUEST)
                    .map(|c| json!({"waiter_process_id":c["waiter_process_id"],"waiter_thread_id":c["waiter_thread_id"]})).collect()
            };
            requests.push(json!({
                "evidence_source": "sanitized_rpc_trace",
                "process_identity_source": "snapshot_process_inventory",
                "method": method,
                "request_key": key,
                "received_at": request_time.to_rfc3339_opts(SecondsFormat::Millis, true),
                "handling_pid": pid,
                "connection_id": value_u32(row, "connection_id"),
                "process_key_valid": process_pid.is_some() && process_pid == pid,
                "handling_process_birth": process_birth.map(|dt| dt.to_rfc3339_opts(SecondsFormat::Millis, true)),
                "generation_mismatch": generation_mismatch,
                "process_identity_ambiguous": process_identity_ambiguous,
                "process_identity_valid": process_identity_valid,
                "request_to_wait_status": "unavailable",
                "wait_gap": "missing_explicit_request_thread_link",
                "candidate_waiters": candidates,
                "candidate_waiter_count": candidate_count,
                "candidate_waiters_truncated": candidate_count.saturating_sub(MAX_CANDIDATES_PER_REQUEST)
            }));
        }
    } else {
        add_gap(&mut gaps, "request_pending_missing");
    }
    if request_gap {
        add_gap(&mut gaps, "request_trace_gap");
    }
    let mut output = json!({"version":1,"requests":requests,"wait_chains":chains,"wait_summary":summary,"gaps":gaps,"termination_authorized":false});
    while serde_json::to_vec(&output).map_or(true, |bytes| bytes.len() > MAX_OUTPUT_BYTES) {
        let Some(chains) = output.get_mut("wait_chains").and_then(Value::as_array_mut) else {
            break;
        };
        if chains.pop().is_none() {
            break;
        }
        let remaining = output
            .get("wait_chains")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let Some(requests) = output.get_mut("requests").and_then(Value::as_array_mut) {
            for request in requests {
                let total = request
                    .get("candidate_waiter_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if let Some(candidates) = request
                    .get_mut("candidate_waiters")
                    .and_then(Value::as_array_mut)
                {
                    candidates.retain(|candidate| {
                        remaining.iter().any(|chain| {
                            chain.get("waiter_process_id") == candidate.get("waiter_process_id")
                                && chain.get("waiter_thread_id")
                                    == candidate.get("waiter_thread_id")
                        })
                    });
                    request["candidate_waiters_truncated"] =
                        json!(total.saturating_sub(candidates.len() as u64));
                }
            }
        }
        if let Some(gaps) = output.get_mut("gaps").and_then(Value::as_array_mut) {
            let code = json!("wait_graph_output_byte_limit");
            if !gaps.contains(&code) && gaps.len() < 32 {
                gaps.push(code);
            }
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[cfg(windows)]
    fn serialized_thread_type_matches_current_windows_sdk() {
        assert_eq!(
            WCT_THREAD_TYPE,
            windows_sys::Win32::System::Diagnostics::Debug::WctThreadType as i64
        );
    }
    #[test]
    fn cim_birth_preserves_microseconds_and_zone_for_generation_checks() {
        assert_eq!(
            normalize_time("20261112120000.987654+180"),
            normalize_time("2026-11-12T09:00:00.987654Z")
        );
        assert!(normalize_time("20261112120000.987654*180").is_none());
        let p = temp_file();
        write_wct(&p, &[start(42), finish()]);
        let req = request(
            &"a".repeat(64),
            42,
            "pid:42:01234567-89ab-4cde-8fab-0123456789ab",
        );
        // The request is at10:00:00Z; this process starts later in the same second.
        let out = project(
            Some(&req),
            &tree(42, "20261112100000.000001+000"),
            Some(42),
            &p,
        );
        assert_eq!(out["requests"][0]["generation_mismatch"], true);
        fs::remove_file(p).unwrap();
    }
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_file() -> std::path::PathBuf {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!("petcrew-wait-ownership-{n}.jsonl"));
        fs::write(&p, "").unwrap();
        p
    }
    fn request(key: &str, pid: u32, process_key: &str) -> Value {
        json!({"gap":false,"pending":[{"method":"getAuthStatus","request_key":key,"received_at":"2026-11-12T10:00:00Z","handling_pid":pid,"connection_id":0,"process_key":process_key}]})
    }
    fn tree(pid: u32, birth: &str) -> Value {
        json!([{"ProcessId":pid,"ParentProcessId":1,"Name":"codex.exe","CreationDate":birth,"CommandLine":"SECRET"}])
    }
    fn write_wct(path: &Path, records: &[Value]) {
        let mut s = records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        s.push('\n');
        fs::write(path, s).unwrap();
    }
    fn start(pid: u32) -> Value {
        json!({"event":"started","process_id":pid,"total_threads":1})
    }
    fn thread(tid: u32, nodes: Value) -> Value {
        json!({"event":"thread","owner_thread_id":tid,"query_succeeded":true,"cycle":false,"nodes":nodes,"waits":[]})
    }
    fn thread_node(pid: u32, tid: u32) -> Value {
        json!({"object_type":8,"object_status":1,"process_id":pid,"thread_id":tid,"wait_ms":300})
    }
    fn finish() -> Value {
        json!({"event":"finished","elapsed_ms":1,"truncated":false,"error":null})
    }

    #[test]
    fn request_to_wait_stays_unavailable_with_candidate_process_reference() {
        let p = temp_file();
        write_wct(
            &p,
            &[
                start(42),
                thread(
                    7,
                    json!([thread_node(42, 7), {"object_type":3,"object_status":1}, thread_node(9, 11)]),
                ),
                finish(),
            ],
        );
        let out = project(
            Some(&request(
                &"a".repeat(64),
                42,
                "pid:42:01234567-89ab-4cde-8fab-0123456789ab",
            )),
            &tree(42, "2026-11-11T09:00:00Z"),
            Some(42),
            &p,
        );
        assert_eq!(out["requests"][0]["request_to_wait_status"], "unavailable");
        assert_eq!(
            out["requests"][0]["wait_gap"],
            "missing_explicit_request_thread_link"
        );
        assert_eq!(
            out["requests"][0]["candidate_waiters"][0]["waiter_thread_id"],
            7
        );
        assert_eq!(out["termination_authorized"], false);
        let _ = fs::remove_file(p);
    }
    #[test]
    fn preserves_mutex_node_and_owner_tid_birth() {
        let p = temp_file();
        write_wct(
            &p,
            &[
                start(42),
                thread(
                    7,
                    json!([
                        thread_node(42, 7),
                        {"object_type":3,"object_status":1,"process_id":999,"thread_id":999,"wait_ms":300},
                        thread_node(9, 11)
                    ]),
                ),
                finish(),
            ],
        );
        let out = project(
            None,
            &json!([{"ProcessId":9,"CreationDate":"2026-11-11T08:00:00Z"}]),
            Some(42),
            &p,
        );
        assert_eq!(out["wait_chains"][0]["nodes"][1]["object_type"], 3);
        assert_eq!(out["wait_chains"][0]["owners"].as_array().unwrap().len(), 1);
        assert_eq!(out["wait_chains"][0]["owners"][0]["thread_id"], 11);
        assert_eq!(
            out["wait_chains"][0]["owners"][0]["process_birth"],
            "2026-11-11T08:00:00.000Z"
        );
        let _ = fs::remove_file(p);
    }
    #[test]
    fn malformed_process_key_does_not_join_generation() {
        let p = temp_file();
        write_wct(&p, &[start(42), finish()]);
        let out = project(
            Some(&request(&"b".repeat(64), 42, "pid:42:not-a-uuid")),
            &tree(42, "2026-11-11T09:00:00Z"),
            Some(42),
            &p,
        );
        assert_eq!(out["requests"][0]["process_key_valid"], false);
        assert!(out["requests"][0]["handling_process_birth"].is_null());
        let _ = fs::remove_file(p);
    }
    #[test]
    fn pid_reuse_request_before_birth_has_no_current_generation_candidate() {
        let p = temp_file();
        write_wct(&p, &[start(42), thread(8, json!([])), finish()]);
        let out = project(
            Some(&request(
                &"c".repeat(64),
                42,
                "pid:42:01234567-89ab-4cde-8fab-0123456789ab",
            )),
            &tree(42, "2026-11-13T09:00:00Z"),
            Some(42),
            &p,
        );
        assert!(out["requests"][0]["handling_process_birth"].is_null());
        assert_eq!(out["requests"][0]["generation_mismatch"], true);
        assert!(out["requests"][0]["candidate_waiters"]
            .as_array()
            .unwrap()
            .is_empty());
        assert_eq!(out["requests"][0]["request_to_wait_status"], "unavailable");
        let _ = fs::remove_file(p);
    }
    #[test]
    fn multiple_waiters_remain_candidates_not_a_singleton_join() {
        let p = temp_file();
        write_wct(
            &p,
            &[
                start(42),
                thread(
                    8,
                    json!([thread_node(42, 8), {"object_type":3,"object_status":1}]),
                ),
                thread(
                    9,
                    json!([thread_node(42, 9), {"object_type":3,"object_status":1}]),
                ),
                finish(),
            ],
        );
        let out = project(
            Some(&request(
                &"d".repeat(64),
                42,
                "pid:42:01234567-89ab-4cde-8fab-0123456789ab",
            )),
            &tree(42, "2026-11-11T09:00:00Z"),
            Some(42),
            &p,
        );
        assert_eq!(
            out["requests"][0]["candidate_waiters"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let _ = fs::remove_file(p);
    }
    #[test]
    fn malformed_line_keeps_completed_records_and_adds_gap() {
        let p = temp_file();
        write_wct(
            &p,
            &[
                start(42),
                thread(
                    8,
                    json!([thread_node(42, 8), {"object_type":3,"object_status":1}]),
                ),
            ],
        );
        let mut s = fs::read_to_string(&p).unwrap();
        s.push_str("{bad}\n");
        fs::write(&p, s).unwrap();
        let out = project(None, &tree(42, "2026-11-11T09:00:00Z"), Some(42), &p);
        assert_eq!(out["wait_chains"].as_array().unwrap().len(), 1);
        assert!(out["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g == "wait_journal_malformed_record"));
        let _ = fs::remove_file(p);
    }
    #[test]
    fn partial_final_line_keeps_prefix_and_reports_incomplete() {
        let p = temp_file();
        write_wct(
            &p,
            &[
                start(42),
                thread(
                    8,
                    json!([thread_node(42, 8), {"object_type":3,"object_status":1}]),
                ),
            ],
        );
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(b"{\"event\":\"thread").unwrap();
        let out = project(None, &tree(42, "2026-11-11T09:00:00Z"), Some(42), &p);
        assert_eq!(out["wait_chains"].as_array().unwrap().len(), 1);
        assert!(out["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g == "wait_journal_partial_final_line"));
        let _ = fs::remove_file(p);
    }
    #[test]
    fn missing_request_and_journal_are_explicit_gaps() {
        let p = temp_file();
        let _ = fs::remove_file(&p);
        let out = project(None, &Value::Array(vec![]), Some(42), &p);
        assert!(out["gaps"]
            .as_array()
            .unwrap()
            .contains(&json!("request_projection_unavailable")));
        assert!(out["gaps"]
            .as_array()
            .unwrap()
            .contains(&json!("wait_journal_unavailable")));
    }
    #[test]
    fn request_and_chain_limits_are_bounded() {
        let p = temp_file();
        let mut records = vec![start(42)];
        records.extend((0..1025).map(|i| thread(i + 1, json!([]))));
        records.push(finish());
        write_wct(&p, &records);
        let requests=(0..129).map(|i|json!({"method":"getAuthStatus","request_key":format!("{:064x}",i),"received_at":"2026-11-12T10:00:00Z","handling_pid":42,"process_key":"pid:42:01234567-89ab-4cde-8fab-0123456789ab"})).collect::<Vec<_>>();
        let out = project(
            Some(&json!({"gap":false,"pending":requests})),
            &tree(42, "2026-11-11T09:00:00Z"),
            Some(42),
            &p,
        );
        assert_eq!(out["wait_chains"].as_array().unwrap().len(), MAX_CHAINS);
        assert_eq!(out["wait_summary"]["examined"], 1025);
        assert!(out["gaps"]
            .as_array()
            .unwrap()
            .contains(&json!("wait_chain_output_limit")));
        assert!(out["requests"].as_array().unwrap().len() <= MAX_REQUESTS);
        assert!(out["gaps"]
            .as_array()
            .unwrap()
            .contains(&json!("request_output_limit")));
        let _ = fs::remove_file(p);
    }
    #[test]
    fn arbitrary_names_and_secrets_are_ignored() {
        let p = temp_file();
        write_wct(
            &p,
            &[
                start(42),
                json!({"event":"thread","owner_thread_id":8,"query_succeeded":true,"cycle":false,"object_name":"SECRET","address":"SECRET","nodes":[{"object_type":3,"object_status":1,"process_id":9,"thread_id":11,"wait_ms":2,"object_name":"SECRET"}],"waits":[]}),
                finish(),
            ],
        );
        let out = project(
            Some(&request(
                &"e".repeat(64),
                42,
                "pid:42:01234567-89ab-4cde-8fab-0123456789ab",
            )),
            &tree(42, "2026-11-11T09:00:00Z"),
            Some(42),
            &p,
        );
        let text = out.to_string();
        assert!(!text.contains("SECRET"));
        assert!(!text.contains("object_name"));
        assert!(!text.contains("CommandLine"));
        let _ = fs::remove_file(p);
    }

    #[test]
    fn solitary_waiter_node_is_not_reported_as_its_own_owner() {
        let p = temp_file();
        write_wct(
            &p,
            &[start(42), thread(7, json!([thread_node(42, 7)])), finish()],
        );
        let out = project(None, &tree(42, "2026-11-11T09:00:00Z"), Some(42), &p);
        assert!(out["wait_chains"].as_array().unwrap().is_empty());
        assert_eq!(out["wait_summary"]["no_dependency_observed"], 1);
        let _ = fs::remove_file(p);
    }

    #[test]
    fn missing_object_type_and_zero_owner_identity_withhold_owners() {
        for bad_nodes in [
            json!([thread_node(42,7),{"object_status":6},thread_node(9,11)]),
            json!([thread_node(42,7),{"object_type":3,"object_status":6},thread_node(0,0)]),
        ] {
            let p = temp_file();
            write_wct(&p, &[start(42), thread(7, bad_nodes), finish()]);
            let out = project(None, &tree(42, "2026-11-11T09:00:00Z"), Some(42), &p);
            assert_eq!(out["wait_chains"][0]["status"], "owner_unavailable");
            assert!(out["wait_chains"][0]["owners"]
                .as_array()
                .unwrap()
                .is_empty());
            assert_eq!(out["termination_authorized"], false);
            fs::remove_file(p).unwrap();
        }
    }

    #[test]
    fn single_root_thread_is_aggregate_no_dependency_not_a_wait_chain() {
        let p = temp_file();
        write_wct(
            &p,
            &[start(42), thread(7, json!([thread_node(42, 7)])), finish()],
        );
        let out = project(None, &tree(42, "2026-11-11T09:00:00Z"), Some(42), &p);
        assert!(out["wait_chains"].as_array().unwrap().is_empty());
        assert_eq!(out["wait_summary"]["examined"], 1);
        assert_eq!(out["wait_summary"]["no_dependency_observed"], 1);
        let _ = fs::remove_file(p);
    }

    #[test]
    fn failed_query_preserves_typed_nodes_but_withholds_owners() {
        let p = temp_file();
        let failed = json!({"event":"thread","owner_thread_id":7,"query_succeeded":false,"win32_error":5,"cycle":false,"nodes":[thread_node(42,7),{"object_type":3,"object_status":1},thread_node(9,11)],"waits":[]});
        write_wct(&p, &[start(42), failed, finish()]);
        let out = project(None, &tree(42, "2026-11-11T09:00:00Z"), Some(42), &p);
        assert_eq!(out["wait_chains"][0]["nodes"].as_array().unwrap().len(), 3);
        assert!(out["wait_chains"][0]["owners"]
            .as_array()
            .unwrap()
            .is_empty());
        assert!(out["gaps"]
            .as_array()
            .unwrap()
            .contains(&json!("wait_query_failed")));
        let _ = fs::remove_file(p);
    }

    #[test]
    fn second_started_record_invalidates_prior_context() {
        let p = temp_file();
        write_wct(
            &p,
            &[
                start(42),
                thread(7, json!([thread_node(42, 7)])),
                start(42),
                thread(8, json!([thread_node(42, 8)])),
                finish(),
            ],
        );
        let out = project(None, &tree(42, "2026-11-11T09:00:00Z"), Some(42), &p);
        assert!(out["wait_chains"].as_array().unwrap().is_empty());
        assert!(out["gaps"]
            .as_array()
            .unwrap()
            .contains(&json!("wait_journal_duplicate_or_mismatched_start")));
        let _ = fs::remove_file(p);
    }

    #[test]
    fn duplicate_pid_makes_birth_unknown_and_request_predating_birth_has_no_candidates() {
        let p = temp_file();
        write_wct(
            &p,
            &[start(42), thread(7, json!([thread_node(42, 7)])), finish()],
        );
        let req = request(
            &"f".repeat(64),
            42,
            "pid:42:01234567-89ab-4cde-8fab-0123456789ab",
        );
        let duplicate_tree = json!([
            {"ProcessId":42,"CreationDate":"2026-11-11T09:00:00Z"},
            {"ProcessId":42,"CreationDate":"2026-11-11T09:01:00Z"}
        ]);
        let ambiguous = project(Some(&req), &duplicate_tree, Some(42), &p);
        assert!(ambiguous["requests"][0]["handling_process_birth"].is_null());
        assert!(ambiguous["gaps"]
            .as_array()
            .unwrap()
            .contains(&json!("process_identity_ambiguous")));

        let later_birth = tree(42, "2026-11-13T09:00:00Z");
        let mismatch = project(Some(&req), &later_birth, Some(42), &p);
        assert_eq!(mismatch["requests"][0]["generation_mismatch"], true);
        assert!(mismatch["requests"][0]["candidate_waiters"]
            .as_array()
            .unwrap()
            .is_empty());
        assert!(mismatch["requests"][0]["handling_process_birth"].is_null());
        let _ = fs::remove_file(p);
    }

    #[test]
    fn candidate_list_has_fixed_cap_and_reports_omitted_count() {
        let p = temp_file();
        let mut records = vec![start(42)];
        records.extend((1..=40).map(|tid| {
            thread(
                tid,
                json!([thread_node(42, tid), {"object_type":3,"object_status":1}]),
            )
        }));
        records.push(finish());
        write_wct(&p, &records);
        let out = project(
            Some(&request(
                &"9".repeat(64),
                42,
                "pid:42:01234567-89ab-4cde-8fab-0123456789ab",
            )),
            &tree(42, "2026-11-11T09:00:00Z"),
            Some(42),
            &p,
        );
        assert_eq!(
            out["requests"][0]["candidate_waiters"]
                .as_array()
                .unwrap()
                .len(),
            MAX_CANDIDATES_PER_REQUEST
        );
        assert_eq!(out["requests"][0]["candidate_waiter_count"], 40);
        assert_eq!(out["requests"][0]["candidate_waiters_truncated"], 24);
        assert!(serde_json::to_vec(&out).unwrap().len() <= MAX_OUTPUT_BYTES);
        let _ = fs::remove_file(p);
    }
}
