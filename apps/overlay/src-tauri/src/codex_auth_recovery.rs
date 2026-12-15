//! Explicit, bounded recovery of the selected main Codex App Server.
use super::*;
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

const QUERY_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_OUTPUT: usize = 2 * 1024 * 1024;
const TREE_QUERY_BOUNDED: &str = r#"$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[System.Text.UTF8Encoding]::new($false); $rows = @(Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,Name,CreationDate,ExecutablePath,CommandLine); $keep = [System.Collections.Generic.HashSet[uint32]]::new(); if ($retainedRoot -gt 0) { [void]$keep.Add([uint32]$retainedRoot) }; foreach ($r in $rows) { $p = ([string]$r.ExecutablePath).Replace('/','\').ToLowerInvariant(); $c = [string]$r.CommandLine; if ($r.Name -ieq 'ChatGPT.exe' -and $p.Contains('\windowsapps\openai.codex_') -and $p.EndsWith('\app\chatgpt.exe') -and $c -notmatch '--type=') { [void]$keep.Add([uint32]$r.ProcessId) } }; for ($i=0; $i -lt 2048; $i++) { $changed=$false; foreach ($r in $rows) { if ($keep.Contains([uint32]$r.ParentProcessId) -and $keep.Add([uint32]$r.ProcessId)) { $changed=$true } }; if (-not $changed) { break } }; if ($keep.Count -gt 2049) { throw 'bounded descendant limit exceeded' }; @($rows | Where-Object { $keep.Contains([uint32]$_.ProcessId) }) | ConvertTo-Json -Compress"#;

#[derive(Clone, Debug, Serialize)]
pub struct AuthRecoveryResult {
    pub status: &'static str,
    pub desktop_pid: Option<u32>,
    pub previous_server_pid: Option<u32>,
    pub replacement_server_pid: Option<u32>,
    pub snapshot_path: Option<String>,
    pub remaining_tool_descendants: Option<usize>,
    pub detail: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Eligibility {
    Eligible,
    Healthy,
    EvidenceIncomplete,
}

fn eligible(
    trace: &crate::codex_request_trace::RequestTraceProjection,
    rpc: &RpcResponseEvidence,
    now: DateTime<Utc>,
) -> Eligibility {
    if !matches!(trace.status.as_str(), "available" | "partial") {
        return Eligibility::EvidenceIncomplete;
    }
    let auth = |m: &str| m == "getAuthStatus" || m == "account/read";
    let fresh_auth_success = (rpc.source_status == "available"
        && rpc.last_method.is_some_and(auth))
    .then(|| rpc.last_response_at.as_deref())
    .flatten()
    .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
    .map(|at| at.with_timezone(&Utc))
    .filter(|at| *at <= now);
    // Positive timeout evidence survives unrelated gaps in request correlation.
    // read_projection already restricts these events to the selected Desktop
    // generation and App Server birth. The independent complete response log
    // must still be available, and a later auth success cancels eligibility.
    let timeout = rpc.source_status == "available"
        && trace.recent_failures.iter().any(|row| {
            row.method.as_deref().is_some_and(auth)
                && row.code.to_ascii_lowercase().contains("timeout")
                && DateTime::parse_from_rfc3339(&row.occurred_at)
                    .ok()
                    .is_some_and(|at| {
                        let age = now
                            .signed_duration_since(at.with_timezone(&Utc))
                            .num_seconds();
                        (0..=120).contains(&age)
                    })
                && !fresh_auth_success.is_some_and(|at| {
                    at > DateTime::parse_from_rfc3339(&row.occurred_at)
                        .unwrap()
                        .with_timezone(&Utc)
                })
        });
    if timeout {
        return Eligibility::Eligible;
    }
    // An inferred missing response still requires complete request correlation.
    if trace.status != "available" || trace.gap {
        return Eligibility::EvidenceIncomplete;
    }
    let pending = trace.pending.iter().any(|row| {
        auth(&row.method)
            && row.age_seconds >= 90
            && !fresh_auth_success.is_some_and(|success| {
                DateTime::parse_from_rfc3339(&row.received_at)
                    .ok()
                    .is_some_and(|request| success > request.with_timezone(&Utc))
            })
    });
    if pending {
        Eligibility::Eligible
    } else {
        Eligibility::Healthy
    }
}

fn run_bounded(mut child: Child, timeout: Duration) -> Result<Vec<u8>, String> {
    let stdout = child.stdout.take().ok_or("stdout unavailable")?;
    let stderr = child.stderr.take().ok_or("stderr unavailable")?;
    let out_thread = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = stdout.take((MAX_OUTPUT + 1) as u64).read_to_end(&mut b);
        b
    });
    let err_thread = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = stderr.take(8193).read_to_end(&mut b);
        b
    });
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().map_err(|_| "identity query wait failed")? {
            let out = out_thread
                .join()
                .map_err(|_| "identity query output failed")?;
            let _ = err_thread.join();
            if !status.success() || out.len() > MAX_OUTPUT {
                return Err("identity query failed or exceeded output limit".into());
            }
            return Ok(out);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_thread.join();
            let _ = err_thread.join();
            return Err("identity query timed out".into());
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn bounded_query(script: &str, timeout: Duration) -> Result<Vec<ProcessIdentity>, String> {
    let mut cmd = Command::new("powershell.exe");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let child = cmd
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| "Could not start bounded identity query".to_string())?;
    let bytes = run_bounded(child, timeout)?;
    let text = String::from_utf8(bytes).map_err(|_| "identity query encoding invalid")?;
    super::parse_inventory(&text)
}

