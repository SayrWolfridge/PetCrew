#[cfg(windows)]
use crate::codex_wait_chain::{ProbeSummary, ProcessWait};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CODEX_AUMID: &str = "OpenAI.Codex_2p2nqsd0c76g0!App";
const MAIN_PROCESS_QUERY: &str = "Get-CimInstance Win32_Process -Filter \"Name = 'ChatGPT.exe'\" | Select-Object ProcessId,ExecutablePath,CommandLine | ConvertTo-Json -Compress";
const TREE_QUERY: &str = "Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,Name,CreationDate,ExecutablePath,CommandLine | ConvertTo-Json -Compress";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MAX_SNAPSHOT_DESCENDANTS: usize = 2_048;
const MAX_DIAGNOSTIC_BYTES: u64 = 1_100_000;
const MAX_RPC_TAIL_BYTES: u64 = 128 * 1024;
const PRESSURE_SIGNAL_CODES: &[&str] = &[
    "request_pressure",
    "appserver_timeout",
    "model_list_child_exit_timeout",
    "model_list_refresh_timeout",
    "codex_api_dns_failure",
    "codex_api_access_denied",
    "codex_api_connection_lost",
    "codex_api_connection_failure",
    "codex_api_attestation_timeout",
    "queue_admission_rejected",
    "turn_input_integrity_error",
];
const RESPONSE_METHODS: &[&str] = &[
    "model/list",
    "account/read",
    "config/read",
    "thread/list",
    "thread/read",
];

#[derive(Debug, Clone, Serialize)]
struct ObservedFailure {
    code: &'static str,
    occurred_at: String,
}

#[derive(Debug, Clone, Serialize)]
struct DiagnosticEvidence {
    status: &'static str,
    latest_event_at: Option<String>,
    last_failure: Option<ObservedFailure>,
}

#[derive(Debug, Clone, Serialize)]
struct RpcResponseEvidence {
    status: &'static str,
    source_status: &'static str,
    last_response_at: Option<String>,
    last_method: Option<&'static str>,
    age_seconds: Option<u64>,
}

// Transient inputs only: raw source text never enters a serializable result.
enum EvidenceInput {
    Missing,
    Unreadable,
    Oversized,
    Text { data: String, truncated_start: bool },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WindowsProcess {
    process_id: u32,
    executable_path: Option<String>,
    command_line: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CodexRestartResult {
    old_pid: u32,
    new_pid: u32,
    snapshot_path: String,
    route: &'static str,
    target_pid: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProcessNameCount {
    name: String,
    count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct CodexPressureResult {
    desktop_pid: u32,
    app_server_pid: u32,
    descendant_count: usize,
    direct_child_count: usize,
    runtime_cohort_count: usize,
    direct_child_names: Vec<ProcessNameCount>,
    recent_signals: Vec<String>,
    suspected_thread_ids: Vec<String>,
    tool_app_server_count: usize,
    orphan_tool_app_server_count: usize,
    orphan_tool_app_server_pids: Vec<u32>,
    inspected_at: String,
    diagnostic_evidence: DiagnosticEvidence,
    rpc_response_evidence: RpcResponseEvidence,
    rpc_request_evidence: crate::codex_request_trace::RequestTraceProjection,
}

fn collect_request_trace_evidence(
    desktop_pid: u32,
    transport_pid: u32,
    app_server_pid: u32,
    birth: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> crate::codex_request_trace::RequestTraceProjection {
    if let (Ok(directory), Some(birth)) = (diagnostics_path(), birth) {
        return crate::codex_request_trace::read_projection(
            &directory,
            desktop_pid,
            transport_pid,
            app_server_pid,
            birth,
            now,
        );
    }
    crate::codex_request_trace::RequestTraceProjection {
        status: "generation_unknown".into(),
        pending: Vec::new(),
        recent_failures: Vec::new(),
        network: Vec::new(),
        gap: true,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct OrphanCleanupResult {
    snapshot_path: Option<String>,
    terminated_pids: Vec<u32>,
}

#[derive(Debug, Clone, Serialize)]
struct ProcessSummary {
    app_server_pid: u32,
    descendant_count: usize,
    direct_child_count: usize,
    runtime_cohort_count: usize,
    direct_child_names: Vec<ProcessNameCount>,
}

#[derive(Debug, Clone, Serialize)]
struct CommandDiagnostic {
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
struct ProcessIdentity {
    process_id: u32,
    parent_process_id: u32,
    name: String,
    creation_date: Option<String>,
    #[serde(default, skip_serializing)]
    executable_path: Option<String>,
    #[serde(default, skip_serializing)]
    command_line: Option<String>,
}

fn parse_inventory(json: &str) -> Result<Vec<ProcessIdentity>, String> {
    let value: serde_json::Value = serde_json::from_str(json)
        .map_err(|_| "Не удалось прочитать снимок процессов Windows".to_string())?;
    let mut rows: Vec<ProcessIdentity> = match value {
        serde_json::Value::Array(rows) => rows
            .into_iter()
            .map(serde_json::from_value)
            .collect::<Result<_, _>>()
            .map_err(|_| "Не удалось прочитать снимок процессов Windows".to_string())?,
        serde_json::Value::Object(row) => {
            vec![serde_json::from_value(serde_json::Value::Object(row))
                .map_err(|_| "Не удалось прочитать снимок процессов Windows".to_string())?]
        }
        serde_json::Value::Null => Vec::new(),
        _ => return Err("Не удалось прочитать снимок процессов Windows".into()),
    };
    if rows.len() > 20_000 || rows.iter().any(|row| row.name.len() > 100) {
        return Err("Снимок процессов Windows выходит за безопасные пределы".into());
    }
    // PID 0 is Windows' System Idle Process, not a killable process or a Codex descendant.
    rows.retain(|row| row.process_id != 0);
    Ok(rows)
}

fn descendants(inventory: &[ProcessIdentity], root: u32) -> Result<Vec<ProcessIdentity>, String> {
    let mut selected = HashSet::from([root]);
    let mut result = Vec::new();
    for _ in 0..inventory.len() {
        let before = selected.len();
        for row in inventory {
            if selected.contains(&row.parent_process_id) && selected.insert(row.process_id) {
                result.push(row.clone());
                if result.len() > MAX_SNAPSHOT_DESCENDANTS {
                    return Err(
                        "Дерево процессов Codex слишком велико для безопасного восстановления"
                            .into(),
                    );
                }
            }
        }
        if selected.len() == before {
            break;
        }
    }
    let main = inventory
        .iter()
        .find(|row| row.process_id == root)
        .ok_or_else(|| "Codex исчез до снимка процессов".to_string())?;
    result.insert(0, main.clone());
    Ok(result)
}

fn process_summary(
    inventory: &[ProcessIdentity],
    app_server_pid: u32,
) -> Result<ProcessSummary, String> {
    let app_tree = descendants(inventory, app_server_pid)?;
    let direct: Vec<&ProcessIdentity> = inventory
        .iter()
        .filter(|row| row.parent_process_id == app_server_pid)
        .collect();
    let mut names = BTreeMap::<String, usize>::new();
    for row in &direct {
        *names.entry(row.name.clone()).or_default() += 1;
    }
    let runtime_cohort_count = direct
        .iter()
        .filter(|row| row.name.eq_ignore_ascii_case("node_repl.exe"))
        .count();
    Ok(ProcessSummary {
        app_server_pid,
        descendant_count: app_tree.len().saturating_sub(1),
        direct_child_count: direct.len(),
        runtime_cohort_count,
        direct_child_names: names
            .into_iter()
            .map(|(name, count)| ProcessNameCount { name, count })
            .collect(),
    })
}

fn codex_bin_prefix() -> Result<String, String> {
    let local_app_data = std::env::var_os("LOCALAPPDATA")
        .ok_or_else(|| "Не найдена папка локальных данных Windows".to_string())?;
    Ok(PathBuf::from(local_app_data)
        .join("OpenAI")
        .join("Codex")
        .join("bin")
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase())
}

fn is_tool_app_server(row: &ProcessIdentity, codex_bin: &str) -> bool {
    if !row.name.eq_ignore_ascii_case("codex.exe") || row.creation_date.is_none() {
        return false;
    }
    let path = row
        .executable_path
        .as_deref()
        .unwrap_or_default()
        .replace('/', "\\")
        .to_ascii_lowercase();
    let expected_prefix = format!("{}\\", codex_bin.trim_end_matches('\\'));
    if !path.starts_with(&expected_prefix) || !path.ends_with("\\codex.exe") {
        return false;
    }
    let command = row
        .command_line
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let Some(executable_end) = command.rfind("codex.exe") else {
        return false;
    };
    if command[..executable_end + "codex.exe".len()].trim_matches(['\"', ' ']) != path {
        return false;
    }
    command[executable_end + "codex.exe".len()..]
        .trim_start_matches(['\"', ' '])
        .trim()
        == "app-server --listen stdio://"
}

fn is_orphan_tool_app_server(row: &ProcessIdentity, inventory: &[ProcessIdentity]) -> bool {
    let Some(child_created) = row.creation_date.as_deref() else {
        return false;
    };
    match inventory
        .iter()
        .find(|candidate| candidate.process_id == row.parent_process_id)
    {
        None => true,
        Some(parent) => parent
            .creation_date
            .as_deref()
            .is_some_and(|parent_created| parent_created > child_created),
    }
}

fn tool_app_servers(
    inventory: &[ProcessIdentity],
) -> Result<(Vec<ProcessIdentity>, Vec<ProcessIdentity>), String> {
    let codex_bin = codex_bin_prefix()?;
    let tools: Vec<ProcessIdentity> = inventory
        .iter()
        .filter(|row| is_tool_app_server(row, &codex_bin))
        .cloned()
        .collect();
    let orphans = tools
        .iter()
        .filter(|row| is_orphan_tool_app_server(row, inventory))
        .cloned()
        .collect();
    Ok((tools, orphans))
}

fn inventory() -> Result<Vec<ProcessIdentity>, String> {
    parse_inventory(&powershell_output(TREE_QUERY)?)
}

fn diagnostics_dir() -> Result<PathBuf, String> {
    let directory = diagnostics_path()?;
    fs::create_dir_all(&directory)
        .map_err(|_| "Не удалось создать папку диагностического снимка".to_string())?;
    Ok(directory)
}

fn diagnostics_path() -> Result<PathBuf, String> {
    let base = std::env::var_os("LOCALAPPDATA")
        .ok_or_else(|| "Не найдена папка локальных данных Windows".to_string())?;
    Ok(PathBuf::from(base)
        .join("app.petcrew.overlay")
        .join("diagnostics"))
}

fn recent_event_codes(directory: &std::path::Path) -> Vec<serde_json::Value> {
    let path = directory.join("codex-appserver.jsonl");
    let Ok(metadata) = fs::metadata(&path) else {
        return Vec::new();
    };
    if metadata.len() > 1_100_000 {
        return Vec::new();
    }
    let Ok(data) = fs::read_to_string(path) else {
        return Vec::new();
    };
    data.lines()
        .rev()
        .take(16)
        .filter_map(|line| {
            let row: serde_json::Value = serde_json::from_str(line).ok()?;
            Some(serde_json::json!({
                "code": row.get("code")?.as_str()?.chars().take(80).collect::<String>(),
                "severity": row.get("severity")?.as_str()?.chars().take(20).collect::<String>(),
                "timestamp": row.get("occurred_at").cloned().unwrap_or(serde_json::Value::Null),
            }))
        })
        .collect()
}

fn recent_signal_codes(app_server_pid: u32, now: DateTime<Utc>) -> Vec<String> {
    let Ok(directory) = diagnostics_path() else {
        return Vec::new();
    };
    let path = directory.join("codex-appserver.jsonl");
    let Ok(metadata) = fs::metadata(&path) else {
        return Vec::new();
    };
    if metadata.len() > 1_100_000 {
        return Vec::new();
    }
    let Ok(data) = fs::read_to_string(path) else {
        return Vec::new();
    };
    recent_signal_codes_in(&data, app_server_pid, now)
}

fn recent_signal_codes_in(data: &str, app_server_pid: u32, now: DateTime<Utc>) -> Vec<String> {
    let prefix = format!("pid:{app_server_pid}:");
    let allowed = PRESSURE_SIGNAL_CODES;
    let mut found = HashSet::new();
    for line in data.lines().rev().take(128) {
        let Ok(row) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if !row
            .get("process_uuid")
            .and_then(|value| value.as_str())
            .is_some_and(|value| value.starts_with(&prefix))
        {
            continue;
        }
        let Some(code) = row.get("code").and_then(|value| value.as_str()) else {
            continue;
        };
        if !allowed.contains(&code) {
            continue;
        }
        let Some(timestamp) = row.get("occurred_at").and_then(|value| value.as_str()) else {
            continue;
        };
        let Ok(when) = DateTime::parse_from_rfc3339(timestamp) else {
            continue;
        };
        let seconds = now
            .signed_duration_since(when.with_timezone(&Utc))
            .num_seconds();
        if (0..=600).contains(&seconds) {
            found.insert(code.to_string());
        }
    }
    let mut result: Vec<String> = found.into_iter().collect();
    result.sort();
    result
}

fn process_birth(value: Option<&str>) -> Option<DateTime<Utc>> {
    let value = value?;
    if let Ok(date) = DateTime::parse_from_rfc3339(value) {
        return Some(date.with_timezone(&Utc));
    }
    let milliseconds = value.strip_prefix("/Date(")?.strip_suffix(")/")?;
    let end = milliseconds
        .char_indices()
        .skip(1)
        .find(|(_, ch)| *ch == '+' || *ch == '-')
        .map(|(index, _)| index)
        .unwrap_or(milliseconds.len());
    let offset = &milliseconds[end..];
    if !offset.is_empty() && (offset.len() != 5 || !offset[1..].bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    DateTime::from_timestamp_millis(milliseconds[..end].parse().ok()?)
}

fn process_by_pid(rows: &[ProcessIdentity], pid: u32) -> Option<&ProcessIdentity> {
    let mut matching = rows.iter().filter(|row| row.process_id == pid);
    let row = matching.next()?;
    matching.next().is_none().then_some(row)
}

fn is_app_server_host(host: &ProcessIdentity, desktop: &ProcessIdentity) -> bool {
    let Some(image) = desktop.executable_path.as_deref() else {
        return false;
    };
    let Some(host_image) = host.executable_path.as_deref() else {
        return false;
    };
    if host.parent_process_id != desktop.process_id
        || !host.name.eq_ignore_ascii_case("ChatGPT.exe")
        || !image
            .replace('/', "\\")
            .eq_ignore_ascii_case(&host_image.replace('/', "\\"))
    {
        return false;
    }
    let command = host.command_line.as_deref().unwrap_or_default();
    let mut types = command
        .split_whitespace()
        .filter(|arg| arg.starts_with("--type="));
    let mut subtypes = command
        .split_whitespace()
        .filter(|arg| arg.starts_with("--utility-sub-type="));
    types.next() == Some("--type=utility")
        && types.next().is_none()
        && subtypes.next() == Some("--utility-sub-type=node.mojom.NodeService")
        && subtypes.next().is_none()
}

fn selected_transport(
    rows: &[ProcessIdentity],
    desktop_pid: u32,
    app_server_pid: u32,
    now: DateTime<Utc>,
) -> Option<(&ProcessIdentity, DateTime<Utc>)> {
    let desktop = process_by_pid(rows, desktop_pid)?;
    let server = process_by_pid(rows, app_server_pid)?;
    if desktop_pid == app_server_pid {
        return None;
    }
    let transport = process_by_pid(rows, server.parent_process_id)?;
    let desktop_birth = process_birth(desktop.creation_date.as_deref())?;
    let transport_birth = process_birth(transport.creation_date.as_deref())?;
    let server_birth = process_birth(server.creation_date.as_deref())?;
    if transport.process_id != desktop_pid
        && (transport.process_id == app_server_pid
            || !is_app_server_host(transport, desktop)
            || desktop_birth >= transport_birth
            || transport_birth >= server_birth)
    {
        return None;
    }
    (desktop_birth <= server_birth && server_birth <= now).then_some((transport, server_birth))
}

fn selected_generation(
    rows: &[ProcessIdentity],
    desktop_pid: u32,
    app_server_pid: u32,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    selected_transport(rows, desktop_pid, app_server_pid, now).map(|(_, birth)| birth)
}

fn input_status(inputs: &[EvidenceInput], partial: bool) -> &'static str {
    let text = inputs
        .iter()
        .filter(|input| matches!(input, EvidenceInput::Text { .. }))
        .count();
    if partial || (text > 0 && text < inputs.len()) {
        return "partial";
    }
    if text > 0 {
        return "available";
    }
    if inputs
        .iter()
        .any(|input| matches!(input, EvidenceInput::Unreadable))
    {
        return "unreadable";
    }
    if inputs
        .iter()
        .any(|input| matches!(input, EvidenceInput::Oversized))
    {
        return "oversized";
    }
    "missing"
}

fn complete_evidence_lines(data: &str, truncated_start: bool) -> impl Iterator<Item = &str> {
    data.split_inclusive('\n')
        .skip(usize::from(truncated_start))
        .filter(|line| line.ends_with('\n'))
        .map(|line| line.trim_end_matches(['\r', '\n']))
}

fn diagnostic_evidence_in(
    inputs: &[EvidenceInput],
    app_server_pid: u32,
    birth: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> DiagnosticEvidence {
    let mut result = DiagnosticEvidence {
        status: "generation_unknown",
        latest_event_at: None,
        last_failure: None,
    };
    let Some(birth) = birth.filter(|birth| *birth <= now) else {
        return result;
    };
    let mut partial = false;
    let mut identities = HashSet::new();
    let mut latest = None;
    let mut failure = None;
    let prefix = format!("pid:{app_server_pid}:");
    for input in inputs {
        let EvidenceInput::Text {
            data,
            truncated_start,
        } = input
        else {
            continue;
        };
        partial |= *truncated_start || (!data.is_empty() && !data.ends_with('\n'));
        for line in complete_evidence_lines(data, *truncated_start).filter(|line| !line.is_empty())
        {
            let Ok(row) = serde_json::from_str::<serde_json::Value>(line) else {
                partial = true;
                continue;
            };
            let Some(uuid) = row.get("process_uuid").and_then(|value| value.as_str()) else {
                continue;
            };
            if !uuid.starts_with(&prefix) {
                continue;
            }
            let Some(when) = row
                .get("occurred_at")
                .and_then(|value| value.as_str())
                .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
                .map(|value| value.with_timezone(&Utc))
            else {
                partial = true;
                continue;
            };
            if when < birth || when > now {
                continue;
            }
            if uuid.len() == prefix.len() || uuid.len() > 160 {
                return result;
            }
            identities.insert(uuid.to_owned());
            if identities.len() > 1 {
                return result;
            }
            let Some(code) = row
                .get("code")
                .and_then(|value| value.as_str())
                .and_then(|value| {
                    PRESSURE_SIGNAL_CODES
                        .iter()
                        .copied()
                        .find(|code| *code == value)
                })
            else {
                continue;
            };
            if latest.is_none_or(|previous| when > previous) {
                latest = Some(when);
            }
            if code != "request_pressure"
                && failure
                    .as_ref()
                    .is_none_or(|(previous, _)| when > *previous)
            {
                failure = Some((when, code));
            }
        }
    }
    result.status = input_status(inputs, partial);
    result.latest_event_at = latest.map(|date| date.to_rfc3339());
    result.last_failure = failure.map(|(date, code)| ObservedFailure {
        code,
        occurred_at: date.to_rfc3339(),
    });
    result
}

fn read_bounded_evidence(path: &std::path::Path, tail: bool) -> EvidenceInput {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return EvidenceInput::Missing
        }
        Err(_) => return EvidenceInput::Unreadable,
    };
    let Ok(metadata) = file.metadata() else {
        return EvidenceInput::Unreadable;
    };
    if !metadata.is_file() {
        return EvidenceInput::Unreadable;
    }
    if !tail && metadata.len() > MAX_DIAGNOSTIC_BYTES {
        return EvidenceInput::Oversized;
    }
    let cap = if tail {
        MAX_RPC_TAIL_BYTES
    } else {
        MAX_DIAGNOSTIC_BYTES
    };
    let offset = if tail {
        metadata.len().saturating_sub(cap)
    } else {
        0
    };
    let mut truncated_start = false;
    if offset > 0 {
        let mut previous = [0];
        if file.seek(SeekFrom::Start(offset - 1)).is_err()
            || file.read_exact(&mut previous).is_err()
        {
            return EvidenceInput::Unreadable;
        }
        truncated_start = previous[0] != b'\n';
    }
    if file.seek(SeekFrom::Start(offset)).is_err() {
        return EvidenceInput::Unreadable;
    }
    let mut bytes = Vec::new();
    if (&mut file).take(cap).read_to_end(&mut bytes).is_err() {
        return EvidenceInput::Unreadable;
    }
    if !tail {
        match file.metadata() {
            Ok(after) if after.len() > cap => return EvidenceInput::Oversized,
            Err(_) => return EvidenceInput::Unreadable,
            _ => {}
        }
    }
    // A seek inside a UTF-8 character is discarded with the truncated first line.
    if truncated_start {
        if let Some(end) = bytes.iter().position(|byte| *byte == b'\n') {
            bytes.drain(..=end);
            truncated_start = false;
        } else {
            return EvidenceInput::Text {
                data: String::new(),
                truncated_start: true,
            };
        }
    }
    match String::from_utf8(bytes) {
        Ok(data) => EvidenceInput::Text {
            data,
            truncated_start,
        },
        Err(_) => EvidenceInput::Unreadable,
    }
}

fn collect_diagnostic_evidence(
    app_server_pid: u32,
    birth: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> DiagnosticEvidence {
    let Ok(directory) = diagnostics_path() else {
        return diagnostic_evidence_in(&[EvidenceInput::Unreadable], app_server_pid, birth, now);
    };
    let path = directory.join("codex-appserver.jsonl");
    let mut inputs = vec![read_bounded_evidence(&path, false)];
    for rotation in 1..=4 {
        let input = read_bounded_evidence(&path.with_extension(format!("jsonl.{rotation}")), false);
        if !matches!(input, EvidenceInput::Missing) {
            inputs.push(input);
        }
    }
    diagnostic_evidence_in(&inputs, app_server_pid, birth, now)
}

fn unique_log_field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let mut fields = line
        .split_whitespace()
        .filter_map(|token| token.split_once('='))
        .filter(|(name, _)| *name == key)
        .map(|(_, value)| value);
    let value = fields.next()?;
    fields.next().is_none().then_some(value)
}

fn rpc_response_evidence_in(
    inputs: &[EvidenceInput],
    birth: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> RpcResponseEvidence {
    rpc_response_evidence_in_methods(inputs, birth, now, RESPONSE_METHODS)
}

const AUTH_RESPONSE_METHODS: &[&str] = &["getAuthStatus", "account/read"];

fn rpc_response_evidence_in_methods(
    inputs: &[EvidenceInput],
    birth: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    methods: &'static [&'static str],
) -> RpcResponseEvidence {
    let mut result = RpcResponseEvidence {
        status: "unknown",
        source_status: "generation_unknown",
        last_response_at: None,
        last_method: None,
        age_seconds: None,
    };
    let Some(birth) = birth.filter(|birth| *birth <= now) else {
        return result;
    };
    let mut latest = None;
    let mut partial = false;
    for input in inputs {
        let EvidenceInput::Text {
            data,
            truncated_start,
        } = input
        else {
            continue;
        };
        partial |= *truncated_start || (!data.is_empty() && !data.ends_with('\n'));
        for line in complete_evidence_lines(data, *truncated_start) {
            let mut tokens = line.split_whitespace();
            let Some(date) = tokens
                .next()
                .and_then(|date| DateTime::parse_from_rfc3339(date).ok())
            else {
                continue;
            };
            let when = date.with_timezone(&Utc);
            if when < birth
                || when > now
                || !tokens
                    .collect::<Vec<_>>()
                    .windows(2)
                    .any(|pair| pair == ["[AppServerConnection]", "response_routed"])
            {
                continue;
            }
            if unique_log_field(line, "errorCode") != Some("null")
                || unique_log_field(line, "hadPending") != Some("true")
            {
                continue;
            }
            let Some(method) = unique_log_field(line, "method")
                .and_then(|value| methods.iter().copied().find(|method| *method == value))
            else {
                continue;
            };
            if latest.as_ref().is_none_or(|(previous, _)| when > *previous) {
                latest = Some((when, method));
            }
        }
    }
    result.source_status = match input_status(inputs, partial) {
        "oversized" => "partial",
        status => status,
    };
    if let Some((date, method)) = latest {
        let age = now.signed_duration_since(date).num_seconds() as u64;
        result.status = if age <= 120 {
            "recent_response"
        } else {
            "stale_response"
        };
        result.last_response_at = Some(date.to_rfc3339());
        result.last_method = Some(method);
        result.age_seconds = Some(age);
    }
    result
}

fn matches_desktop_log(name: &str, desktop_pid: u32) -> bool {
    if !name.starts_with("codex-desktop-") || !name.ends_with(".log") {
        return false;
    }
    let pid = desktop_pid.to_string();
    let parts: Vec<_> = name.split('-').collect();
    parts.windows(2).any(|pair| {
        pair[0] == pid
            && pair[1].strip_prefix('t').is_some_and(|thread| {
                !thread.is_empty() && thread.bytes().all(|byte| byte.is_ascii_digit())
            })
    })
}

fn collect_rpc_response_evidence(
    desktop_pid: u32,
    birth: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> RpcResponseEvidence {
    collect_rpc_response_evidence_methods(desktop_pid, birth, now, RESPONSE_METHODS)
}

fn collect_rpc_auth_response_evidence(
    desktop_pid: u32,
    birth: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> RpcResponseEvidence {
    collect_rpc_response_evidence_methods(desktop_pid, birth, now, AUTH_RESPONSE_METHODS)
}

fn collect_rpc_response_evidence_methods(
    desktop_pid: u32,
    birth: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    methods: &'static [&'static str],
) -> RpcResponseEvidence {
    let Some(base) = std::env::var_os("LOCALAPPDATA") else {
        return rpc_response_evidence_in_methods(&[EvidenceInput::Unreadable], birth, now, methods);
    };
    let root = PathBuf::from(base).join("Codex").join("Logs");
    let mut candidates = Vec::new();
    let mut inputs = Vec::new();
    for date in [now, now - chrono::Duration::days(1)] {
        let directory = root
            .join(date.format("%Y").to_string())
            .join(date.format("%m").to_string())
            .join(date.format("%d").to_string());
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                inputs.push(EvidenceInput::Unreadable);
                continue;
            }
        };
        // Directory enumeration is bounded too; an exhausted budget is explicit partial evidence.
        for (index, entry) in entries.enumerate() {
            if index >= 4096 {
                inputs.push(EvidenceInput::Oversized);
                break;
            }
            let Ok(entry) = entry else {
                inputs.push(EvidenceInput::Unreadable);
                continue;
            };
            if !matches_desktop_log(&entry.file_name().to_string_lossy(), desktop_pid) {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                inputs.push(EvidenceInput::Unreadable);
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let Ok(modified) = metadata.modified() else {
                inputs.push(EvidenceInput::Unreadable);
                continue;
            };
            candidates.push((modified, entry.path()));
            candidates
                .sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
            candidates.truncate(8);
        }
    }
    for (_, path) in candidates {
        inputs.push(read_bounded_evidence(&path, true));
    }
    rpc_response_evidence_in_methods(&inputs, birth, now, methods)
}

fn is_canonical_thread_id(value: &str) -> bool {
    value.len() == 36
        && value
            .chars()
            .enumerate()
            .all(|(index, character)| match index {
                8 | 13 | 18 | 23 => character == '-',
                _ => character.is_ascii_hexdigit(),
            })
}

fn recent_suspected_thread_ids(app_server_pid: u32, now: DateTime<Utc>) -> Vec<String> {
    let Ok(directory) = diagnostics_path() else {
        return Vec::new();
    };
    let path = directory.join("codex-appserver.jsonl");
    let Ok(metadata) = fs::metadata(&path) else {
        return Vec::new();
    };
    if metadata.len() > 1_100_000 {
        return Vec::new();
    }
    let Ok(data) = fs::read_to_string(path) else {
        return Vec::new();
    };
    recent_suspected_thread_ids_in(&data, app_server_pid, now)
}

fn recent_suspected_thread_ids_in(
    data: &str,
    app_server_pid: u32,
    now: DateTime<Utc>,
) -> Vec<String> {
    let prefix = format!("pid:{app_server_pid}:");
    let mut found = HashSet::new();
    for line in data.lines().rev().take(128) {
        let Ok(row) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if row.get("code").and_then(|value| value.as_str()) != Some("turn_input_integrity_error")
            || !row
                .get("process_uuid")
                .and_then(|value| value.as_str())
                .is_some_and(|value| value.starts_with(&prefix))
        {
            continue;
        }
        let Some(timestamp) = row.get("occurred_at").and_then(|value| value.as_str()) else {
            continue;
        };
        let Ok(when) = DateTime::parse_from_rfc3339(timestamp) else {
            continue;
        };
        let seconds = now
            .signed_duration_since(when.with_timezone(&Utc))
            .num_seconds();
        if !(0..=600).contains(&seconds) {
            continue;
        }
        let Some(thread_id) = row.get("thread_id").and_then(|value| value.as_str()) else {
            continue;
        };
        if is_canonical_thread_id(thread_id) {
            found.insert(thread_id.to_ascii_lowercase());
        }
    }
    let mut result: Vec<String> = found.into_iter().collect();
    result.sort();
    result
}

fn recent_model_child_timeout(app_server_pid: u32, now: DateTime<Utc>) -> bool {
    let Ok(directory) = diagnostics_dir() else {
        return false;
    };
    let path = directory.join("codex-appserver.jsonl");
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let Ok(len) = file.metadata().map(|metadata| metadata.len()) else {
        return false;
    };
    let start = len.saturating_sub(262_144);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return false;
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return false;
    }
    if start > 0 {
        let Some(line_end) = bytes.iter().position(|byte| *byte == b'\n') else {
            return false;
        };
        bytes.drain(..=line_end);
    }
    let Ok(data) = String::from_utf8(bytes) else {
        return false;
    };
    recent_model_child_timeout_in(&data, app_server_pid, now)
}

fn recent_model_child_timeout_in(data: &str, app_server_pid: u32, now: DateTime<Utc>) -> bool {
    let prefix = format!("pid:{app_server_pid}:");
    data.lines().rev().take(64).any(|line| {
        let Ok(row) = serde_json::from_str::<serde_json::Value>(line) else {
            return false;
        };
        if row.get("code").and_then(|value| value.as_str()) != Some("model_list_child_exit_timeout")
            || !row
                .get("process_uuid")
                .and_then(|value| value.as_str())
                .is_some_and(|value| value.starts_with(&prefix))
        {
            return false;
        }
        let Some(timestamp) = row.get("occurred_at").and_then(|value| value.as_str()) else {
            return false;
        };
        let Ok(when) = DateTime::parse_from_rfc3339(timestamp) else {
            return false;
        };
        let seconds = now
            .signed_duration_since(when.with_timezone(&Utc))
            .num_seconds();
        (0..=600).contains(&seconds)
    })
}

fn unique_deadlocked_direct_child(
    tree: &[ProcessIdentity],
    app_server_pid: u32,
    waits: &[ProcessWait],
) -> Option<ProcessIdentity> {
    let mut targets = waits
        .iter()
        .filter(|wait| wait.cycle)
        .map(|wait| wait.target_process_id);
    let first = targets.next()?;
    if targets.any(|pid| pid != first) {
        return None;
    }
    tree.iter()
        .find(|row| {
            row.process_id == first
                && row.parent_process_id == app_server_pid
                && row.creation_date.is_some()
        })
        .cloned()
}

fn save_snapshot(
    old_pid: u32,
    tree: &[ProcessIdentity],
    process_summary: Option<&ProcessSummary>,
    waits: Option<&[ProcessWait]>,
    wait_status: &str,
    metadata_only: bool,
) -> Result<PathBuf, String> {
    let directory = diagnostics_dir()?;
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "Не удалось получить время снимка".to_string())?
        .as_millis();
    let path = directory.join(format!("codex-recovery-{timestamp}-{old_pid}.json"));
    write_snapshot_file(
        &path,
        &path.with_extension("waits.jsonl"),
        old_pid,
        timestamp,
        tree,
        process_summary,
        waits,
        wait_status,
        metadata_only,
        None,
        None,
    )?;
    Ok(path)
}

fn exact_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

fn exec_owner_record(
    value: &serde_json::Value,
    filename: &str,
    tree: &[ProcessIdentity],
    app_pid: u32,
    now: DateTime<Utc>,
    local: &std::path::Path,
) -> Option<serde_json::Value> {
    let exec = value.get("execId")?.as_str()?;
    let session = value.get("sessionId")?.as_str()?;
    let turn = value.get("turnId")?.as_str()?;
    if ![exec, session, turn].into_iter().all(exact_uuid)
        || filename != format!("{exec}.json")
        || value.get("version")?.as_u64()? != 1
    {
        return None;
    }
    let frontend = u32::try_from(value.get("nodeReplPid")?.as_u64()?).ok()?;
    let kernel = u32::try_from(value.get("kernelPid")?.as_u64()?).ok()?;
    let started = value.get("startedAtMs")?.as_i64()?;
    let normalize = |p: &str| p.replace('/', "\\").to_ascii_lowercase();
    let runtime = normalize(
        &local
            .join("OpenAI/Codex/runtimes/cua_node")
            .to_string_lossy(),
    );
    let binaries = normalize(&local.join("OpenAI/Codex/bin").to_string_lossy());
    let status = match (
        tree.iter().find(|p| p.process_id == frontend),
        tree.iter().find(|p| p.process_id == kernel),
    ) {
        (Some(front), Some(worker)) => {
            let front_path = normalize(front.executable_path.as_deref().unwrap_or_default());
            let worker_path = normalize(worker.executable_path.as_deref().unwrap_or_default());
            if front.parent_process_id != app_pid
                || worker.parent_process_id != frontend
                || !front.name.eq_ignore_ascii_case("node_repl.exe")
                || !worker.name.eq_ignore_ascii_case("codex.exe")
                || !front_path.starts_with(&format!("{runtime}\\"))
                || !front_path.ends_with("\\bin\\node_repl.exe")
                || !worker_path.starts_with(&format!("{binaries}\\"))
                || !worker_path.ends_with("\\codex.exe")
            {
                "identity_mismatch"
            } else if let (Some(front_birth), Some(kernel_birth)) = (
                process_birth(front.creation_date.as_deref()),
                process_birth(worker.creation_date.as_deref()),
            ) {
                if started < front_birth.timestamp_millis()
                    || started < kernel_birth.timestamp_millis()
                    || started > now.timestamp_millis()
                    || kernel_birth < front_birth
                {
                    "stale_or_future_execution"
                } else {
                    "verified_active_execution"
                }
            } else {
                "birth_unavailable"
            }
        }
        _ => "process_absent",
    };
    Some(
        serde_json::json!({"exec_id":exec,"session_id":session,"turn_id":turn,
        "frontend_pid":frontend,"kernel_pid":kernel,"started_at_ms":started,
        "status":status,"termination_authorized":false}),
    )
}

fn active_exec_owners_in(
    directory: &std::path::Path,
    tree: &[ProcessIdentity],
    app_pid: u32,
    now: DateTime<Utc>,
    local: &std::path::Path,
) -> serde_json::Value {
    let linked = |metadata: &fs::Metadata| {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            metadata.file_attributes() & 0x400 != 0
        }
        #[cfg(not(windows))]
        {
            metadata.file_type().is_symlink()
        }
    };
    let Ok(metadata) = fs::symlink_metadata(directory) else {
        return serde_json::json!({"status":"missing","records":[],"truncated":false});
    };
    if !metadata.is_dir() || linked(&metadata) {
        return serde_json::json!({"status":"invalid_directory","records":[],"truncated":false});
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return serde_json::json!({"status":"unreadable","records":[],"truncated":false});
    };
    let mut records = Vec::new();
    let mut rejected = 0usize;
    let mut truncated = false;
    for (index, entry) in entries.enumerate() {
        if index >= 128 {
            truncated = true;
            break;
        }
        let Ok(entry) = entry else {
            rejected += 1;
            continue;
        };
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            rejected += 1;
            continue;
        };
        if !name.strip_suffix(".json").is_some_and(exact_uuid) {
            rejected += 1;
            continue;
        }
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            rejected += 1;
            continue;
        };
        if !metadata.is_file() || linked(&metadata) || metadata.len() > 8192 {
            rejected += 1;
            continue;
        }
        let Ok(file) = fs::File::open(&path) else {
            rejected += 1;
            continue;
        };
        let mut bytes = Vec::new();
        if file.take(8193).read_to_end(&mut bytes).is_err() || bytes.len() > 8192 {
            rejected += 1;
            continue;
        }
        let Ok(value) = serde_json::from_slice(&bytes) else {
            rejected += 1;
            continue;
        };
        if let Some(record) = exec_owner_record(&value, name, tree, app_pid, now, local) {
            records.push(record);
        } else {
            rejected += 1;
        }
    }
    serde_json::json!({"status":"read","records":records,"rejected":rejected,"truncated":truncated})
}

fn active_exec_owners(
    tree: &[ProcessIdentity],
    app_pid: Option<u32>,
    now: DateTime<Utc>,
) -> serde_json::Value {
    let (Some(home), Some(local), Some(pid)) = (
        std::env::var_os("CODEX_HOME").or_else(|| {
            std::env::var_os("USERPROFILE")
                .map(|p| PathBuf::from(p).join(".codex").into_os_string())
        }),
        std::env::var_os("LOCALAPPDATA"),
        app_pid,
    ) else {
        return serde_json::json!({"status":"context_unavailable","records":[]});
    };
    active_exec_owners_in(
        &PathBuf::from(home).join("node_repl/active_execs"),
        tree,
        pid,
        now,
        &PathBuf::from(local),
    )
}

fn save_owner_baseline(journal: &std::path::Path, owners: &serde_json::Value) -> serde_json::Value {
    // Preserve the first observation when finalizing after the execution ends.
    // Sidecar failures remain metadata; the main recovery snapshot still saves.
    if owners["status"] == "context_unavailable" {
        return serde_json::json!({"status":"context_unavailable"});
    }
    let path = journal.with_extension("owners.json");
    let status = match OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(mut file) => {
            if serde_json::to_writer(&mut file, owners).is_ok() && file.sync_all().is_ok() {
                "saved"
            } else {
                "write_failed"
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => "preserved_existing",
        Err(_) => "unavailable",
    };
    serde_json::json!({"path":path,"status":status})
}

// Retain the request state observed before slow probes or recovery change it.
// The graph reader allowlists metadata again; an existing sidecar is immutable.
fn request_baseline(
    journal: &std::path::Path,
    desktop_pid: u32,
    app_pid: Option<u32>,
    birth: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    projection: Option<&crate::codex_request_trace::RequestTraceProjection>,
) -> (serde_json::Value, Option<serde_json::Value>) {
    const LIMIT: u64 = 1024 * 1024;
    let path = journal.with_extension("requests.json");
    let Some(projection) = projection else {
        return (serde_json::json!({"status":"context_unavailable"}), None);
    };
    let birth_text = birth.map(|time| time.to_rfc3339());
    let envelope = serde_json::json!({"schema_version":1,"desktop_pid":desktop_pid,
        "app_server_pid":app_pid,"app_server_birth":birth_text,"captured_at":now.to_rfc3339(),
        "projection":projection});
    let status = match OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(mut file) => {
            if serde_json::to_writer(&mut file, &envelope).is_ok() && file.sync_all().is_ok() {
                "saved"
            } else {
                "write_failed"
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => "preserved_existing",
        Err(_) => "unavailable",
    };
    let retained = (|| {
        let metadata = fs::symlink_metadata(&path).ok()?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 {
                return None;
            }
        }
        if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() > LIMIT {
            return None;
        }
        let file = fs::File::open(&path).ok()?;
        let value: serde_json::Value = serde_json::from_reader(file.take(LIMIT + 1)).ok()?;
        if value["schema_version"] != 1
            || value["desktop_pid"] != desktop_pid
            || value["app_server_pid"] != serde_json::json!(app_pid)
            || birth.is_none()
            || value["app_server_birth"] != serde_json::json!(birth_text)
        {
            return None;
        }
        let captured = value["captured_at"]
            .as_str()?
            .parse::<DateTime<Utc>>()
            .ok()?;
        if captured < birth? || captured > now {
            return None;
        }
        Some(value["projection"].clone())
    })();
    let read_status = if retained.is_some() {
        "validated"
    } else {
        "unavailable_or_generation_mismatch"
    };
    (
        serde_json::json!({"path":path,"status":status,"read_status":read_status}),
        retained,
    )
}

fn write_snapshot_file(
    path: &std::path::Path,
    journal: &std::path::Path,
    old_pid: u32,
    timestamp: u128,
    tree: &[ProcessIdentity],
    process_summary: Option<&ProcessSummary>,
    waits: Option<&[ProcessWait]>,
    wait_status: &str,
    metadata_only: bool,
    probe: Option<&ProbeSummary>,
    resource_result: Option<&serde_json::Value>,
) -> Result<(), String> {
    let events = recent_event_codes(path.parent().ok_or("Папка снимка недоступна")?);
    let now = DateTime::<Utc>::from_timestamp_millis(i64::try_from(timestamp).unwrap_or(0))
        .unwrap_or_else(Utc::now);
    let request_trace = process_summary.map(|summary| {
        let route = selected_transport(tree, old_pid, summary.app_server_pid, now);
        let transport_pid = route.map_or(old_pid, |(transport, _)| transport.process_id);
        collect_request_trace_evidence(
            old_pid,
            transport_pid,
            summary.app_server_pid,
            route.map(|(_, birth)| birth),
            now,
        )
    });
    let owners = active_exec_owners(tree, process_summary.map(|s| s.app_server_pid), now);
    let owner_baseline = save_owner_baseline(journal, &owners);
    let app_pid = process_summary.map(|s| s.app_server_pid);
    let birth = app_pid.and_then(|pid| selected_generation(tree, old_pid, pid, now));
    let (request_baseline_info, retained_requests) = request_baseline(
        journal,
        old_pid,
        app_pid,
        birth,
        now,
        request_trace.as_ref(),
    );
    let sanitized;
    let tree = if metadata_only {
        sanitized = codex_auth_recovery::snapshot_metadata_tree(tree);
        sanitized.as_slice()
    } else {
        tree
    };
    let current_requests = serde_json::to_value(&request_trace).ok();
    let mut wait_ownership = crate::codex_wait_ownership::project(
        retained_requests.as_ref().or(current_requests.as_ref()),
        &serde_json::json!(tree),
        app_pid,
        journal,
    );
    wait_ownership["request_basis"] = serde_json::json!(if retained_requests.is_some() {
        "first_snapshot"
    } else {
        "current_snapshot"
    });
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|_| "Не удалось сохранить диагностический снимок".to_string())?;
    // Stream the existing bounded tree, avoiding a second serialized in-memory copy.
    file.write_all(b"{\"schema_version\":6,\"desktop_pid\":")
        .map_err(|_| "Не удалось начать снимок")?;
    serde_json::to_writer(&mut file, &old_pid).map_err(|_| "Не удалось записать PID")?;
    for (name, value) in [
        ("ts_unix_ms", serde_json::json!(timestamp)),
        ("recent_events", serde_json::json!(events)),
        ("rpc_request_evidence", serde_json::json!(request_trace)),
        ("rpc_request_evidence_baseline", request_baseline_info),
        ("request_wait_ownership", wait_ownership),
        ("app_server_summary", serde_json::json!(process_summary)),
        ("active_exec_owners", owners),
        ("active_exec_owners_baseline", owner_baseline),
        ("wait_chain_available", serde_json::json!(waits.is_some())),
        ("wait_chain_status", serde_json::json!(wait_status)),
        ("wait_chain_probe", serde_json::json!(probe)),
        ("wait_chain_journal", serde_json::json!(journal)),
        (
            "resource_journal",
            serde_json::json!(journal.with_extension("resources.jsonl")),
        ),
        (
            "resource_probe",
            resource_result.cloned().unwrap_or_else(|| {
                resource_summary(
                    &journal.with_extension("resources.jsonl"),
                    process_summary.map(|s| s.app_server_pid),
                )
            }),
        ),
    ] {
        write!(file, ",\"{name}\":").map_err(|_| "Не удалось записать поле снимка")?;
        serde_json::to_writer(&mut file, &value).map_err(|_| "Не удалось записать поле снимка")?;
    }
    file.write_all(b",\"processes\":[")
        .map_err(|_| "Не удалось начать список процессов")?;
    for (index, row) in tree.iter().enumerate() {
        if index > 0 {
            file.write_all(b",")
                .map_err(|_| "Не удалось записать процесс")?;
        }
        serde_json::to_writer(&mut file, row).map_err(|_| "Не удалось записать процесс")?;
        file.write_all(b"\n")
            .map_err(|_| "Не удалось записать процесс")?;
    }
    file.write_all(b"],\"process_waits\":")
        .map_err(|_| "Не удалось записать ожидания")?;
    serde_json::to_writer(&mut file, &waits.unwrap_or(&[]))
        .map_err(|_| "Не удалось записать ожидания")?;
    file.write_all(b"}\n")
        .and_then(|_| file.sync_all())
        .map_err(|_| "Не удалось завершить запись диагностического снимка".to_string())?;
    Ok(())
}

fn finish_snapshot(
    path: &std::path::Path,
    old_pid: u32,
    tree: &[ProcessIdentity],
    summary: Option<&ProcessSummary>,
    probe: &ProbeSummary,
    resource_result: Option<&serde_json::Value>,
) -> Result<(), String> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "Не удалось получить время снимка")?
        .as_millis();
    let temporary = path.with_extension("complete.tmp");
    write_snapshot_file(
        &temporary,
        &path.with_extension("waits.jsonl"),
        old_pid,
        timestamp,
        tree,
        summary,
        (probe.examined_threads > 0).then_some(probe.waits.as_slice()),
        probe.status(),
        false,
        Some(probe),
        resource_result,
    )?;
    // The baseline remains readable until the completed sibling is durable.
    fs::rename(&temporary, path)
        .map_err(|_| "Не удалось обновить снимок; исходный снимок сохранён".to_string())
}