fn bounded_inventory_with_root(
    root: u32,
    timeout: Duration,
) -> Result<Vec<ProcessIdentity>, String> {
    // Only a typed numeric identity is interpolated; the query body is fixed.
    bounded_query(
        &format!("$retainedRoot={root}; {TREE_QUERY_BOUNDED}"),
        timeout,
    )
}
pub(super) fn bounded_inventory() -> Result<Vec<ProcessIdentity>, String> {
    bounded_inventory_with_root(0, QUERY_TIMEOUT)
}

fn desktop_rows(rows: &[ProcessIdentity]) -> Vec<ProcessIdentity> {
    rows.iter()
        .filter(|r| {
            r.name.eq_ignore_ascii_case("ChatGPT.exe")
                && r.creation_date.is_some()
                && r.executable_path.as_deref().is_some_and(|p| {
                    p.replace('/', "\\")
                        .to_ascii_lowercase()
                        .contains("\\windowsapps\\openai.codex_")
                        && p.replace('/', "\\")
                            .to_ascii_lowercase()
                            .ends_with("\\app\\chatgpt.exe")
                })
                && !r
                    .command_line
                    .as_deref()
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .contains("--type=")
        })
        .cloned()
        .collect()
}

fn app_route<'a>(
    rows: &'a [ProcessIdentity],
    desktop: &ProcessIdentity,
    now: DateTime<Utc>,
) -> Result<(&'a ProcessIdentity, &'a ProcessIdentity, DateTime<Utc>), String> {
    let routes =
        super::app_server_routes(rows, desktop.process_id, &super::codex_bin_prefix()?, now);
    match routes.as_slice() {
        [route] => Ok(*route),
        _ => Err("App Server identity is ambiguous or unavailable; no process action taken".into()),
    }
}

fn metadata_preflight_snapshot(
    stage: &str,
    reason: &str,
    desktop_pid: Option<u32>,
    server_pid: Option<u32>,
) -> Result<PathBuf, String> {
    let directory = super::diagnostics_dir()?;
    write_metadata_preflight(&directory, stage, reason, desktop_pid, server_pid)
}

fn write_metadata_preflight(
    directory: &std::path::Path,
    stage: &str,
    reason: &str,
    desktop_pid: Option<u32>,
    server_pid: Option<u32>,
) -> Result<PathBuf, String> {
    static NEXT_SNAPSHOT: AtomicU64 = AtomicU64::new(0);
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "Не удалось получить время снимка".to_string())?;
    let timestamp = elapsed.as_nanos();
    let value = serde_json::json!({"schema_version":1,"kind":"auth_recovery_preflight","ts_unix_ms":elapsed.as_millis(),"stage":stage,"reason":reason,"desktop_pid":desktop_pid,"app_server_pid":server_pid});
    let bytes = serde_json::to_vec(&value)
        .map_err(|_| "Не удалось подготовить снимок проверки авторизации".to_string())?;
    let (path, mut file) = loop {
        let sequence = NEXT_SNAPSHOT.fetch_add(1, Ordering::Relaxed);
        let candidate = directory.join(format!(
            "codex-auth-preflight-{timestamp}-{}-{sequence}.json",
            desktop_pid.unwrap_or(0)
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err("Не удалось сохранить снимок проверки авторизации".into()),
        }
    };
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|_| "Не удалось завершить снимок проверки авторизации".to_string())?;
    let journal = directory.join("codex-restart.jsonl");
    super::append_restart_attempt(
        &journal,
        "auth_recovery_preflight",
        stage,
        desktop_pid,
        None,
        server_pid,
        Some(&path),
        None,
    )?;
    Ok(path)
}

fn preflight_result(
    status: &'static str,
    reason: &str,
    desktop: Option<u32>,
    server: Option<u32>,
) -> Result<AuthRecoveryResult, String> {
    let path = metadata_preflight_snapshot(status, reason, desktop, server)?;
    Ok(AuthRecoveryResult {
        status,
        desktop_pid: desktop,
        previous_server_pid: server,
        replacement_server_pid: None,
        snapshot_path: Some(path.to_string_lossy().into_owned()),
        remaining_tool_descendants: Some(0),
        detail: reason.into(),
    })
}

fn preflight_with_callbacks<P, A>(
    trace: &crate::codex_request_trace::RequestTraceProjection,
    rpc: &RpcResponseEvidence,
    now: DateTime<Utc>,
    persist: P,
    action: A,
) -> Result<(Eligibility, PathBuf), String>
where
    P: FnOnce(Eligibility) -> Result<PathBuf, String>,
    A: FnOnce(&Path) -> Result<(), String>,
{
    let decision = eligible(trace, rpc, now);
    let snapshot = persist(decision)?;
    if decision == Eligibility::Eligible {
        action(&snapshot)?;
    }
    Ok((decision, snapshot))
}

pub(super) fn snapshot_metadata_tree(tree: &[ProcessIdentity]) -> Vec<ProcessIdentity> {
    tree.iter()
        .cloned()
        .map(|mut row| {
            row.command_line = None;
            row
        })
        .collect()
}