fn hidden_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

fn bounded_command_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .replace(['\r', '\n'], " ")
        .chars()
        .take(512)
        .collect()
}

fn resource_summary(path: &std::path::Path, app_pid: Option<u32>) -> serde_json::Value {
    #[cfg(windows)]
    if let (Some(pid), Ok(file)) = (app_pid, fs::File::open(path)) {
        let result =
            crate::codex_resource_probe::read_summary(std::io::BufReader::new(file), pid, None);
        return serde_json::to_value(result).unwrap_or_else(
            |_| serde_json::json!({"status":"unavailable","error":"summary_encode_failed"}),
        );
    }
    let _ = (path, app_pid);
    serde_json::json!({"status":"pending_or_unavailable","complete":false})
}

#[cfg(windows)]
fn bounded_resource_probe(snapshot: &std::path::Path, app_pid: u32) -> serde_json::Value {
    let Ok(executable) = std::env::current_exe() else {
        return serde_json::json!({"status":"unavailable","error":"executable_unavailable"});
    };
    let mut command = hidden_command(executable);
    command.arg("--petcrew-resource-probe").arg(snapshot);
    collect_resource_helper(
        command,
        app_pid,
        &snapshot.with_extension("waits.resources.jsonl"),
        Duration::from_secs(15),
    )
}

#[cfg(windows)]
fn collect_resource_helper(
    mut command: Command,
    app_pid: u32,
    journal: &std::path::Path,
    budget: Duration,
) -> serde_json::Value {
    let Ok(file) = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(journal)
    else {
        return serde_json::json!({"status":"unavailable","error":"journal_create_failed"});
    };
    let Ok(mut child) = command
        .stdout(Stdio::from(file))
        .stderr(Stdio::null())
        .spawn()
    else {
        return serde_json::json!({"status":"unavailable","error":"helper_spawn_failed"});
    };
    let deadline = Instant::now() + budget.saturating_sub(Duration::from_millis(250));
    let termination = loop {
        match child.try_wait() {
            Ok(Some(status)) => break (!status.success()).then_some("helper_exit_failed"),
            Ok(None)
                if Instant::now() < deadline
                    && fs::metadata(journal)
                        .is_ok_and(|m| m.len() <= crate::codex_resource_probe::MAX_BYTES) =>
            {
                std::thread::sleep(Duration::from_millis(50))
            }
            _ => {
                // Only this exact newly spawned collector is terminated. Target stays live.
                let _ = child.kill();
                let reap_deadline = Instant::now() + Duration::from_millis(250);
                while Instant::now() < reap_deadline {
                    if child.try_wait().is_ok_and(|status| status.is_some()) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                break Some("helper_timeout_or_limit");
            }
        }
    };
    let Ok(file) = fs::File::open(journal) else {
        return serde_json::json!({"status":"unavailable","error":"journal_read_failed"});
    };
    serde_json::to_value(crate::codex_resource_probe::read_summary(
        std::io::BufReader::new(file),
        app_pid,
        termination,
    ))
    .unwrap_or_else(|_| serde_json::json!({"status":"unavailable","error":"summary_encode_failed"}))
}

fn command_diagnostic(output: &std::process::Output) -> CommandDiagnostic {
    CommandDiagnostic {
        exit_code: output.status.code(),
        stdout: bounded_command_text(&output.stdout),
        stderr: bounded_command_text(&output.stderr),
    }
}

#[cfg(windows)]
fn bounded_wait_chain_probe(app_server_pid: u32, journal: &std::path::Path) -> ProbeSummary {
    let Ok(executable) = std::env::current_exe() else {
        return ProbeSummary::unavailable("executable_unavailable");
    };
    let mut command = hidden_command(executable);
    command.args(["--petcrew-wait-chain-probe", &app_server_pid.to_string()]);
    collect_wait_chain_helper(command, app_server_pid, journal, Duration::from_secs(45))
}

fn collect_wait_chain_helper(
    mut command: Command,
    app_server_pid: u32,
    journal: &std::path::Path,
    budget: Duration,
) -> ProbeSummary {
    let Ok(file) = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(journal)
    else {
        return ProbeSummary::unavailable("journal_create_failed");
    };
    let child = command
        .stdout(Stdio::from(file))
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return ProbeSummary::unavailable("helper_spawn_failed");
    };
    let started = Instant::now();
    let deadline = started + budget;
    let termination = loop {
        match child.try_wait() {
            Ok(Some(status)) => break (!status.success()).then_some("helper_exit_failed"),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break Some("helper_timeout_or_wait_failed");
            }
        }
    };
    let Ok(file) = fs::File::open(journal) else {
        return ProbeSummary::unavailable("journal_read_failed");
    };
    let mut result = crate::codex_wait_chain::read_stream(
        std::io::BufReader::new(file.take(4 * 1024 * 1024)),
        app_server_pid,
        termination,
    );
    if termination.is_some() {
        result.elapsed_ms = started.elapsed().as_millis() as u64;
    }
    result
}

fn powershell_output(script: &str) -> Result<String, String> {
    let output = hidden_command("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()
        .map_err(|error| format!("Не удалось проверить Windows: {error}"))?;
    if !output.status.success() {
        return Err("Не удалось проверить процессы Codex в Windows".into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn parse_main_processes(json: &str) -> Result<Vec<u32>, String> {
    if json.is_empty() {
        return Ok(Vec::new());
    }
    let value: serde_json::Value = serde_json::from_str(json)
        .map_err(|_| "Windows вернула некорректный список процессов Codex".to_string())?;
    let rows = match value {
        serde_json::Value::Array(rows) => rows,
        row @ serde_json::Value::Object(_) => vec![row],
        _ => return Err("Windows вернула неожиданный список процессов Codex".into()),
    };
    let mut result = Vec::new();
    for row in rows {
        let process: WindowsProcess = serde_json::from_value(row)
            .map_err(|_| "Windows вернула неполные сведения о процессе Codex".to_string())?;
        let path = process
            .executable_path
            .as_deref()
            .unwrap_or_default()
            .replace('/', "\\")
            .to_ascii_lowercase();
        let command = process.command_line.as_deref().unwrap_or_default();
        if path.contains("\\windowsapps\\openai.codex_")
            && path.ends_with("\\app\\chatgpt.exe")
            && !command.contains("--type=")
        {
            result.push(process.process_id);
        }
    }
    Ok(result)
}

pub(crate) fn main_processes() -> Result<Vec<u32>, String> {
    parse_main_processes(&powershell_output(MAIN_PROCESS_QUERY)?)
}

fn process_exists(pid: u32) -> Result<bool, String> {
    let query = format!(
        "Get-CimInstance Win32_Process -Filter 'ProcessId = {pid}' | Select-Object -ExpandProperty ProcessId"
    );
    Ok(powershell_output(&query)?.trim() == pid.to_string())
}

pub(crate) fn app_server_children(parent_pid: u32) -> Result<Vec<u32>, String> {
    let rows = codex_auth_recovery::bounded_inventory()?;
    Ok(
        app_server_routes(&rows, parent_pid, &codex_bin_prefix()?, Utc::now())
            .into_iter()
            .map(|(server, _, _)| server.process_id)
            .collect(),
    )
}

fn app_server_routes<'a>(
    rows: &'a [ProcessIdentity],
    desktop_pid: u32,
    codex_bin: &str,
    now: DateTime<Utc>,
) -> Vec<(&'a ProcessIdentity, &'a ProcessIdentity, DateTime<Utc>)> {
    let mut found = Vec::new();
    for server in rows {
        if !is_desktop_app_server(server, server.parent_process_id, codex_bin) {
            continue;
        }
        // Keep ambiguous or reused PIDs from being filtered out to a valid-looking route.
        if process_by_pid(rows, server.process_id).is_none() {
            return Vec::new();
        }
        if let Some((transport, birth)) =
            selected_transport(rows, desktop_pid, server.process_id, now)
        {
            found.push((server, transport, birth));
        }
    }
    found.sort_unstable_by_key(|(server, _, _)| server.process_id);
    found
}

#[cfg(test)]
fn parse_app_server_children(
    json: &str,
    parent_pid: u32,
    codex_bin: &str,
) -> Result<Vec<u32>, String> {
    if json.is_empty() || json == "null" {
        return Ok(Vec::new());
    }
    let value: serde_json::Value = serde_json::from_str(json)
        .map_err(|_| "Windows вернула некорректный список App Server Codex".to_string())?;
    let rows = match value {
        serde_json::Value::Array(rows) => rows,
        row @ serde_json::Value::Object(_) => vec![row],
        _ => return Err("Windows вернула неожиданный список App Server Codex".into()),
    };
    if rows.len() > 64 {
        return Err("Слишком много дочерних codex.exe для безопасной проверки".into());
    }
    let mut result = Vec::new();
    for row in rows {
        let process: ProcessIdentity = serde_json::from_value(row)
            .map_err(|_| "Windows вернула неполные сведения о дочернем Codex".to_string())?;
        if is_desktop_app_server(&process, parent_pid, codex_bin) {
            result.push(process.process_id);
        }
    }
    result.sort_unstable();
    Ok(result)
}

fn is_desktop_app_server(row: &ProcessIdentity, parent_pid: u32, codex_bin: &str) -> bool {
    if row.parent_process_id != parent_pid
        || !row.name.eq_ignore_ascii_case("codex.exe")
        || row.creation_date.is_none()
    {
        return false;
    }
    let path = row
        .executable_path
        .as_deref()
        .unwrap_or_default()
        .replace('/', "\\")
        .to_ascii_lowercase();
    let expected_prefix = format!("{}\\", codex_bin.trim_end_matches('\\'));
    if !path.starts_with(&expected_prefix) || !path.ends_with("\\codex.exe") {
        return false;
    }
    let command = row.command_line.as_deref().unwrap_or_default().trim();
    let lower = command.to_ascii_lowercase();
    let Some(executable_end) = lower.rfind("codex.exe") else {
        return false;
    };
    if command[..executable_end + "codex.exe".len()]
        .trim_matches(['\"', ' '])
        .replace('/', "\\")
        .to_ascii_lowercase()
        != path
    {
        return false;
    }
    // Match the exact subcommand token. `exec-server` is a normal Desktop sibling.
    command[executable_end + "codex.exe".len()..]
        .split_whitespace()
        .any(|argument| argument.eq_ignore_ascii_case("app-server"))
}

#[path = "codex_auth_recovery.rs"]
pub(crate) mod codex_auth_recovery;

fn registered_app_id() -> Result<(), String> {
    let script = "Get-StartApps | Where-Object { $_.AppID -eq 'OpenAI.Codex_2p2nqsd0c76g0!App' } | Select-Object -ExpandProperty AppID";
    if powershell_output(script)? == CODEX_AUMID {
        Ok(())
    } else {
        Err("Установленный Codex не найден в меню Windows; перезапуск отменён".into())
    }
}

fn append_restart_attempt(
    path: &std::path::Path,
    stage: &str,
    outcome: &str,
    old_pid: Option<u32>,
    new_pid: Option<u32>,
    target_pid: Option<u32>,
    snapshot_path: Option<&std::path::Path>,
    command: Option<&CommandDiagnostic>,
) -> Result<(), String> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default();
    let record = serde_json::json!({
        "ts_unix": timestamp,
        "stage": stage,
        "outcome": outcome,
        "old_pid": old_pid,
        "new_pid": new_pid,
        "target_pid": target_pid,
        "snapshot_path": snapshot_path.map(|path| path.to_string_lossy().into_owned()),
        "command": command,
    });
    let mut line = serde_json::to_vec(&record)
        .map_err(|_| "Не удалось подготовить строку журнала восстановления Codex".to_string())?;
    line.push(b'\n');
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|_| "Не удалось открыть журнал восстановления Codex".to_string())?;
    file.write_all(&line)
        .and_then(|_| file.sync_all())
        .map_err(|_| "Не удалось сохранить строку журнала восстановления Codex".to_string())
}

fn record_restart_attempt(
    stage: &str,
    outcome: &str,
    old_pid: Option<u32>,
    new_pid: Option<u32>,
    target_pid: Option<u32>,
    snapshot_path: Option<&std::path::Path>,
    command: Option<&CommandDiagnostic>,
) -> Result<(), String> {
    let path = diagnostics_dir()?.join("codex-restart.jsonl");
    append_restart_attempt(
        &path,
        stage,
        outcome,
        old_pid,
        new_pid,
        target_pid,
        snapshot_path,
        command,
    )
}

fn after_journal_start<T>(
    journal_path: &std::path::Path,
    stage: &str,
    old_pid: Option<u32>,
    target_pid: Option<u32>,
    snapshot_path: &std::path::Path,
    action: impl FnOnce() -> T,
) -> Result<T, String> {
    append_restart_attempt(
        journal_path,
        stage,
        "started",
        old_pid,
        None,
        target_pid,
        Some(snapshot_path),
        None,
    )?;
    Ok(action())
}

fn tracked_processes_alive(main_pid: u32, app_server_pids: &[u32]) -> Result<bool, String> {
    if process_exists(main_pid)? {
        return Ok(true);
    }
    for pid in app_server_pids {
        if process_exists(*pid)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn forced_close_args(pid: u32) -> [String; 4] {
    ["/F".into(), "/T".into(), "/PID".into(), pid.to_string()]
}

pub(crate) fn snapshot_preflight_only() -> Result<PathBuf, String> {
    registered_app_id()?;
    let mains = main_processes()?;
    let [main_pid] = mains.as_slice() else {
        return Err("Codex Desktop неоднозначен".into());
    };
    let children = app_server_children(*main_pid)?;
    let current = inventory()?;
    let tree = descendants(&current, *main_pid)?;
    let summary = children
        .first()
        .and_then(|app_server_pid| process_summary(&current, *app_server_pid).ok());
    let path = save_snapshot(*main_pid, &tree, summary.as_ref(), None, "pending", false)?;
    let resources = if let [app_pid] = children.as_slice() {
        Some(bounded_resource_probe(&path, *app_pid))
    } else {
        None
    };
    let probe = if children.len() == 1 {
        bounded_wait_chain_probe(children[0], &path.with_extension("waits.jsonl"))
    } else {
        ProbeSummary::unavailable("app_server_ambiguous")
    };
    finish_snapshot(
        &path,
        *main_pid,
        &tree,
        summary.as_ref(),
        &probe,
        resources.as_ref(),
    )?;
    Ok(path)
}

pub(crate) fn inspect_codex_pressure_blocking() -> Result<CodexPressureResult, String> {
    let mains = main_processes()?;
    let [desktop_pid] = mains.as_slice() else {
        return Err("Не удалось однозначно определить открытый Codex".into());
    };
    let app_servers = app_server_children(*desktop_pid)?;
    let [app_server_pid] = app_servers.as_slice() else {
        return Err("Не удалось однозначно определить App Server Codex".into());
    };
    let current = inventory()?;
    let summary = process_summary(&current, *app_server_pid)?;
    let (tool_app_servers, orphan_tool_app_servers) = tool_app_servers(&current)?;
    let now = Utc::now();
    let routes = app_server_routes(&current, *desktop_pid, &codex_bin_prefix()?, now);
    let [(server, transport, birth)] = routes.as_slice() else {
        return Err("Не удалось однозначно определить поколение App Server Codex".into());
    };
    if server.process_id != *app_server_pid {
        return Err("App Server Codex сменился при проверке".into());
    }
    let birth = Some(*birth);
    let diagnostic_evidence = collect_diagnostic_evidence(*app_server_pid, birth, now);
    let rpc_response_evidence = collect_rpc_response_evidence(transport.process_id, birth, now);
    let rpc_request_evidence = collect_request_trace_evidence(
        *desktop_pid,
        transport.process_id,
        *app_server_pid,
        birth,
        now,
    );
    Ok(CodexPressureResult {
        desktop_pid: *desktop_pid,
        app_server_pid: *app_server_pid,
        descendant_count: summary.descendant_count,
        direct_child_count: summary.direct_child_count,
        runtime_cohort_count: summary.runtime_cohort_count,
        direct_child_names: summary.direct_child_names,
        recent_signals: recent_signal_codes(*app_server_pid, Utc::now()),
        suspected_thread_ids: recent_suspected_thread_ids(*app_server_pid, Utc::now()),
        tool_app_server_count: tool_app_servers.len(),
        orphan_tool_app_server_count: orphan_tool_app_servers.len(),
        orphan_tool_app_server_pids: orphan_tool_app_servers
            .into_iter()
            .map(|row| row.process_id)
            .collect(),
        inspected_at: now.to_rfc3339(),
        diagnostic_evidence,
        rpc_response_evidence,
        rpc_request_evidence,
    })
}

fn same_process_identity(left: &ProcessIdentity, right: &ProcessIdentity) -> bool {
    left.process_id == right.process_id
        && left.parent_process_id == right.parent_process_id
        && left.name == right.name
        && left.creation_date == right.creation_date
        && left.executable_path == right.executable_path
        && left.command_line == right.command_line
}

fn save_orphan_cleanup_snapshot(
    inventory: &[ProcessIdentity],
    candidates: &[ProcessIdentity],
) -> Result<PathBuf, String> {
    if candidates.len() > 32 {
        return Err("Слишком много сиротских tool-серверов для безопасной очистки".into());
    }
    let mut included = BTreeMap::<u32, ProcessIdentity>::new();
    for candidate in candidates {
        for row in descendants(inventory, candidate.process_id)? {
            included.insert(row.process_id, row);
            if included.len() > MAX_SNAPSHOT_DESCENDANTS {
                return Err("Дерево сиротских tool-серверов слишком велико".into());
            }
        }
    }
    let directory = diagnostics_dir()?;
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "Не удалось получить время снимка".to_string())?
        .as_millis();
    let path = directory.join(format!("codex-tool-orphans-{timestamp}.json"));
    let record = serde_json::json!({
        "schema_version": 1,
        "ts_unix_ms": timestamp,
        "selection_rule": "exact_tool_app_server_with_missing_or_reused_parent",
        "candidate_pids": candidates.iter().map(|row| row.process_id).collect::<Vec<_>>(),
        "processes": included.into_values().collect::<Vec<_>>(),
    });
    let bytes = serde_json::to_vec_pretty(&record)
        .map_err(|_| "Не удалось подготовить снимок сиротских tool-серверов".to_string())?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|_| "Не удалось сохранить снимок сиротских tool-серверов".to_string())?;
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|_| "Не удалось завершить снимок сиротских tool-серверов".to_string())?;
    Ok(path)
}