#[cfg(windows)]
fn terminate_exact_image(row: &ProcessIdentity, expected_suffix: &str) -> Result<(), String> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, TerminateProcess,
        WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    };
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | 0x0010_0000,
            0,
            row.process_id,
        )
    };
    if handle.is_null() {
        return Err("Could not open selected App Server identity".into());
    }
    let result = (|| unsafe {
        let mut birth = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        if GetProcessTimes(handle, &mut birth, &mut exit, &mut kernel, &mut user) == 0 {
            return Err("Selected process birth unavailable".into());
        }
        let ticks = ((birth.dwHighDateTime as u64) << 32) | birth.dwLowDateTime as u64;
        let expected = super::process_birth(row.creation_date.as_deref())
            .and_then(|d| {
                u64::try_from(
                    (d.timestamp() + 11_644_473_600).saturating_mul(10_000_000)
                        + (d.timestamp_subsec_nanos() / 100) as i64,
                )
                .ok()
            })
            .ok_or("Selected process birth invalid")?;
        if ticks / 10_000 != expected / 10_000 {
            return Err("Selected process birth changed".into());
        }
        let mut path = vec![0u16; 32768];
        let mut size = path.len() as u32;
        if QueryFullProcessImageNameW(handle, 0, path.as_mut_ptr(), &mut size) == 0 {
            return Err("Selected process path unavailable".into());
        }
        let actual = String::from_utf16_lossy(&path[..size as usize])
            .replace('/', "\\")
            .to_ascii_lowercase();
        let expected_path = row
            .executable_path
            .as_deref()
            .unwrap_or("")
            .replace('/', "\\")
            .to_ascii_lowercase();
        if actual != expected_path || !actual.ends_with(expected_suffix) {
            return Err("Selected process path changed".into());
        }
        if TerminateProcess(handle, 0xA001) != 0 && WaitForSingleObject(handle, 5000) == 0 {
            Ok(())
        } else {
            Err("Exact App Server termination did not complete".into())
        }
    })();
    unsafe {
        CloseHandle(handle);
    }
    result
}

#[cfg(windows)]
fn terminate_exact(row: &ProcessIdentity) -> Result<(), String> {
    terminate_exact_image(row, "\\codex.exe")
}

#[cfg(not(windows))]
fn terminate_exact(_: &ProcessIdentity) -> Result<(), String> {
    Err("Windows process handles unavailable".into())
}