fn cleanup_orphan_tool_app_servers_blocking() -> Result<OrphanCleanupResult, String> {
    let before = inventory()?;
    let (_, candidates) = tool_app_servers(&before)?;
    if candidates.is_empty() {
        return Ok(OrphanCleanupResult {
            snapshot_path: None,
            terminated_pids: Vec::new(),
        });
    }
    let snapshot = save_orphan_cleanup_snapshot(&before, &candidates)?;
    let journal_path = diagnostics_dir()?.join("codex-restart.jsonl");
    let codex_bin = codex_bin_prefix()?;
    let mut terminated = Vec::new();
    for candidate in candidates {
        let fresh = inventory()?;
        let Some(current) = fresh
            .iter()
            .find(|row| row.process_id == candidate.process_id)
        else {
            continue;
        };
        if !same_process_identity(&candidate, current)
            || !is_tool_app_server(current, &codex_bin)
            || !is_orphan_tool_app_server(current, &fresh)
        {
            return Err(format!(
                "Tool-сервер {} изменился; очистка остановлена",
                candidate.process_id
            ));
        }
        let output = after_journal_start(
            &journal_path,
            "cleanup_orphan_tool_app_server",
            None,
            Some(candidate.process_id),
            &snapshot,
            || {
                hidden_command("taskkill.exe")
                    .args(forced_close_args(candidate.process_id))
                    .output()
            },
        )?
        .map_err(|error| format!("Не удалось завершить tool-сервер: {error}"))?;
        let diagnostic = command_diagnostic(&output);
        let _ = record_restart_attempt(
            "cleanup_orphan_tool_app_server",
            if output.status.success() {
                "attempted"
            } else {
                "failed"
            },
            None,
            None,
            Some(candidate.process_id),
            Some(&snapshot),
            Some(&diagnostic),
        );
        if !output.status.success() {
            return Err(format!(
                "Windows не смогла завершить сиротский tool-сервер {}",
                candidate.process_id
            ));
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while process_exists(candidate.process_id)? && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(200));
        }
        if process_exists(candidate.process_id)? {
            return Err(format!(
                "Tool-сервер {} не завершился после команды Windows",
                candidate.process_id
            ));
        }
        terminated.push(candidate.process_id);
        let _ = record_restart_attempt(
            "cleanup_orphan_tool_app_server",
            "success",
            None,
            None,
            Some(candidate.process_id),
            Some(&snapshot),
            Some(&diagnostic),
        );
    }
    Ok(OrphanCleanupResult {
        snapshot_path: Some(snapshot.to_string_lossy().into_owned()),
        terminated_pids: terminated,
    })
}

fn restart_codex_desktop_blocking() -> Result<CodexRestartResult, String> {
    let mut stage = "registration";
    let mut recorded_pid = None;
    let mut snapshot_path = None;
    let mut command_attempt = None;
    let result = (|| {
        record_restart_attempt("registration", "started", None, None, None, None, None)?;
        registered_app_id()?;
        stage = "identify_main";
        record_restart_attempt(stage, "started", None, None, None, None, None)?;
        let candidates = main_processes()?;
        let [old_pid] = candidates.as_slice() else {
            return Err(
                "Не удалось однозначно определить открытый Codex; перезапуск отменён".into(),
            );
        };
        let old_pid = *old_pid;
        recorded_pid = Some(old_pid);
        stage = "identify_children";
        record_restart_attempt(stage, "started", Some(old_pid), None, None, None, None)?;
        let children = app_server_children(old_pid)?;

        stage = "snapshot";
        record_restart_attempt(stage, "started", Some(old_pid), None, None, None, None)?;
        let before = inventory()?;
        let tree = descendants(&before, old_pid)?;
        let main_identity = tree[0].clone();
        let summary = children
            .first()
            .and_then(|app_server_pid| process_summary(&before, *app_server_pid).ok());
        let path = save_snapshot(old_pid, &tree, summary.as_ref(), None, "pending", false)?;
        let journal_path = diagnostics_dir()?.join("codex-restart.jsonl");
        snapshot_path = Some(path.clone());
        record_restart_attempt(
            "snapshot",
            "saved",
            Some(old_pid),
            None,
            None,
            Some(&path),
            None,
        )?;
        let resources = if let [app_pid] = children.as_slice() {
            Some(bounded_resource_probe(&path, *app_pid))
        } else {
            None
        };
        let probe = if children.len() == 1 {
            bounded_wait_chain_probe(children[0], &path.with_extension("waits.jsonl"))
        } else {
            ProbeSummary::unavailable("app_server_ambiguous")
        };
        finish_snapshot(
            &path,
            old_pid,
            &tree,
            summary.as_ref(),
            &probe,
            resources.as_ref(),
        )?;
        if let [app_server_pid] = children.as_slice() {
            if probe.complete() && recent_model_child_timeout(*app_server_pid, Utc::now()) {
                if let Some(target) =
                    unique_deadlocked_direct_child(&tree, *app_server_pid, &probe.waits)
                {
                    stage = "recheck_target_child";
                    record_restart_attempt(
                        stage,
                        "started",
                        Some(old_pid),
                        None,
                        Some(target.process_id),
                        Some(&path),
                        None,
                    )?;
                    let fresh = inventory()?;
                    let still_same = fresh.iter().any(|row| {
                        row.process_id == target.process_id
                            && row.parent_process_id == target.parent_process_id
                            && row.creation_date == target.creation_date
                    });
                    let main_still_same = fresh.iter().any(|row| {
                        row.process_id == old_pid
                            && row.creation_date == main_identity.creation_date
                            && row.name == main_identity.name
                    });
                    if still_same
                        && main_still_same
                        && main_processes()? == vec![old_pid]
                        && app_server_children(old_pid)? == vec![*app_server_pid]
                    {
                        stage = "terminate_target_child";
                        let output = after_journal_start(
                            &journal_path,
                            stage,
                            Some(old_pid),
                            Some(target.process_id),
                            &path,
                            || {
                                hidden_command("taskkill.exe")
                                    .args(["/F", "/PID", &target.process_id.to_string()])
                                    .output()
                            },
                        )?;
                        let stopped = output.as_ref().is_ok_and(|output| output.status.success());
                        command_attempt = Some(match output {
                            Ok(output) => command_diagnostic(&output),
                            Err(error) => CommandDiagnostic {
                                exit_code: None,
                                stdout: String::new(),
                                stderr: bounded_command_text(error.to_string().as_bytes()),
                            },
                        });
                        let _ = record_restart_attempt(
                            stage,
                            if stopped {
                                "command_succeeded"
                            } else {
                                "command_failed"
                            },
                            Some(old_pid),
                            None,
                            Some(target.process_id),
                            Some(&path),
                            command_attempt.as_ref(),
                        );
                        if stopped {
                            let deadline = Instant::now() + Duration::from_secs(10);
                            while process_exists(target.process_id)? && Instant::now() < deadline {
                                std::thread::sleep(Duration::from_millis(200));
                            }
                            if !process_exists(target.process_id)?
                                && process_exists(*app_server_pid)?
                            {
                                return Ok(CodexRestartResult {
                                    old_pid,
                                    new_pid: old_pid,
                                    snapshot_path: path.to_string_lossy().into_owned(),
                                    route: "targeted_attempt",
                                    target_pid: Some(target.process_id),
                                });
                            }
                        }
                        let _ = record_restart_attempt(
                            "terminate_target_child",
                            "failed",
                            Some(old_pid),
                            None,
                            Some(target.process_id),
                            Some(&path),
                            command_attempt.as_ref(),
                        );
                    }
                }
            }
        }

        // Recheck immediately before a destructive action; never select by process name alone.
        stage = "recheck_main";
        record_restart_attempt(
            stage,
            "started",
            Some(old_pid),
            None,
            None,
            Some(&path),
            None,
        )?;
        let rechecked = inventory()?;
        if main_processes()? != vec![old_pid]
            || rechecked
                .iter()
                .find(|row| row.process_id == old_pid)
                .is_none_or(|row| {
                    row.creation_date != main_identity.creation_date
                        || row.name != main_identity.name
                })
        {
            return Err("Процесс Codex изменился до завершения; перезапуск отменён".into());
        }
        stage = "force_close";
        let close =
            match after_journal_start(&journal_path, stage, Some(old_pid), None, &path, || {
                hidden_command("taskkill.exe")
                    .args(forced_close_args(old_pid))
                    .output()
            })? {
                Ok(output) => output,
                Err(error) => {
                    command_attempt = Some(CommandDiagnostic {
                        exit_code: None,
                        stdout: String::new(),
                        stderr: bounded_command_text(error.to_string().as_bytes()),
                    });
                    return Err("Не удалось запустить принудительное завершение Codex".into());
                }
            };
        command_attempt = Some(command_diagnostic(&close));
        let _ = record_restart_attempt(
            stage,
            if close.status.success() {
                "command_succeeded"
            } else {
                "command_failed"
            },
            Some(old_pid),
            None,
            None,
            Some(&path),
            command_attempt.as_ref(),
        );
        if !close.status.success() && tracked_processes_alive(old_pid, &children)? {
            return Err("Windows не смогла принудительно завершить Codex".into());
        }

        stage = "wait_exit";
        let _ = record_restart_attempt(
            stage,
            "started",
            Some(old_pid),
            None,
            None,
            Some(&path),
            None,
        );
        let deadline = Instant::now() + Duration::from_secs(15);
        while tracked_processes_alive(old_pid, &children)? {
            if Instant::now() >= deadline {
                return Err("Старый Codex ещё работает; повторный запуск отменён".into());
            }
            std::thread::sleep(Duration::from_millis(400));
        }
        if !main_processes()?.is_empty() {
            return Err("Появился другой процесс Codex; повторный запуск отменён".into());
        }

        stage = "launch";
        let _ = record_restart_attempt(
            stage,
            "started",
            Some(old_pid),
            None,
            None,
            Some(&path),
            None,
        );
        hidden_command("explorer.exe")
            .arg(format!("shell:AppsFolder\\{CODEX_AUMID}"))
            .spawn()
            .map_err(|error| format!("Не удалось открыть Codex через Windows: {error}"))?;
        stage = "wait_new_main";
        let _ = record_restart_attempt(
            stage,
            "started",
            Some(old_pid),
            None,
            None,
            Some(&path),
            None,
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        let new_pid = loop {
            match main_processes()?.as_slice() {
                [new_pid] if *new_pid != old_pid => {
                    break *new_pid;
                }
                [] => {}
                _ => return Err("Новый процесс Codex неоднозначен; проверьте окно вручную".into()),
            }
            if Instant::now() >= deadline {
                return Err("Windows получила запрос на запуск, но окно Codex не появилось".into());
            }
            std::thread::sleep(Duration::from_millis(500));
        };
        stage = "wait_new_app_server";
        let _ = record_restart_attempt(
            stage,
            "started",
            Some(old_pid),
            Some(new_pid),
            None,
            Some(&path),
            None,
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        while app_server_children(new_pid)?.len() != 1 {
            if Instant::now() >= deadline {
                return Err("Окно Codex открылось, но новый App Server не появился".into());
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        Ok(CodexRestartResult {
            old_pid,
            new_pid,
            snapshot_path: path.to_string_lossy().into_owned(),
            route: "desktop_restarted",
            target_pid: None,
        })
    })();
    let _ = record_restart_attempt(
        stage,
        if result.is_ok() { "success" } else { "failed" },
        recorded_pid,
        result.as_ref().ok().map(|value| value.new_pid),
        result.as_ref().ok().and_then(|value| value.target_pid),
        snapshot_path.as_deref(),
        command_attempt.as_ref(),
    );
    result
}

#[tauri::command]
pub async fn restart_codex_desktop() -> Result<CodexRestartResult, String> {
    tauri::async_runtime::spawn_blocking(restart_codex_desktop_blocking)
        .await
        .map_err(|error| format!("Не удалось выполнить перезапуск Codex: {error}"))?
}

#[tauri::command]
pub async fn inspect_codex_pressure() -> Result<CodexPressureResult, String> {
    tauri::async_runtime::spawn_blocking(inspect_codex_pressure_blocking)
        .await
        .map_err(|error| format!("Не удалось проверить нагрузку Codex: {error}"))?
}

#[tauri::command]
pub async fn cleanup_orphan_tool_app_servers() -> Result<OrphanCleanupResult, String> {
    tauri::async_runtime::spawn_blocking(cleanup_orphan_tool_app_servers_blocking)
        .await
        .map_err(|error| format!("Не удалось очистить сиротские tool-серверы: {error}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_baseline_preserves_first_pending_after_completion_and_rejects_pid_reuse() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let journal = std::env::temp_dir().join(format!("petcrew-request-baseline-{unique}.jsonl"));
        let now = evidence_time("2026-11-12T12:00:00Z");
        let birth = now - chrono::Duration::hours(1);
        let mut initial = crate::codex_request_trace::RequestTraceProjection {
            status: "available".into(),
            pending: vec![],
            recent_failures: vec![],
            network: vec![],
            gap: false,
        };
        initial
            .pending
            .push(crate::codex_request_trace::PendingRequest {
                method: "getAuthStatus".into(),
                request_key: "a".repeat(64),
                received_at: (now - chrono::Duration::minutes(2)).to_rfc3339(),
                age_seconds: 120,
                handling_pid: Some(42),
                connection_id: Some(0),
                wait_owner_status: "unknown".into(),
                process_key: Some("pid:42:01234567-89ab-4cde-8fab-0123456789ab".into()),
            });
        let (saved, first) =
            request_baseline(&journal, 10, Some(42), Some(birth), now, Some(&initial));
        assert_eq!(saved["status"], "saved");
        assert_eq!(
            first.as_ref().unwrap()["pending"].as_array().unwrap().len(),
            1
        );
        let original = fs::read(journal.with_extension("requests.json")).unwrap();
        initial.pending.clear();
        let (preserved, retained) = request_baseline(
            &journal,
            10,
            Some(42),
            Some(birth),
            now + chrono::Duration::minutes(1),
            Some(&initial),
        );
        assert_eq!(preserved["status"], "preserved_existing");
        assert_eq!(retained.unwrap()["pending"].as_array().unwrap().len(), 1);
        assert_eq!(
            fs::read(journal.with_extension("requests.json")).unwrap(),
            original
        );
        let (_, reused) = request_baseline(
            &journal,
            10,
            Some(42),
            Some(birth + chrono::Duration::minutes(1)),
            now,
            Some(&initial),
        );
        assert!(reused.is_none());
        fs::remove_file(journal.with_extension("requests.json")).unwrap();
    }

    #[test]
    fn request_baseline_partial_sidecar_and_write_failure_preserve_main_snapshot() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("petcrew-request-baseline-fail-{unique}.json"));
        let journal = path.with_extension("waits.jsonl");
        let sidecar = journal.with_extension("requests.json");
        fs::write(&sidecar, b"{\"partial\":").unwrap();
        let now = evidence_time("2026-11-12T12:00:00Z");
        let trace = crate::codex_request_trace::RequestTraceProjection {
            status: "available".into(),
            pending: vec![],
            recent_failures: vec![],
            network: vec![],
            gap: false,
        };
        let (info, retained) = request_baseline(
            &journal,
            10,
            Some(42),
            Some(now - chrono::Duration::hours(1)),
            now,
            Some(&trace),
        );
        assert_eq!(info["status"], "preserved_existing");
        assert!(retained.is_none());
        assert_eq!(fs::read(&sidecar).unwrap(), b"{\"partial\":");
        fs::remove_file(&sidecar).unwrap();
        fs::create_dir(&sidecar).unwrap();
        let (info, retained) =
            request_baseline(&journal, 10, Some(42), Some(now), now, Some(&trace));
        assert_eq!(info["status"], "unavailable");
        assert!(retained.is_none());
        write_snapshot_file(
            &path,
            &journal,
            10,
            now.timestamp_millis() as u128,
            &[],
            None,
            None,
            "pending",
            false,
            None,
            None,
        )
        .unwrap();
        let snapshot: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(snapshot["schema_version"], 6);
        assert_eq!(
            snapshot["request_wait_ownership"]["termination_authorized"],
            false
        );
        fs::remove_file(path).unwrap();
        fs::remove_dir(sidecar).unwrap();
    }

    fn owner_fixture() -> (Vec<ProcessIdentity>, serde_json::Value, DateTime<Utc>) {
        let now = evidence_time("2026-11-11T12:00:00Z");
        let mut rows = parse_inventory(r#"[
          {"ProcessId":10,"ParentProcessId":1,"Name":"codex.exe","CreationDate":"2026-11-11T10:00:00Z"},
          {"ProcessId":11,"ParentProcessId":10,"Name":"node_repl.exe","CreationDate":"2026-11-11T10:01:00Z","ExecutablePath":"C:\\Local\\OpenAI\\Codex\\runtimes\\cua_node\\abc\\bin\\node_repl.exe"},
          {"ProcessId":12,"ParentProcessId":11,"Name":"codex.exe","CreationDate":"2026-11-11T10:02:00Z","ExecutablePath":"C:\\Local\\OpenAI\\Codex\\bin\\abc\\codex.exe"}
        ]"#).unwrap();
        rows[0].executable_path = Some("C:\\Local\\OpenAI\\Codex\\bin\\abc\\codex.exe".into());
        let record = serde_json::json!({"version":1,"execId":"aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
          "sessionId":"bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb","turnId":"cccccccc-cccc-cccc-cccc-cccccccccccc",
          "nodeReplPid":11,"kernelPid":12,"startedAtMs":now.timestamp_millis()-1000,
          "prompt":"PRIVATE_SENTINEL","secret":"PRIVATE_SENTINEL"});
        (rows, record, now)
    }

    #[test]
    fn active_owner_exact_current_execution_is_allowlisted() {
        let (rows, record, now) = owner_fixture();
        let out = exec_owner_record(
            &record,
            "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa.json",
            &rows,
            10,
            now,
            std::path::Path::new("C:\\Local"),
        )
        .unwrap();
        assert_eq!(out["status"], "verified_active_execution");
        assert_eq!(out["termination_authorized"], false);
        assert!(!out.to_string().contains("PRIVATE_SENTINEL"));
    }

    #[test]
    fn active_owner_rejects_pid_reuse_wrong_image_parent_and_birth() {
        let (rows, record, now) = owner_fixture();
        for change in 0..5 {
            let mut changed = rows.clone();
            match change {
                0 => changed[1].name = "DllHost.exe".into(),
                1 => changed[1].parent_process_id = 99,
                2 => changed[2].executable_path = Some("C:\\Other\\codex.exe".into()),
                3 => changed[2].creation_date = Some("2026-11-11T12:01:00Z".into()),
                _ => changed[2].creation_date = None,
            }
            let out = exec_owner_record(
                &record,
                "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa.json",
                &changed,
                10,
                now,
                std::path::Path::new("C:\\Local"),
            )
            .unwrap();
            assert_ne!(out["status"], "verified_active_execution");
        }
    }

    #[test]
    fn active_owner_absent_old_future_and_malformed_are_explicit() {
        let (rows, mut record, now) = owner_fixture();
        let filename = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa.json";
        let local = std::path::Path::new("C:\\Local");
        assert_eq!(
            exec_owner_record(&record, filename, &[], 10, now, local).unwrap()["status"],
            "process_absent"
        );
        for offset in [-10_000_000, 1] {
            record["startedAtMs"] = serde_json::json!(now.timestamp_millis() + offset);
            assert_eq!(
                exec_owner_record(&record, filename, &rows, 10, now, local).unwrap()["status"],
                "stale_or_future_execution"
            );
        }
        record["sessionId"] = serde_json::json!("arbitrary text");
        assert!(exec_owner_record(&record, filename, &rows, 10, now, local).is_none());
    }

    #[test]
    fn active_owner_file_read_is_bounded_and_keeps_snapshot_available() {
        let (_, record, now) = owner_fixture();
        let directory = std::env::temp_dir().join(format!(
            "petcrew-owner-test-{}-{}",
            std::process::id(),
            now.timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir(&directory).unwrap();
        let valid = directory.join("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa.json");
        fs::write(&valid, serde_json::to_vec(&record).unwrap()).unwrap();
        let oversized = directory.join("dddddddd-dddd-dddd-dddd-dddddddddddd.json");
        fs::write(&oversized, vec![b'x'; 8193]).unwrap();
        let out =
            active_exec_owners_in(&directory, &[], 10, now, std::path::Path::new("C:\\Local"));
        assert_eq!(out["records"].as_array().unwrap().len(), 1);
        assert_eq!(out["rejected"], 1);
        assert!(!out.to_string().contains("PRIVATE_SENTINEL"));
        fs::remove_file(valid).unwrap();
        fs::remove_file(oversized).unwrap();
        fs::remove_dir(&directory).unwrap();
        assert_eq!(
            active_exec_owners_in(&directory, &[], 10, now, std::path::Path::new("C:\\Local"))
                ["status"],
            "missing"
        );
    }

    #[test]
    fn active_owner_baseline_survives_finalization_and_io_failure_is_metadata() {
        let directory = std::env::temp_dir().join(format!(
            "petcrew-owner-baseline-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&directory).unwrap();
        let journal = directory.join("snapshot.waits.jsonl");
        let original = serde_json::json!({"records":[{"session_id":"test-owner"}]});
        assert_eq!(save_owner_baseline(&journal, &original)["status"], "saved");
        assert_eq!(
            save_owner_baseline(&journal, &serde_json::json!({"records":[]}))["status"],
            "preserved_existing"
        );
        let path = journal.with_extension("owners.json");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).unwrap(),
            original
        );
        assert_eq!(
            save_owner_baseline(&directory.join("missing/sub/waits.jsonl"), &original)["status"],
            "unavailable"
        );
        fs::remove_file(path).unwrap();
        fs::remove_dir(directory).unwrap();
    }

    #[test]
    #[ignore = "manual read-only own active execution fixture; writes project evidence only"]
    fn live_active_owner_snapshot() {
        let directory = PathBuf::from(
            std::env::var_os("PETCREW_OWNER_EVIDENCE_DIR")
                .expect("project evidence directory required"),
        );
        assert!(directory.is_dir());
        let mains = main_processes().unwrap();
        assert_eq!(mains.len(), 1);
        let servers = app_server_children(mains[0]).unwrap();
        assert_eq!(servers.len(), 1);
        let all = inventory().unwrap();
        let tree = descendants(&all, mains[0]).unwrap();
        let summary = process_summary(&all, servers[0]).unwrap();
        let now = Utc::now();
        let path = directory.join("live-owner-snapshot.json");
        let journal = path.with_extension("waits.jsonl");
        write_snapshot_file(
            &path,
            &journal,
            mains[0],
            now.timestamp_millis() as u128,
            &tree,
            Some(&summary),
            None,
            "not_run",
            false,
            None,
            None,
        )
        .unwrap();
        let snapshot: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let records = snapshot["active_exec_owners"]["records"]
            .as_array()
            .unwrap();
        assert!(records.iter().any(
            |r| r["session_id"] == "01a00000-0000-7000-8000-1f159f67708b"
                && r["status"] == "verified_active_execution"
        ));
        let baseline: serde_json::Value =
            serde_json::from_slice(&fs::read(journal.with_extension("owners.json")).unwrap())
                .unwrap();
        assert_eq!(baseline, snapshot["active_exec_owners"]);
        assert!(!snapshot.to_string().contains("PRIVATE_SENTINEL"));
    }

    fn evidence_time(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn evidence_text(data: impl Into<String>) -> EvidenceInput {
        EvidenceInput::Text {
            data: data.into(),
            truncated_start: false,
        }
    }

    fn signal_fixture(pid: u32, uuid: &str, code: &str, when: &str) -> String {
        format!(
            "{}\n",
            serde_json::json!({ "process_uuid": format!("pid:{pid}:{uuid}"), "code": code, "occurred_at": when,
            "prompt": "PROMPT_SENTINEL_61007", "token": "TOKEN_SENTINEL_61007" })
        )
    }

    fn response_fixture(when: &str, method: &str, error: &str, pending: bool) -> String {
        format!("{when} info [AppServerConnection] response_routed broadcastFallback=false conversationId=PROMPT_SENTINEL_61007 durationMs=3 errorCode={error} hadInternalHandler=false hadPending={pending} method={method} requestId=TOKEN_SENTINEL_61007 queueWaitMs=0\r\n")
    }

    #[test]
    fn evidence_creation_dates_support_rfc3339_and_powershell_json() {
        let date = evidence_time("2026-10-07T20:00:00Z");
        assert_eq!(process_birth(Some("2026-10-07T23:00:00+03:00")), Some(date));
        assert_eq!(
            process_birth(Some(&format!("/Date({})/", date.timestamp_millis()))),
            Some(date)
        );
        assert_eq!(
            process_birth(Some(&format!("/Date({}+0300)/", date.timestamp_millis()))),
            Some(date)
        );
        for invalid in [
            None,
            Some("20261007200000"),
            Some("/Date(invalid)/"),
            Some("/Date(1+oops)/"),
        ] {
            assert_eq!(process_birth(invalid), None);
        }
    }

    #[test]
    fn evidence_generation_requires_unique_current_inventory_births() {
        let now = evidence_time("2026-10-07T20:30:00Z");
        let mut rows = parse_inventory(r#"[{"ProcessId":7,"ParentProcessId":1,"Name":"ChatGPT.exe","CreationDate":"2026-10-07T20:00:00Z"},{"ProcessId":42,"ParentProcessId":7,"Name":"codex.exe","CreationDate":"2026-10-07T20:10:00Z"}]"#).unwrap();
        assert_eq!(
            selected_generation(&rows, 7, 42, now),
            Some(evidence_time("2026-10-07T20:10:00Z"))
        );
        rows[1].creation_date = Some("unknown".into());
        assert_eq!(selected_generation(&rows, 7, 42, now), None);
        rows[1].creation_date = Some("2026-10-07T19:59:00Z".into());
        assert_eq!(selected_generation(&rows, 7, 42, now), None);
        rows[1].creation_date = Some("2026-10-07T20:31:00Z".into());
        assert_eq!(selected_generation(&rows, 7, 42, now), None);
        rows[1].creation_date = Some("2026-10-07T20:10:00Z".into());
        rows.push(rows[1].clone());
        assert_eq!(selected_generation(&rows, 7, 42, now), None);
    }

    #[test]
    fn evidence_reports_missing_unreadable_oversized_and_unknown_generation() {
        let now = evidence_time("2026-10-07T20:30:00Z");
        let birth = Some(evidence_time("2026-10-07T20:00:00Z"));
        for (input, status) in [
            (EvidenceInput::Missing, "missing"),
            (EvidenceInput::Unreadable, "unreadable"),
            (EvidenceInput::Oversized, "oversized"),
        ] {
            let result = diagnostic_evidence_in(&[input], 42, birth, now);
            assert_eq!(result.status, status);
            assert!(result.last_failure.is_none());
        }
        let unknown = diagnostic_evidence_in(&[evidence_text("")], 42, None, now);
        assert_eq!(unknown.status, "generation_unknown");
        let empty = diagnostic_evidence_in(&[evidence_text("")], 42, birth, now);
        assert_eq!(empty.status, "available");
        assert!(empty.latest_event_at.is_none());
    }

    #[test]
    fn evidence_retains_valid_facts_in_partial_jsonl_and_rotated_sources() {
        let now = evidence_time("2026-10-07T20:30:00Z");
        let birth = Some(evidence_time("2026-10-07T20:00:00Z"));
        let valid = signal_fixture(
            42,
            "generation-a",
            "appserver_timeout",
            "2026-10-07T20:10:00Z",
        );
        for inputs in [
            vec![evidence_text(format!("broken\n{valid}unfinished"))],
            vec![EvidenceInput::Missing, evidence_text(&valid)],
            vec![EvidenceInput::Unreadable, evidence_text(&valid)],
            vec![EvidenceInput::Oversized, evidence_text(&valid)],
        ] {
            let result = diagnostic_evidence_in(&inputs, 42, birth, now);
            assert_eq!(result.status, "partial");
            assert_eq!(
                result.last_failure.as_ref().unwrap().code,
                "appserver_timeout"
            );
        }
    }

    #[test]
    fn evidence_keeps_old_hard_failure_beyond_ten_minutes_and_128_rows() {
        let now = evidence_time("2026-10-07T20:30:00Z");
        let birth = Some(evidence_time("2026-10-07T20:00:00Z"));
        let mut data = signal_fixture(
            42,
            "generation-a",
            "codex_api_access_denied",
            "2026-10-07T20:01:00Z",
        );
        for _ in 0..150 {
            data.push_str(&signal_fixture(
                42,
                "generation-a",
                "request_pressure",
                "2026-10-07T20:29:00Z",
            ));
        }
        let result = diagnostic_evidence_in(&[evidence_text(&data)], 42, birth, now);
        assert_eq!(result.status, "available");
        assert_eq!(
            result.last_failure.as_ref().unwrap().code,
            "codex_api_access_denied"
        );
        assert_eq!(
            result.last_failure.as_ref().unwrap().occurred_at,
            "2026-10-07T20:01:00+00:00"
        );
        assert_eq!(
            result.latest_event_at.as_deref(),
            Some("2026-10-07T20:29:00+00:00")
        );
        assert_eq!(
            recent_signal_codes_in(&data, 42, now),
            vec!["request_pressure"]
        );
    }

    #[test]
    fn evidence_excludes_foreign_pid_reused_pid_previous_generation_and_future_rows() {
        let now = evidence_time("2026-10-07T20:30:00Z");
        let birth = Some(evidence_time("2026-10-07T20:10:00Z"));
        let data = signal_fixture(41, "foreign", "appserver_timeout", "2026-10-07T20:29:00Z")
            + &signal_fixture(42, "old", "appserver_timeout", "2026-10-07T20:09:59Z")
            + &signal_fixture(
                42,
                "future",
                "appserver_timeout",
                "2026-10-07T20:30:00.001Z",
            );
        let result = diagnostic_evidence_in(&[evidence_text(data)], 42, birth, now);
        assert_eq!(result.status, "available");
        assert!(result.last_failure.is_none());
    }

    #[test]
    fn evidence_ambiguous_process_uuids_fail_closed() {
        let now = evidence_time("2026-10-07T20:30:00Z");
        let birth = Some(evidence_time("2026-10-07T20:00:00Z"));
        let data = signal_fixture(42, "a", "appserver_timeout", "2026-10-07T20:10:00Z")
            + &signal_fixture(42, "b", "request_pressure", "2026-10-07T20:11:00Z");
        let result = diagnostic_evidence_in(&[evidence_text(data)], 42, birth, now);
        assert_eq!(result.status, "generation_unknown");
        assert!(result.last_failure.is_none());
        assert!(result.latest_event_at.is_none());
    }

    #[test]
    fn response_evidence_is_fresh_stale_absent_or_source_unavailable() {
        let now = evidence_time("2026-10-07T20:30:00Z");
        let birth = Some(evidence_time("2026-10-07T20:00:00Z"));
        for (when, status, age) in [
            ("2026-10-07T20:29:59Z", "recent_response", 1),
            ("2026-10-07T20:28:00Z", "recent_response", 120),
            ("2026-10-07T20:27:59Z", "stale_response", 121),
        ] {
            let result = rpc_response_evidence_in(
                &[evidence_text(response_fixture(
                    when,
                    "model/list",
                    "null",
                    true,
                ))],
                birth,
                now,
            );
            assert_eq!(result.status, status);
            assert_eq!(result.age_seconds, Some(age));
            assert_eq!(result.last_method, Some("model/list"));
        }
        for (inputs, source) in [
            (vec![], "missing"),
            (vec![EvidenceInput::Missing], "missing"),
            (vec![EvidenceInput::Unreadable], "unreadable"),
            (vec![EvidenceInput::Oversized], "partial"),
            (vec![evidence_text("")], "available"),
        ] {
            let result = rpc_response_evidence_in(&inputs, birth, now);
            assert_eq!(result.status, "unknown");
            assert_eq!(result.source_status, source);
            assert!(result.last_response_at.is_none());
        }
        assert_eq!(
            rpc_response_evidence_in(&[], None, now).source_status,
            "generation_unknown"
        );
    }

    #[test]
    fn response_evidence_filters_errors_unpending_methods_reset_and_future_rows() {
        let now = evidence_time("2026-10-07T20:30:00Z");
        let birth = Some(evidence_time("2026-10-07T20:10:00Z"));
        let data = response_fixture("2026-10-07T20:29:00Z", "model/list", "403", true)
            + &response_fixture("2026-10-07T20:29:01Z", "model/list", "null", false)
            + &response_fixture("2026-10-07T20:29:02Z", "turn/start", "null", true)
            + &response_fixture("2026-10-07T20:09:59Z", "account/read", "null", true)
            + &response_fixture("2026-10-07T20:30:00.001Z", "thread/list", "null", true)
            + "2026-10-07T20:29:03Z info [OtherConnection] response_routed errorCode=null hadPending=true method=model/list\n";
        let result = rpc_response_evidence_in(&[evidence_text(data)], birth, now);
        assert_eq!(result.status, "unknown");
        assert!(result.last_method.is_none());
    }

    #[test]
    fn response_evidence_accepts_only_complete_crlf_rows_and_retains_partial_facts() {
        let now = evidence_time("2026-10-07T20:30:00Z");
        let birth = Some(evidence_time("2026-10-07T20:00:00Z"));
        let data = response_fixture("2026-10-07T20:29:50Z", "thread/list", "null", true)
            + &response_fixture("2026-10-07T20:29:00Z", "config/read", "null", true)
            + response_fixture("2026-10-07T20:29:59Z", "account/read", "null", true)
                .trim_end_matches(['\r', '\n']);
        let result = rpc_response_evidence_in(
            &[
                EvidenceInput::Text {
                    data,
                    truncated_start: true,
                },
                EvidenceInput::Unreadable,
            ],
            birth,
            now,
        );
        assert_eq!(result.source_status, "partial");
        assert_eq!(result.last_method, Some("config/read"));
        assert_eq!(result.age_seconds, Some(60));
        let duplicated = response_fixture("2026-10-07T20:29:59Z", "model/list", "null", true)
            .replace("queueWaitMs=0", "errorCode=403 queueWaitMs=0");
        assert_eq!(
            rpc_response_evidence_in(&[evidence_text(duplicated)], birth, now).status,
            "unknown"
        );
    }

    #[test]
    fn response_filename_requires_exact_desktop_pid_and_thread_marker() {
        assert!(matches_desktop_log(
            "codex-desktop-2026-10-07-42-t0-abcdef.log",
            42
        ));
        assert!(!matches_desktop_log(
            "codex-desktop-2026-10-07-142-t0-abcdef.log",
            42
        ));
        assert!(!matches_desktop_log(
            "codex-desktop-2026-10-07-42-tool-abcdef.log",
            42
        ));
        assert!(!matches_desktop_log(
            "codex-desktop-2026-10-07-42-t0-abcdef.log.1",
            42
        ));
        assert!(!matches_desktop_log(
            "other-2026-10-07-42-t0-abcdef.log",
            42
        ));
    }

    #[test]
    fn evidence_serialization_keeps_access_failure_after_success_and_excludes_privacy_sentinels() {
        let now = evidence_time("2026-10-07T20:30:00Z");
        let birth = Some(evidence_time("2026-10-07T20:00:00Z"));
        let diagnostic = diagnostic_evidence_in(
            &[evidence_text(signal_fixture(
                42,
                "a",
                "codex_api_access_denied",
                "2026-10-07T20:01:00Z",
            ))],
            42,
            birth,
            now,
        );
        let rpc = rpc_response_evidence_in(
            &[evidence_text(response_fixture(
                "2026-10-07T20:29:59Z",
                "model/list",
                "null",
                true,
            ))],
            birth,
            now,
        );
        let result = CodexPressureResult {
            desktop_pid: 7,
            app_server_pid: 42,
            descendant_count: 0,
            direct_child_count: 0,
            runtime_cohort_count: 0,
            direct_child_names: vec![],
            recent_signals: vec![],
            suspected_thread_ids: vec![],
            tool_app_server_count: 0,
            orphan_tool_app_server_count: 0,
            orphan_tool_app_server_pids: vec![],
            inspected_at: now.to_rfc3339(),
            diagnostic_evidence: diagnostic,
            rpc_response_evidence: rpc,
            rpc_request_evidence: crate::codex_request_trace::RequestTraceProjection {
                status: "missing".into(),
                pending: vec![],
                recent_failures: vec![],
                network: vec![],
                gap: true,
            },
        };
        let serialized = serde_json::to_string(&result).unwrap();
        for sentinel in [
            "PROMPT_SENTINEL_61007",
            "TOKEN_SENTINEL_61007",
            "conversationId",
            "requestId",
            "process_uuid",
            "response_routed",
            "durationMs",
            "prompt",
            "token",
        ] {
            assert!(
                !serialized.contains(sentinel),
                "leaked sentinel/field {sentinel}"
            );
        }
        assert!(serialized.contains("codex_api_access_denied"));
        assert!(serialized.contains("2026-10-07T20:01:00+00:00"));
        assert!(serialized.contains("recent_response"));
        assert!(serialized.contains("model/list"));
        println!("privacy_evidence={serialized}");
    }

    #[test]
    fn model_timeout_must_be_recent_and_from_the_same_app_server() {
        let now = DateTime::parse_from_rfc3339("2026-09-22T19:00:00+03:00")
            .unwrap()
            .with_timezone(&Utc);
        let current = r#"{"code":"model_list_child_exit_timeout","process_uuid":"pid:42:abc","occurred_at":"2026-09-22T18:59:00+03:00"}"#;
        let old = r#"{"code":"model_list_child_exit_timeout","process_uuid":"pid:42:abc","occurred_at":"2026-09-22T18:49:00+03:00"}"#;
        assert!(recent_model_child_timeout_in(current, 42, now));
        assert!(!recent_model_child_timeout_in(current, 43, now));
        assert!(!recent_model_child_timeout_in(old, 42, now));
    }

    #[cfg(windows)]
    #[test]
    fn child_first_requires_a_unique_deadlock_cycle_and_direct_child_identity() {
        let tree = vec![
            ProcessIdentity {
                process_id: 42,
                parent_process_id: 10,
                name: "codex.exe".into(),
                creation_date: Some("a".into()),
                executable_path: None,
                command_line: None,
            },
            ProcessIdentity {
                process_id: 43,
                parent_process_id: 42,
                name: "pwsh.exe".into(),
                creation_date: Some("b".into()),
                executable_path: None,
                command_line: None,
            },
        ];
        let mut wait = ProcessWait {
            owner_thread_id: 1,
            target_process_id: 43,
            wait_ms: 1_000_000,
            cycle: false,
        };
        assert!(unique_deadlocked_direct_child(&tree, 42, &[wait.clone()]).is_none());
        wait.cycle = true;
        assert_eq!(
            unique_deadlocked_direct_child(&tree, 42, &[wait.clone()])
                .unwrap()
                .process_id,
            43
        );
        let other = ProcessWait {
            target_process_id: 44,
            ..wait.clone()
        };
        assert!(unique_deadlocked_direct_child(&tree, 42, &[wait, other]).is_none());
        let mut unproven = tree;
        unproven[1].creation_date = None;
        assert!(unique_deadlocked_direct_child(
            &unproven,
            42,
            &[ProcessWait {
                owner_thread_id: 1,
                target_process_id: 43,
                wait_ms: 1,
                cycle: true
            }]
        )
        .is_none());
    }

    #[test]
    fn accepts_only_the_main_installed_codex_process() {
        let rows = r#"[{"ProcessId":11,"ExecutablePath":"C:\\Program Files\\WindowsApps\\OpenAI.Codex_1_x64__2p2nqsd0c76g0\\app\\ChatGPT.exe","CommandLine":"ChatGPT.exe"},{"ProcessId":12,"ExecutablePath":"C:\\Program Files\\WindowsApps\\OpenAI.Codex_1_x64__2p2nqsd0c76g0\\app\\ChatGPT.exe","CommandLine":"ChatGPT.exe --type=renderer"},{"ProcessId":13,"ExecutablePath":"C:\\Other\\ChatGPT.exe","CommandLine":"ChatGPT.exe"}]"#;
        assert_eq!(parse_main_processes(rows).unwrap(), vec![11]);
    }

    #[test]
    fn current_desktop_routes_require_exact_unique_transport_and_birth_order() {
        let desktop = r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1120.5083.0_x64__2p2nqsd0c76g0\app\ChatGPT.exe";
        let server = r"C:\Profiles\Owner\AppData\Local\OpenAI\Codex\bin\abc\codex.exe";
        let prefix = r"c:\profiles\owner\appdata\local\openai\codex\bin";
        let now = evidence_time("2026-11-30T00:00:00Z");
        let initial = serde_json::json!([
            {"ProcessId":7,"ParentProcessId":1,"Name":"ChatGPT.exe","ExecutablePath":desktop,
             "CommandLine":format!(r#""{desktop}""#), "CreationDate":"2026-11-29T21:00:00Z"},
            {"ProcessId":20,"ParentProcessId":7,"Name":"ChatGPT.exe","ExecutablePath":desktop,
             "CommandLine":format!(r#""{desktop}" --type=utility --utility-sub-type=node.mojom.NodeService"#),
             "CreationDate":"2026-11-29T21:00:01Z"},
            {"ProcessId":42,"ParentProcessId":20,"Name":"codex.exe","ExecutablePath":server,
             "CommandLine":format!(r#""{server}" app-server --analytics-default-enabled"#),
             "CreationDate":"2026-11-29T21:00:02Z"}
        ]);
        let routes = |value: &serde_json::Value| {
            let rows = parse_inventory(&value.to_string()).unwrap();
            app_server_routes(&rows, 7, prefix, now)
                .into_iter()
                .map(|(server, owner, _)| (server.process_id, owner.process_id))
                .collect::<Vec<_>>()
        };
        assert_eq!(routes(&initial), vec![(42, 20)]);
        let mut direct = initial.clone();
        direct[2]["ParentProcessId"] = 7.into();
        assert_eq!(routes(&direct), vec![(42, 7)]);
        let mut ambiguous = initial.clone();
        direct[2]["ProcessId"] = 43.into();
        ambiguous.as_array_mut().unwrap().push(direct[2].clone());
        assert_eq!(routes(&ambiguous), vec![(42, 20), (43, 7)]);
        for (field, value) in [
            ("ParentProcessId", serde_json::json!(1)),
            ("ExecutablePath", serde_json::json!(r"C:\Other\ChatGPT.exe")),
            ("CreationDate", serde_json::json!("2026-11-29T21:00:03Z")),
            ("CommandLine", serde_json::json!("ChatGPT.exe --type=renderer --utility-sub-type=node.mojom.NodeService")),
            ("CommandLine", serde_json::json!("ChatGPT.exe --type=utility --utility-sub-type=network.mojom.NetworkService")),
            ("CommandLine", serde_json::json!("ChatGPT.exe --type=utility --type=renderer --utility-sub-type=node.mojom.NodeService")),
        ] {
            let mut rows = initial.clone();
            rows[1][field] = value;
            assert!(routes(&rows).is_empty(), "{field} must fail closed");
        }
        let mut duplicate_host = initial.clone();
        duplicate_host
            .as_array_mut()
            .unwrap()
            .push(initial[1].clone());
        assert!(routes(&duplicate_host).is_empty());
    }

    #[test]
    fn desktop_app_server_selection_excludes_exec_server_sibling() {
        let path = r"C:\Profiles\Owner\AppData\Local\OpenAI\Codex\bin\abc\codex.exe";
        let prefix = r"c:\profiles\owner\appdata\local\openai\codex\bin";
        let rows = serde_json::json!([
            {
                "ProcessId": 58032, "ParentProcessId": 36960, "Name": "codex.exe",
                "CreationDate": "20261004161311", "ExecutablePath": path,
                "CommandLine": format!(r#""{path}" -c safe app-server --analytics-default-enabled"#)
            },
            {
                "ProcessId": 39352, "ParentProcessId": 36960, "Name": "codex.exe",
                "CreationDate": "20261004161347", "ExecutablePath": path,
                "CommandLine": format!(r#""{path}" exec-server --remote"#)
            }
        ]);
        assert_eq!(
            parse_app_server_children(&rows.to_string(), 36960, prefix).unwrap(),
            vec![58032]
        );
        assert!(parse_app_server_children(&rows.to_string(), 1, prefix)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn desktop_app_server_requires_exact_installed_identity_and_unique_role() {
        let path = r"C:\Profiles\Owner\AppData\Local\OpenAI\Codex\bin\abc\codex.exe";
        let prefix = r"c:\profiles\owner\appdata\local\openai\codex\bin";
        let app = serde_json::json!({
            "ProcessId": 42, "ParentProcessId": 7, "Name": "codex.exe",
            "CreationDate": "20261004161311", "ExecutablePath": path,
            "CommandLine": format!(r#""{path}" app-server --analytics-default-enabled"#)
        });
        assert_eq!(
            parse_app_server_children(&app.to_string(), 7, prefix).unwrap(),
            vec![42]
        );
        assert!(parse_app_server_children("null", 7, prefix)
            .unwrap()
            .is_empty());
        for replacement in [
            serde_json::json!({"ExecutablePath": r"C:\Other\codex.exe"}),
            serde_json::json!({"CreationDate": null}),
            serde_json::json!({"CommandLine": format!(r#""{path}" exec-server --remote"#)}),
        ] {
            let mut invalid = app.clone();
            for (key, value) in replacement.as_object().unwrap() {
                invalid[key] = value.clone();
            }
            assert!(parse_app_server_children(&invalid.to_string(), 7, prefix)
                .unwrap()
                .is_empty());
        }
        let duplicate = serde_json::json!([app.clone(), app]);
        assert_eq!(
            parse_app_server_children(&duplicate.to_string(), 7, prefix)
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn tool_app_server_requires_exact_installed_path_and_stdio_command() {
        let row = ProcessIdentity {
            process_id: 42,
            parent_process_id: 7,
            name: "codex.exe".into(),
            creation_date: Some("20260923140000".into()),
            executable_path: Some(
                r"C:\Profiles\Owner\AppData\Local\OpenAI\Codex\bin\abc\codex.exe".into(),
            ),
            command_line: Some(
                r#""C:\Profiles\Owner\AppData\Local\OpenAI\Codex\bin\abc\codex.exe" app-server --listen stdio://"#.into(),
            ),
        };
        assert!(is_tool_app_server(
            &row,
            r"c:\profiles\owner\appdata\local\openai\codex\bin"
        ));
        let mut desktop = row.clone();
        desktop.command_line = Some("codex.exe app-server --analytics-default-enabled".into());
        assert!(!is_tool_app_server(
            &desktop,
            r"c:\profiles\owner\appdata\local\openai\codex\bin"
        ));
        let mut foreign = row;
        foreign.executable_path = Some(r"C:\Other\codex.exe".into());
        assert!(!is_tool_app_server(
            &foreign,
            r"c:\profiles\owner\appdata\local\openai\codex\bin"
        ));
    }

    #[test]
    fn orphan_requires_missing_or_reused_parent_not_a_live_owner() {
        let rows = parse_inventory(
            r#"[{"ProcessId":10,"ParentProcessId":5,"Name":"node_repl.exe","CreationDate":"20260923135900"},{"ProcessId":42,"ParentProcessId":10,"Name":"codex.exe","CreationDate":"20260923140000"}]"#,
        )
        .unwrap();
        assert!(!is_orphan_tool_app_server(&rows[1], &rows));
        let without_parent = vec![rows[1].clone()];
        assert!(is_orphan_tool_app_server(
            &without_parent[0],
            &without_parent
        ));
        let reused = parse_inventory(
            r#"[{"ProcessId":10,"ParentProcessId":5,"Name":"other.exe","CreationDate":"20260923140100"},{"ProcessId":42,"ParentProcessId":10,"Name":"codex.exe","CreationDate":"20260923140000"}]"#,
        )
        .unwrap();
        assert!(is_orphan_tool_app_server(&reused[1], &reused));
    }

    #[test]
    fn empty_inventory_cannot_target_a_process() {
        assert!(parse_main_processes("").unwrap().is_empty());
        assert!(parse_main_processes("null").is_err());
    }

    #[test]
    fn process_tree_command_is_exact_and_forced() {
        assert_eq!(forced_close_args(1234), ["/F", "/T", "/PID", "1234"]);
    }

    #[test]
    fn snapshot_tree_includes_only_verified_descendants() {
        let rows = parse_inventory(r#"[{"ProcessId":10,"ParentProcessId":1,"Name":"ChatGPT.exe","CreationDate":"20260922100000"},{"ProcessId":11,"ParentProcessId":10,"Name":"codex.exe","CreationDate":"20260922100001"},{"ProcessId":12,"ParentProcessId":11,"Name":"python.exe","CreationDate":"20260922100002"},{"ProcessId":20,"ParentProcessId":1,"Name":"unrelated.exe","CreationDate":"20260922100003"}]"#).unwrap();
        let tree = descendants(&rows, 10).unwrap();
        assert_eq!(
            tree.iter().map(|row| row.process_id).collect::<Vec<_>>(),
            vec![10, 11, 12]
        );
        assert!(!serde_json::to_string(&tree)
            .unwrap()
            .contains("CommandLine"));
    }

    #[test]
    fn pressure_summary_counts_direct_runtime_cohorts_without_guessing_capacity() {
        let rows = parse_inventory(r#"[{"ProcessId":10,"ParentProcessId":1,"Name":"codex.exe","CreationDate":"a"},{"ProcessId":11,"ParentProcessId":10,"Name":"node_repl.exe","CreationDate":"b"},{"ProcessId":12,"ParentProcessId":10,"Name":"python.exe","CreationDate":"c"},{"ProcessId":13,"ParentProcessId":12,"Name":"node.exe","CreationDate":"d"}]"#).unwrap();
        let summary = process_summary(&rows, 10).unwrap();
        assert_eq!(summary.direct_child_count, 2);
        assert_eq!(summary.descendant_count, 3);
        assert_eq!(summary.runtime_cohort_count, 1);
        assert_eq!(summary.direct_child_names.len(), 2);
    }

    #[test]
    fn recent_signals_are_scoped_to_current_app_server_and_ten_minutes() {
        let now = DateTime::parse_from_rfc3339("2026-09-23T10:20:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let data = concat!(
            "{\"code\":\"request_pressure\",\"process_uuid\":\"pid:42:a\",\"occurred_at\":\"2026-09-23T10:19:00Z\"}\n",
            "{\"code\":\"appserver_timeout\",\"process_uuid\":\"pid:43:b\",\"occurred_at\":\"2026-09-23T10:19:00Z\"}\n",
            "{\"code\":\"model_list_child_exit_timeout\",\"process_uuid\":\"pid:42:a\",\"occurred_at\":\"2026-09-23T10:09:59Z\"}\n"
        );
        assert_eq!(
            recent_signal_codes_in(data, 42, now),
            vec!["request_pressure"]
        );
    }

    #[test]
    fn external_failure_codes_are_scoped_to_the_current_app_server() {
        let now = DateTime::parse_from_rfc3339("2026-10-04T12:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let data = concat!(
            "{\"code\":\"codex_api_dns_failure\",\"process_uuid\":\"pid:42:a\",\"occurred_at\":\"2026-10-04T12:29:00Z\"}\n",
            "{\"code\":\"model_list_refresh_timeout\",\"process_uuid\":\"pid:42:a\",\"occurred_at\":\"2026-10-04T12:29:01Z\"}\n",
            "{\"code\":\"codex_api_access_denied\",\"process_uuid\":\"pid:43:b\",\"occurred_at\":\"2026-10-04T12:29:02Z\"}\n",
        );
        assert_eq!(
            recent_signal_codes_in(data, 42, now),
            vec!["codex_api_dns_failure", "model_list_refresh_timeout"]
        );
    }

    #[test]
    fn suspected_threads_are_scoped_validated_recent_and_deduplicated() {
        let now = DateTime::parse_from_rfc3339("2026-09-24T00:20:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let data = concat!(
            "{\"code\":\"turn_input_integrity_error\",\"process_uuid\":\"pid:42:a\",\"occurred_at\":\"2026-09-24T00:19:00Z\",\"thread_id\":\"01A00000-0000-7000-8000-C92C59D480FC\"}\n",
            "{\"code\":\"turn_input_integrity_error\",\"process_uuid\":\"pid:42:a\",\"occurred_at\":\"2026-09-24T00:18:00Z\",\"thread_id\":\"01a00000-0000-7000-8000-c92c59d480fc\"}\n",
            "{\"code\":\"turn_input_integrity_error\",\"process_uuid\":\"pid:43:b\",\"occurred_at\":\"2026-09-24T00:19:00Z\",\"thread_id\":\"01a00000-0000-7000-8000-1f159f67708b\"}\n",
            "{\"code\":\"turn_input_integrity_error\",\"process_uuid\":\"pid:42:a\",\"occurred_at\":\"2026-09-24T00:09:59Z\",\"thread_id\":\"01a00000-0000-7000-8000-1f159f67708b\"}\n",
            "{\"code\":\"turn_input_integrity_error\",\"process_uuid\":\"pid:42:a\",\"occurred_at\":\"2026-09-24T00:19:00Z\",\"thread_id\":\"not-a-thread\"}\n"
        );
        assert_eq!(
            recent_suspected_thread_ids_in(data, 42, now),
            vec!["01a00000-0000-7000-8000-c92c59d480fc"]
        );
    }

    #[test]
    fn taskkill_output_is_bounded_and_single_line() {
        let text = format!("first\r\n{}", "x".repeat(600));
        let bounded = bounded_command_text(text.as_bytes());
        assert!(!bounded.contains(['\r', '\n']));
        assert_eq!(bounded.chars().count(), 512);
    }

    #[test]
    fn restart_journal_is_durable_before_action_and_write_failure_blocks_action() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let file = std::env::temp_dir().join(format!(
            "petcrew-restart-journal-{}-{unique}.jsonl",
            std::process::id()
        ));
        let snapshot = std::path::Path::new("snapshot.json");
        let value = after_journal_start(&file, "force_close", Some(42), None, snapshot, || {
            let line = fs::read_to_string(&file).unwrap();
            let row: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(row["stage"], "force_close");
            assert_eq!(row["outcome"], "started");
            assert_eq!(row["old_pid"], 42);
            7
        })
        .unwrap();
        assert_eq!(value, 7);
        append_restart_attempt(
            &file,
            "force_close",
            "command_succeeded",
            Some(42),
            None,
            None,
            Some(snapshot),
            None,
        )
        .unwrap();
        let lines = fs::read_to_string(&file).unwrap();
        assert_eq!(lines.lines().count(), 2);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(lines.lines().last().unwrap()).unwrap()
                ["outcome"],
            "command_succeeded"
        );
        fs::remove_file(&file).unwrap();

        let missing_parent = std::env::temp_dir()
            .join(format!(
                "petcrew-missing-journal-parent-{}-{unique}",
                std::process::id()
            ))
            .join("journal.jsonl");
        let mut action_called = false;
        assert!(after_journal_start(
            &missing_parent,
            "force_close",
            Some(42),
            None,
            snapshot,
            || { action_called = true },
        )
        .is_err());
        assert!(!action_called);
    }

    #[test]
    fn snapshot_survives_helper_timeout_and_atomic_finalization_keeps_journal_identity() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "petcrew-snapshot-{}-{unique}.json",
            std::process::id()
        ));
        let journal = path.with_extension("waits.jsonl");
        write_snapshot_file(
            &path,
            &journal,
            42,
            1,
            &[],
            None,
            None,
            "pending",
            false,
            None,
            None,
        )
        .unwrap();
        let baseline_bytes = fs::read(&path).unwrap();
        let baseline: serde_json::Value = serde_json::from_slice(&baseline_bytes).unwrap();
        assert_eq!(baseline["wait_chain_status"], "pending");
        assert_eq!(baseline["schema_version"], 6);
        assert_eq!(
            baseline["request_wait_ownership"]["termination_authorized"],
            false
        );
        assert_eq!(
            baseline["request_wait_ownership"]["request_basis"],
            "current_snapshot"
        );
        assert!(baseline.get("rpc_request_evidence").is_some());
        assert!(baseline["rpc_request_evidence"].is_null());
        assert_eq!(
            baseline["resource_journal"],
            serde_json::json!(journal.with_extension("resources.jsonl"))
        );
        assert_eq!(baseline["resource_probe"]["complete"], false);
        let script = r#"[Console]::Out.WriteLine('{"event":"started","process_id":43,"total_threads":533}'); [Console]::Out.WriteLine('{"event":"thread","owner_thread_id":1,"query_succeeded":true,"win32_error":null,"cycle":false,"nodes":[],"waits":[]}'); [Console]::Out.Flush(); Start-Sleep -Seconds 30"#;
        let mut command = hidden_command("powershell.exe");
        command.args(["-NoProfile", "-NonInteractive", "-Command", script]);
        let probe = collect_wait_chain_helper(command, 43, &journal, Duration::from_secs(3));
        assert_eq!(probe.examined_threads, 1);
        assert_eq!(
            probe.error.as_deref(),
            Some("helper_timeout_or_wait_failed")
        );
        assert!(!probe.complete());
        assert_eq!(fs::read(&path).unwrap(), baseline_bytes);
        let resource_result = serde_json::json!({"status":"partial","error":"helper_timeout_or_limit","complete":false});
        finish_snapshot(&path, 42, &[], None, &probe, Some(&resource_result)).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["wait_chain_probe"]["examined_threads"], 1);
        assert_eq!(saved["wait_chain_journal"], serde_json::json!(journal));
        assert_eq!(saved["resource_journal"], baseline["resource_journal"]);
        assert_eq!(
            saved["rpc_request_evidence"],
            baseline["rpc_request_evidence"]
        );
        assert!(saved["request_wait_ownership"]["wait_chains"]
            .as_array()
            .unwrap()
            .is_empty());
        assert!(saved["request_wait_ownership"]["gaps"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("app_server_pid_unavailable")));
        assert_eq!(
            saved["request_wait_ownership"]["termination_authorized"],
            false
        );
        assert_eq!(saved["resource_probe"]["error"], "helper_timeout_or_limit");
        assert!(fs::read_to_string(&journal).unwrap().lines().count() >= 2);
        assert!(!path.with_extension("complete.tmp").exists());
        fs::remove_file(path).unwrap();
        fs::remove_file(journal).unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn resource_helper_timeout_keeps_first_flushed_line_without_touching_target() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let journal = std::env::temp_dir().join(format!(
            "petcrew-resource-timeout-{}-{unique}.jsonl",
            std::process::id()
        ));
        let script = r#"[Console]::Out.WriteLine('{"event":"started","schema_version":1,"app_server_pid":43,"process_count":1}'); [Console]::Out.Flush(); Start-Sleep -Seconds 30"#;
        let mut command = hidden_command("powershell.exe");
        command.args(["-NoProfile", "-NonInteractive", "-Command", script]);
        let summary = collect_resource_helper(command, 43, &journal, Duration::from_secs(3));
        assert_eq!(summary["status"], "partial");
        assert_eq!(summary["complete"], false);
        assert_eq!(summary["error"], "helper_timeout_or_limit");
        assert!(fs::read_to_string(&journal).unwrap().contains("started"));
        fs::remove_file(journal).unwrap();
    }

    #[test]
    fn large_helper_output_is_read_without_a_pipe_capacity_deadlock() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let journal = std::env::temp_dir().join(format!(
            "petcrew-stream-{}-{unique}.jsonl",
            std::process::id()
        ));
        let script = r#"[Console]::Out.WriteLine('{"event":"started","process_id":43,"total_threads":800}'); 1..800 | ForEach-Object { [Console]::Out.WriteLine(('{"event":"thread","owner_thread_id":' + $_ + ',"query_succeeded":true,"win32_error":null,"cycle":false,"nodes":[],"waits":[]}')) }; [Console]::Out.WriteLine('{"event":"finished","elapsed_ms":1,"truncated":false,"error":null}')"#;
        let mut command = hidden_command("powershell.exe");
        command.args(["-NoProfile", "-NonInteractive", "-Command", script]);
        let probe = collect_wait_chain_helper(command, 43, &journal, Duration::from_secs(10));
        assert!(probe.complete(), "{probe:?}");
        assert!(fs::metadata(&journal).unwrap().len() > 65536);
        fs::remove_file(journal).unwrap();
    }

    #[test]
    fn missing_desktop_cannot_make_a_snapshot_target() {
        let rows = parse_inventory("[]").unwrap();
        assert!(descendants(&rows, 10).is_err());
    }

    #[test]
    fn system_idle_pid_zero_does_not_invalidate_the_windows_inventory() {
        let rows = parse_inventory(r#"[{"ProcessId":0,"ParentProcessId":0,"Name":"System Idle Process","CreationDate":"2026-09-22T10:55:15+03:00"},{"ProcessId":10,"ParentProcessId":1,"Name":"ChatGPT.exe","CreationDate":"2026-09-22T11:00:00+03:00"}]"#).unwrap();
        assert_eq!(
            rows.iter().map(|row| row.process_id).collect::<Vec<_>>(),
            vec![10]
        );
        assert_eq!(descendants(&rows, 10).unwrap().len(), 1);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "manual read-only check of the installed Desktop App Server role; no process action"]
    fn live_desktop_app_server_selection_excludes_siblings() {
        let mains = main_processes().unwrap();
        let [main_pid] = mains.as_slice() else {
            panic!("expected exactly one installed Codex Desktop")
        };
        let app_servers = app_server_children(*main_pid).unwrap();
        assert_eq!(app_servers.len(), 1);
        println!("desktop_pid={main_pid} app_server_pid={}", app_servers[0]);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "manual read-only preflight of the installed Codex; saves a snapshot but never restarts"]
    fn live_snapshot_preflight_without_termination() {
        let mains = main_processes().unwrap();
        let [main_pid] = mains.as_slice() else {
            panic!("expected exactly one installed Codex Desktop")
        };
        let current = inventory().unwrap();
        let tree = descendants(&current, *main_pid).unwrap();
        let children = app_server_children(*main_pid).unwrap();
        let summary = children
            .first()
            .and_then(|pid| process_summary(&current, *pid).ok());
        let path =
            save_snapshot(*main_pid, &tree, summary.as_ref(), None, "not_run", false).unwrap();
        assert!(fs::metadata(path).unwrap().len() > 0);
    }
}