fn recover_blocking() -> Result<AuthRecoveryResult, String> {
    let before = match bounded_inventory() {
        Ok(rows) => rows,
        Err(error) => {
            return preflight_result(
                "evidence_incomplete",
                &format!("Identity query unavailable: {error}"),
                None,
                None,
            )
        }
    };
    let desktops = desktop_rows(&before);
    let [desktop] = desktops.as_slice() else {
        return preflight_result(
            "evidence_incomplete",
            "Codex Desktop identity is ambiguous or unavailable",
            None,
            None,
        );
    };
    let desktop = desktop.clone();
    let now = Utc::now();
    let (server, transport, birth) = match app_route(&before, &desktop, now) {
        Ok(route) => route,
        Err(error) => {
            return preflight_result(
                "evidence_incomplete",
                &error,
                Some(desktop.process_id),
                None,
            )
        }
    };
    let trace = super::collect_request_trace_evidence(
        desktop.process_id,
        transport.process_id,
        server.process_id,
        Some(birth),
        now,
    );
    let rpc = super::collect_rpc_auth_response_evidence(transport.process_id, Some(birth), now);
    let tree = match super::descendants(&before, desktop.process_id) {
        Ok(value) => value,
        Err(error) => {
            return preflight_result(
                "evidence_incomplete",
                &error,
                Some(desktop.process_id),
                Some(server.process_id),
            )
        }
    };
    let summary = match super::process_summary(&before, server.process_id) {
        Ok(value) => value,
        Err(error) => {
            return preflight_result(
                "evidence_incomplete",
                &error,
                Some(desktop.process_id),
                Some(server.process_id),
            )
        }
    };
    let journal = super::diagnostics_dir()?.join("codex-restart.jsonl");
    let mut full_snapshot_error = None;
    let (decision, snapshot) = preflight_with_callbacks(
        &trace,
        &rpc,
        now,
        |decision| match super::save_snapshot(
            desktop.process_id,
            &tree,
            Some(&summary),
            None,
            "not_collected",
            true,
        ) {
            Ok(snapshot) => {
                super::append_restart_attempt(
                    &journal,
                    "auth_recovery_preflight",
                    match decision {
                        Eligibility::Healthy => "healthy_retained",
                        Eligibility::EvidenceIncomplete => "evidence_incomplete_retained",
                        Eligibility::Eligible => "eligible",
                    },
                    Some(desktop.process_id),
                    None,
                    Some(server.process_id),
                    Some(&snapshot),
                    None,
                )?;
                Ok(snapshot)
            }
            Err(primary) => {
                let fallback = metadata_preflight_snapshot(
                    "full_snapshot_failed",
                    &primary,
                    Some(desktop.process_id),
                    Some(server.process_id),
                )
                .map_err(|fallback_error| {
                    format!("{primary}; metadata snapshot failed: {fallback_error}")
                })?;
                super::append_restart_attempt(
                    &journal,
                    "auth_recovery_preflight",
                    "full_snapshot_failed_retained",
                    Some(desktop.process_id),
                    None,
                    Some(server.process_id),
                    Some(&fallback),
                    None,
                )?;
                full_snapshot_error = Some(primary);
                Ok(fallback)
            }
        },
        |_| Ok(()),
    )?;
    if let Some(error) = full_snapshot_error {
        return Ok(AuthRecoveryResult{status:"evidence_incomplete",desktop_pid:Some(desktop.process_id),previous_server_pid:Some(server.process_id),replacement_server_pid:None,snapshot_path:Some(snapshot.to_string_lossy().into_owned()),remaining_tool_descendants:Some(summary.descendant_count),detail:format!("Full diagnostic snapshot unavailable: {error}; metadata preflight saved; processes retained.")});
    }
    match decision {
        Eligibility::Healthy => {
            return Ok(AuthRecoveryResult {
                status: "healthy",
                desktop_pid: Some(desktop.process_id),
                previous_server_pid: Some(server.process_id),
                replacement_server_pid: None,
                snapshot_path: Some(snapshot.to_string_lossy().into_owned()),
                remaining_tool_descendants: Some(0),
                detail: "Fresh auth evidence; processes retained.".into(),
            });
        }
        Eligibility::EvidenceIncomplete => {
            return Ok(AuthRecoveryResult {
                status: "evidence_incomplete",
                desktop_pid: Some(desktop.process_id),
                previous_server_pid: Some(server.process_id),
                replacement_server_pid: None,
                snapshot_path: Some(snapshot.to_string_lossy().into_owned()),
                remaining_tool_descendants: Some(0),
                detail: "Auth trace incomplete; processes retained.".into(),
            });
        }
        Eligibility::Eligible => {}
    }
    super::append_restart_attempt(
        &journal,
        "auth_recovery",
        "started",
        Some(desktop.process_id),
        None,
        Some(server.process_id),
        Some(&snapshot),
        None,
    )?;
    let outcome = (|| {
        let current = bounded_inventory()?;
        let ds = desktop_rows(&current);
        if ds.len() != 1 || !super::same_process_identity(&desktop, &ds[0]) {
            super::append_restart_attempt(
                &journal,
                "auth_recovery_recheck",
                "desktop_identity_changed",
                Some(desktop.process_id),
                None,
                Some(server.process_id),
                Some(&snapshot),
                None,
            )?;
            return Ok(AuthRecoveryResult {
                status: "desktop_identity_changed",
                desktop_pid: Some(desktop.process_id),
                previous_server_pid: Some(server.process_id),
                replacement_server_pid: None,
                snapshot_path: Some(snapshot.to_string_lossy().into_owned()),
                remaining_tool_descendants: Some(summary.descendant_count),
                detail: "Desktop identity changed; no process action taken.".into(),
            });
        }
        let recheck_now = Utc::now();
        let (current_server, current_transport, recheck_birth) =
            app_route(&current, &desktop, recheck_now)?;
        if !super::same_process_identity(server, current_server)
            || !super::same_process_identity(transport, current_transport)
        {
            return Err("App Server or transport identity changed before action".into());
        }
        let recheck_trace = super::collect_request_trace_evidence(
            desktop.process_id,
            transport.process_id,
            server.process_id,
            Some(recheck_birth),
            recheck_now,
        );
        let recheck_rpc = super::collect_rpc_auth_response_evidence(
            transport.process_id,
            Some(recheck_birth),
            recheck_now,
        );
        match eligible(&recheck_trace, &recheck_rpc, recheck_now) {
            Eligibility::Healthy => {
                super::append_restart_attempt(
                    &journal,
                    "auth_recovery_recheck",
                    "healthy_retained",
                    Some(desktop.process_id),
                    None,
                    Some(server.process_id),
                    Some(&snapshot),
                    None,
                )?;
                return Ok(AuthRecoveryResult {
                    status: "healthy",
                    desktop_pid: Some(desktop.process_id),
                    previous_server_pid: Some(server.process_id),
                    replacement_server_pid: None,
                    snapshot_path: Some(snapshot.to_string_lossy().into_owned()),
                    remaining_tool_descendants: Some(0),
                    detail: "Свежий ответ авторизации; процессы сохранены.".into(),
                });
            }
            Eligibility::EvidenceIncomplete => {
                super::append_restart_attempt(
                    &journal,
                    "auth_recovery_recheck",
                    "evidence_incomplete_retained",
                    Some(desktop.process_id),
                    None,
                    Some(server.process_id),
                    Some(&snapshot),
                    None,
                )?;
                return Ok(AuthRecoveryResult {
                    status: "evidence_incomplete",
                    desktop_pid: Some(desktop.process_id),
                    previous_server_pid: Some(server.process_id),
                    replacement_server_pid: None,
                    snapshot_path: Some(snapshot.to_string_lossy().into_owned()),
                    remaining_tool_descendants: Some(0),
                    detail: "Данные авторизации неполны; процессы сохранены.".into(),
                });
            }
            Eligibility::Eligible => {}
        }
        if !snapshot.is_file() {
            return Err("Saved recovery snapshot unavailable before action".into());
        }
        terminate_exact(server)?;
        let termination_record = super::append_restart_attempt(
            &journal,
            "auth_recovery_terminate",
            "terminated",
            Some(desktop.process_id),
            None,
            Some(server.process_id),
            Some(&snapshot),
            None,
        );
        let status = "awaiting_user_message";
        let outcome_record = super::append_restart_attempt(
            &journal,
            "auth_recovery_outcome",
            status,
            Some(desktop.process_id),
            None,
            Some(server.process_id),
            Some(&snapshot),
            None,
        );
        Ok(AuthRecoveryResult {
            status,
            desktop_pid: Some(desktop.process_id),
            previous_server_pid: Some(server.process_id),
            replacement_server_pid: None,
            snapshot_path: Some(snapshot.to_string_lossy().into_owned()),
            remaining_tool_descendants: None,
            detail: if termination_record.is_ok() && outcome_record.is_ok() {
                "Selected App Server ended; awaiting one message for Desktop-owned initialization."
                    .into()
            } else {
                "Selected App Server ended; preflight snapshot saved; post-action journal incomplete.".into()
            },
        })
    })();
    if outcome.is_err() {
        super::append_restart_attempt(
            &journal,
            "auth_recovery",
            "failed",
            Some(desktop.process_id),
            None,
            Some(server.process_id),
            Some(&snapshot),
            None,
        )?;
    }
    outcome
}

#[tauri::command]
pub async fn recover_codex_auth() -> Result<AuthRecoveryResult, String> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    tauri::async_runtime::spawn_blocking(|| {
    let _guard=match LOCK.get_or_init(||std::sync::Mutex::new(())).try_lock() {
        Ok(guard)=>guard,
        Err(_)=>{
            let path=metadata_preflight_snapshot("busy","Another Codex recovery action is active",None,None);
            return Err(match path {
                Ok(path)=>format!("Another Codex recovery action is active; preflight snapshot: {}",path.display()),
                Err(error)=>format!("Another Codex recovery action is active; preflight snapshot failed: {error}"),
            });
        }
    };
    recover_blocking()
}).await.map_err(|_| "Auth recovery worker failed".to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    fn trace() -> crate::codex_request_trace::RequestTraceProjection {
        crate::codex_request_trace::RequestTraceProjection {
            status: "available".into(),
            pending: vec![],
            recent_failures: vec![],
            network: vec![],
            gap: false,
        }
    }
    fn rpc() -> RpcResponseEvidence {
        RpcResponseEvidence {
            status: "unknown",
            source_status: "available",
            last_response_at: None,
            last_method: None,
            age_seconds: None,
        }
    }
    #[test]
    fn healthy_auth_retains_processes() {
        assert_eq!(eligible(&trace(), &rpc(), Utc::now()), Eligibility::Healthy);
    }
    #[test]
    fn auth_snapshot_tree_drops_command_line_and_keeps_identity_metadata() {
        let source = ProcessIdentity {
            process_id: 31,
            parent_process_id: 7,
            name: "codex.exe".into(),
            creation_date: Some("/Date(1234)/".into()),
            executable_path: Some("C:\\Codex\\codex.exe".into()),
            command_line: Some("private prompt-shaped command".into()),
        };
        let snapshot = snapshot_metadata_tree(&[source.clone()]);
        assert_eq!(snapshot[0].process_id, 31);
        assert_eq!(snapshot[0].executable_path, source.executable_path);
        assert_eq!(snapshot[0].creation_date, source.creation_date);
        assert!(snapshot[0].command_line.is_none());
        assert!(source
            .command_line
            .as_deref()
            .unwrap()
            .contains("private prompt-shaped command"));
    }
    #[test]
    fn production_preflight_persists_before_outcome_and_runs_action_only_when_eligible() {
        let dir = std::env::temp_dir().join(format!(
            "auth-preflight-harness-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, evidence, expected) in [
            (
                "refusal",
                crate::codex_request_trace::RequestTraceProjection {
                    status: "missing".into(),
                    pending: vec![],
                    recent_failures: vec![],
                    network: vec![],
                    gap: false,
                },
                Eligibility::EvidenceIncomplete,
            ),
            ("healthy", trace(), Eligibility::Healthy),
            (
                "eligible",
                {
                    let mut t = trace();
                    t.pending.push(crate::codex_request_trace::PendingRequest {
                        method: "getAuthStatus".into(),
                        request_key: "key".into(),
                        received_at: Utc::now().to_rfc3339(),
                        age_seconds: 90,
                        handling_pid: Some(1),
                        connection_id: Some(0),
                        wait_owner_status: "unknown".into(),
                        process_key: None,
                    });
                    t
                },
                Eligibility::Eligible,
            ),
        ] {
            let mut action_calls = 0;
            let (decision, snapshot) = preflight_with_callbacks(
                &evidence,
                &rpc(),
                Utc::now(),
                |decision| {
                    let stage = match decision {
                        Eligibility::EvidenceIncomplete => "evidence_incomplete",
                        Eligibility::Healthy => "healthy",
                        Eligibility::Eligible => "eligible",
                    };
                    write_metadata_preflight(
                        &dir,
                        stage,
                        &format!("decision={decision:?}"),
                        Some(11),
                        Some(22),
                    )
                },
                |path| {
                    let saved: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
                    assert_eq!(saved["kind"], "auth_recovery_preflight");
                    assert_eq!(saved["desktop_pid"], 11);
                    assert_eq!(saved["app_server_pid"], 22);
                    action_calls += 1;
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(decision, expected);
            assert!(snapshot.exists());
            assert_eq!(action_calls, (expected == Eligibility::Eligible) as usize);
        }
        let first =
            write_metadata_preflight(&dir, "collision", "same identities", Some(11), Some(22))
                .unwrap();
        let second =
            write_metadata_preflight(&dir, "collision", "same identities", Some(11), Some(22))
                .unwrap();
        assert_ne!(first, second);
        assert!(first.exists() && second.exists());
        let mut failed_action_calls = 0;
        assert!(preflight_with_callbacks(
            &trace(),
            &rpc(),
            Utc::now(),
            |_| Err("simulated snapshot failure".into()),
            |_| {
                failed_action_calls += 1;
                Ok(())
            }
        )
        .is_err());
        assert_eq!(failed_action_calls, 0);
        let journal = std::fs::read_to_string(dir.join("codex-restart.jsonl")).unwrap();
        assert!(journal.contains("auth_recovery_preflight"));
        assert!(journal.contains("evidence_incomplete"));
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn old_pending_auth_is_eligible() {
        let mut t = trace();
        t.pending.push(crate::codex_request_trace::PendingRequest {
            method: "getAuthStatus".into(),
            request_key: "hash".into(),
            received_at: Utc::now().to_rfc3339(),
            age_seconds: 90,
            handling_pid: Some(1),
            connection_id: Some(0),
            wait_owner_status: "unknown".into(),
            process_key: None,
        });
        assert_eq!(eligible(&t, &rpc(), Utc::now()), Eligibility::Eligible);
    }
    #[test]
    fn gapped_trace_retains_processes() {
        let mut t = trace();
        t.gap = true;
        assert_eq!(
            eligible(&t, &rpc(), Utc::now()),
            Eligibility::EvidenceIncomplete
        );
    }
    #[test]
    fn explicit_auth_timeout_survives_unrelated_correlation_gap() {
        let now = Utc::now();
        let mut t = trace();
        t.status = "partial".into();
        t.gap = true;
        t.recent_failures
            .push(crate::codex_request_trace::OperationFailure {
                method: Some("getAuthStatus".into()),
                request_key: None,
                occurred_at: (now - chrono::Duration::seconds(20)).to_rfc3339(),
                code: "request_timeout".into(),
            });
        assert_eq!(eligible(&t, &rpc(), now), Eligibility::Eligible);
        let mut r = rpc();
        r.last_method = Some("getAuthStatus");
        r.last_response_at = Some((now - chrono::Duration::seconds(10)).to_rfc3339());
        assert_eq!(eligible(&t, &r, now), Eligibility::EvidenceIncomplete);
        r.source_status = "partial";
        r.last_response_at = None;
        assert_eq!(eligible(&t, &r, now), Eligibility::EvidenceIncomplete);
    }
    #[test]
    fn correlation_gap_requires_positive_current_auth_timeout() {
        let now = Utc::now();
        let mut t = trace();
        t.status = "partial".into();
        t.gap = true;
        t.pending.push(crate::codex_request_trace::PendingRequest {
            method: "getAuthStatus".into(),
            request_key: "hash".into(),
            received_at: (now - chrono::Duration::seconds(110)).to_rfc3339(),
            age_seconds: 110,
            handling_pid: Some(1),
            connection_id: Some(0),
            wait_owner_status: "unknown".into(),
            process_key: None,
        });
        assert_eq!(eligible(&t, &rpc(), now), Eligibility::EvidenceIncomplete);
        for (method, age, code) in [
            (None, 20, "request_timeout"),
            (Some("thread/read"), 20, "request_timeout"),
            (Some("getAuthStatus"), 121, "request_timeout"),
            (Some("getAuthStatus"), -1, "request_timeout"),
            (Some("getAuthStatus"), 20, "operation_failure"),
        ] {
            t.recent_failures = vec![crate::codex_request_trace::OperationFailure {
                method: method.map(str::to_string),
                request_key: None,
                occurred_at: (now - chrono::Duration::seconds(age)).to_rfc3339(),
                code: code.into(),
            }];
            assert_eq!(
                eligible(&t, &rpc(), now),
                Eligibility::EvidenceIncomplete,
                "{method:?} {age} {code}"
            );
        }
        t.status = "unavailable".into();
        t.recent_failures = vec![crate::codex_request_trace::OperationFailure {
            method: Some("getAuthStatus".into()),
            request_key: None,
            occurred_at: now.to_rfc3339(),
            code: "request_timeout".into(),
        }];
        assert_eq!(eligible(&t, &rpc(), now), Eligibility::EvidenceIncomplete);
    }
    #[test]
    fn disk_timeout_is_scoped_to_selected_generation_and_birth() {
        use std::io::Write;
        let now = Utc::now();
        let birth = now - chrono::Duration::seconds(60);
        for (generation, age, expected) in [
            ("desktop-pid:10", 20, Eligibility::Eligible),
            ("desktop-pid:9", 20, Eligibility::EvidenceIncomplete),
            ("desktop-pid:10", 61, Eligibility::EvidenceIncomplete),
        ] {
            let dir = std::env::temp_dir().join(
                format!(
                    "auth-gap-scope-{}-{}-{age}-{generation}",
                    std::process::id(),
                    now.timestamp_nanos_opt().unwrap()
                )
                .replace(':', "_"),
            );
            std::fs::create_dir_all(&dir).unwrap();
            crate::codex_request_trace::write_test_recovery_trace(&dir, now, false, true);
            let mut out = std::fs::OpenOptions::new()
                .append(true)
                .open(dir.join("codex-request-trace.jsonl"))
                .unwrap();
            writeln!(out,"{}",serde_json::json!({"kind":"operation_failure","method":"getAuthStatus","request_key":null,"occurred_at":(now-chrono::Duration::seconds(age)).to_rfc3339(),"code":"request_timeout","generation":generation})).unwrap();
            drop(out);
            let observed =
                crate::codex_request_trace::read_projection(&dir, 10, 10, 42, birth, now);
            assert!(observed.gap);
            assert_eq!(
                eligible(&observed, &rpc(), now),
                expected,
                "{generation} age={age}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
    #[test]
    fn fresh_auth_success_retains_old_pending_but_preserves_newer_stall() {
        let now = Utc::now();
        let mut t = trace();
        t.pending.push(crate::codex_request_trace::PendingRequest {
            method: "getAuthStatus".into(),
            request_key: "hash".into(),
            received_at: (now - chrono::Duration::seconds(110)).to_rfc3339(),
            age_seconds: 110,
            handling_pid: Some(1),
            connection_id: Some(0),
            wait_owner_status: "unknown".into(),
            process_key: None,
        });
        let mut r = rpc();
        r.last_method = Some("getAuthStatus");
        r.last_response_at = Some((now - chrono::Duration::seconds(10)).to_rfc3339());
        assert_eq!(eligible(&t, &r, now), Eligibility::Healthy);
        r.last_response_at = Some((now - chrono::Duration::seconds(120)).to_rfc3339());
        assert_eq!(eligible(&t, &r, now), Eligibility::Eligible);
        r.last_response_at = Some((now + chrono::Duration::seconds(1)).to_rfc3339());
        assert_eq!(eligible(&t, &r, now), Eligibility::Eligible);
        r.last_response_at = Some(now.to_rfc3339());
        r.source_status = "partial";
        assert_eq!(eligible(&t, &r, now), Eligibility::Eligible);
    }
    #[test]
    fn real_disk_projection_drives_safe_auth_decision() {
        let now = Utc::now();
        for (response, gap, expected) in [
            (false, false, Eligibility::Eligible),
            (true, false, Eligibility::Healthy),
            (false, true, Eligibility::EvidenceIncomplete),
        ] {
            let dir = std::env::temp_dir().join(format!(
                "petcrew-auth-flow-{}-{}-{}",
                std::process::id(),
                now.timestamp_nanos_opt().unwrap(),
                response as u8 + 2 * gap as u8
            ));
            std::fs::create_dir_all(&dir).unwrap();
            // Audit history and compact live state have independent lifetimes.
            let mut audit = std::fs::File::create(dir.join("codex-request-trace.jsonl.1")).unwrap();
            use std::io::Write;
            let old = format!(
                "{{\"kind\":\"gap\",\"occurred_at\":\"{}\"}}\n",
                (now - chrono::Duration::days(2)).to_rfc3339()
            );
            for _ in 0..12000 {
                audit.write_all(old.as_bytes()).unwrap();
            }
            drop(audit);
            crate::codex_request_trace::write_test_recovery_trace(&dir, now, response, gap);
            assert!(
                std::fs::metadata(dir.join("codex-request-trace.jsonl.1"))
                    .unwrap()
                    .len()
                    > 512 * 1024
            );
            let observed = crate::codex_request_trace::read_projection(
                &dir,
                10,
                10,
                42,
                now - chrono::Duration::hours(1),
                now,
            );
            let result = eligible(&observed, &rpc(), now);
            let _ = std::fs::remove_dir_all(&dir);
            assert_eq!(result, expected, "response={response} gap={gap}");
        }
    }
    #[test]
    fn later_auth_success_closes_timeout() {
        let now = Utc::now();
        let failed = now - chrono::Duration::seconds(20);
        let mut t = trace();
        t.recent_failures
            .push(crate::codex_request_trace::OperationFailure {
                method: Some("getAuthStatus".into()),
                request_key: None,
                occurred_at: failed.to_rfc3339(),
                code: "timeout".into(),
            });
        let mut r = rpc();
        r.last_method = Some("getAuthStatus");
        r.last_response_at = Some((now - chrono::Duration::seconds(10)).to_rfc3339());
        assert_eq!(eligible(&t, &r, now), Eligibility::Healthy);
    }
    #[test]
    fn success_at_same_time_does_not_close_timeout() {
        let now = Utc::now();
        let mut t = trace();
        t.recent_failures
            .push(crate::codex_request_trace::OperationFailure {
                method: Some("account/read".into()),
                request_key: None,
                occurred_at: now.to_rfc3339(),
                code: "timeout".into(),
            });
        let mut r = rpc();
        r.last_method = Some("account/read");
        r.last_response_at = Some(now.to_rfc3339());
        assert_eq!(eligible(&t, &r, now), Eligibility::Eligible);
    }

    #[test]
    fn young_or_unrelated_pending_retains_processes() {
        let mut t = trace();
        t.pending.push(crate::codex_request_trace::PendingRequest {
            method: "getAuthStatus".into(),
            request_key: "hash".into(),
            received_at: Utc::now().to_rfc3339(),
            age_seconds: 89,
            handling_pid: Some(1),
            connection_id: Some(0),
            wait_owner_status: "unknown".into(),
            process_key: None,
        });
        assert_eq!(eligible(&t, &rpc(), Utc::now()), Eligibility::Healthy);
        t.pending[0].age_seconds = 600;
        t.pending[0].method = "thread/list".into();
        assert_eq!(eligible(&t, &rpc(), Utc::now()), Eligibility::Healthy);
    }
    #[test]
    fn old_timeout_and_unavailable_source_retain_processes() {
        let now = Utc::now();
        let mut t = trace();
        t.recent_failures
            .push(crate::codex_request_trace::OperationFailure {
                method: Some("getAuthStatus".into()),
                request_key: None,
                occurred_at: (now - chrono::Duration::seconds(121)).to_rfc3339(),
                code: "timeout".into(),
            });
        assert_eq!(eligible(&t, &rpc(), now), Eligibility::Healthy);
        t.recent_failures[0].occurred_at = now.to_rfc3339();
        let mut r = rpc();
        r.source_status = "partial";
        assert_eq!(eligible(&t, &r, now), Eligibility::Healthy);
        t.status = "unavailable".into();
        assert_eq!(eligible(&t, &rpc(), now), Eligibility::EvidenceIncomplete);
    }
    #[test]
    fn auth_response_ignores_ordinary_and_prior_generation() {
        let now = Utc::now();
        let birth = now - chrono::Duration::seconds(60);
        let data=format!("{} [AppServerConnection] response_routed errorCode=null hadPending=true method=getAuthStatus\n{} [AppServerConnection] response_routed errorCode=null hadPending=true method=thread/list\n",(birth-chrono::Duration::seconds(1)).to_rfc3339(),now.to_rfc3339());
        let input = [EvidenceInput::Text {
            data,
            truncated_start: false,
        }];
        let r = super::super::rpc_response_evidence_in_methods(
            &input,
            Some(birth),
            now,
            AUTH_RESPONSE_METHODS,
        );
        assert_eq!(r.source_status, "available");
        assert!(r.last_method.is_none());
    }
    #[cfg(windows)]
    #[test]
    #[ignore = "read-only live Desktop selector; requires current host CIM access"]
    fn live_selector_resolves_current_desktop_app_server_and_transport() {
        let rows = bounded_inventory().expect("bounded CIM selector");
        let ds = desktop_rows(&rows);
        let [desktop] = ds.as_slice() else {
            panic!("Desktop identity ambiguous");
        };
        let (server, transport, birth) = app_route(&rows, desktop, Utc::now()).unwrap();
        println!(
            "Read-only selector: Desktop {}; transport {}; App Server {}; birth {}",
            desktop.process_id, transport.process_id, server.process_id, birth
        );
    }

    #[cfg(windows)]
    #[test]
    fn exact_handle_executor_rejects_mismatch_then_stops_only_owned_child() {
        struct ChildGuard(Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        use std::os::windows::process::CommandExt;
        let child = Command::new("powershell.exe")
            .creation_flags(0x0800_0000)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 60",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut child = ChildGuard(child);
        let pid = child.0.id();
        use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
        use windows_sys::Win32::System::Threading::{
            GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        assert!(!h.is_null());
        let mut birth = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        assert_eq!(
            unsafe { GetProcessTimes(h, &mut birth, &mut exit, &mut kernel, &mut user) },
            1
        );
        let ticks = ((birth.dwHighDateTime as u64) << 32) | birth.dwLowDateTime as u64;
        unsafe { CloseHandle(h) };
        let millis = (ticks / 10_000) as i64 - 11_644_473_600_000;
        let image = std::env::var("WINDIR").unwrap()
            + "\\System32\\WindowsPowerShell\\v1.0\\powershell.exe";
        let row = ProcessIdentity {
            process_id: pid,
            parent_process_id: 1,
            name: "powershell.exe".into(),
            creation_date: Some(format!("/Date({millis})/")),
            executable_path: Some(image),
            command_line: Some("powershell.exe -NoProfile -Command Start-Sleep".into()),
        };
        let mut wrong_path = row.clone();
        wrong_path.executable_path = Some("C:\\unrelated\\powershell.exe".into());
        assert!(terminate_exact_image(&wrong_path, "\\powershell.exe").is_err());
        let mut mismatch = row.clone();
        mismatch.creation_date = Some("/Date(0)/".into());
        assert!(terminate_exact_image(&mismatch, "\\powershell.exe").is_err());
        assert!(child.0.try_wait().unwrap().is_none());
        let evidence_root = std::env::var_os("PETCREW_AUTH_TEST_EVIDENCE_DIR").map(PathBuf::from);
        let evidence_dir = evidence_root
            .as_ref()
            .map(|root| root.join(format!("owned-child-{pid}")))
            .unwrap_or_else(|| std::env::temp_dir().join(format!("auth-owned-child-{pid}")));
        std::fs::create_dir_all(&evidence_dir).unwrap();
        let mut pending = trace();
        pending.status = "partial".into();
        pending.gap = true;
        pending
            .recent_failures
            .push(crate::codex_request_trace::OperationFailure {
                method: Some("getAuthStatus".into()),
                request_key: None,
                occurred_at: Utc::now().to_rfc3339(),
                code: "request_timeout".into(),
            });
        let (decision,snapshot)=preflight_with_callbacks(&pending,&rpc(),Utc::now(),|decision|write_metadata_preflight(&evidence_dir,"owned_child_test",&format!("decision={decision:?}"),Some(1),Some(pid)),|path|{
            let saved:serde_json::Value=serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            assert_eq!(saved["app_server_pid"],pid); assert_eq!(saved["kind"],"auth_recovery_preflight");
            assert!(child.0.try_wait().unwrap().is_none());
            assert!(terminate_exact_image(&row,"\\powershell.exe").is_ok());
            println!("auth-preflight-proof: owned_pid={pid}; wrong_path=refused; wrong_birth=refused; snapshot_read_before_executor=true; exact_termination=accepted");
            Ok(())
        }).unwrap();
        assert_eq!(decision, Eligibility::Eligible);
        assert!(snapshot.exists());
        let _ = child.0.wait();
        assert!(child.0.try_wait().unwrap().is_some());
        println!("auth-preflight-proof: owned_pid={pid}; child_exited=true");
        if evidence_root.is_none() {
            let _ = std::fs::remove_dir_all(evidence_dir);
        }
    }
}
