//! On-demand incident evidence. No debugger, suspension, heap dump or network symbols.
//! PSS contexts are walked against live memory; frames are explicitly best-effort.
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::Debug::*;
use windows_sys::Win32::System::Diagnostics::ProcessSnapshotting::*;
use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
use windows_sys::Win32::System::ProcessStatus::*;
use windows_sys::Win32::System::Threading::*;

const MAX_INPUT: u64 = 2 * 1024 * 1024;
pub(crate) const MAX_BYTES: u64 = 8 * 1024 * 1024;
const MAX_PROCESSES: usize = 2048;
const MAX_THREADS: usize = 1024;
const MAX_FRAMES: usize = 48;
const BUDGET: Duration = Duration::from_secs(12);

#[derive(Deserialize)]
struct Baseline {
    desktop_pid: u32,
    app_server_summary: Option<AppServer>,
    processes: Vec<Identity>,
}
#[derive(Deserialize)]
struct AppServer {
    app_server_pid: u32,
}
#[derive(Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Identity {
    process_id: u32,
    parent_process_id: u32,
    name: String,
    creation_date: Option<String>,
}

fn validate_baseline(value: Baseline) -> Result<(u32, Vec<Identity>), &'static str> {
    let pid = value
        .app_server_summary
        .ok_or("app_server_missing")?
        .app_server_pid;
    if value.processes.is_empty() || value.processes.len() > MAX_PROCESSES || pid == 0 {
        return Err("baseline_limit");
    }
    let by_id: HashMap<_, _> = value.processes.iter().map(|p| (p.process_id, p)).collect();
    if by_id.len() != value.processes.len() || by_id.contains_key(&0) {
        return Err("baseline_duplicate_pid");
    }
    let root = by_id.get(&pid).ok_or("app_server_missing")?;
    if root.parent_process_id != value.desktop_pid || !root.name.eq_ignore_ascii_case("codex.exe") {
        return Err("app_server_identity_invalid");
    }
    if !by_id
        .get(&value.desktop_pid)
        .is_some_and(|r| r.name.eq_ignore_ascii_case("ChatGPT.exe"))
    {
        return Err("desktop_identity_invalid");
    }
    if expected_birth(root).is_none() || expected_birth(by_id[&value.desktop_pid]).is_none() {
        return Err("creation_identity_missing");
    }
    for row in &value.processes {
        if row.name.len() > 100 {
            return Err("baseline_name_limit");
        }
        let mut seen = HashSet::new();
        let mut current = row.process_id;
        while current != value.desktop_pid {
            if !seen.insert(current) {
                return Err("baseline_cycle");
            }
            current = by_id
                .get(&current)
                .ok_or("baseline_parent_missing")?
                .parent_process_id;
        }
    }
    // Root first, then descendants and Desktop; early records survive budget exhaustion.
    let mut rows = value.processes;
    rows.sort_by_key(|r| (r.process_id != pid, r.process_id));
    Ok((pid, rows))
}

fn expected_birth(row: &Identity) -> Option<u64> {
    let text = row.creation_date.as_deref()?;
    // Windows PowerShell 5.1 CIM ConvertTo-Json uses Microsoft JSON dates.
    if let Some(ms) = text
        .strip_prefix("/Date(")
        .and_then(|s| s.strip_suffix(")/"))
    {
        let ms = ms.parse::<i64>().ok()? as i128;
        return u64::try_from(ms * 10_000 + 116_444_736_000_000_000i128).ok();
    }
    let date = chrono::DateTime::parse_from_rfc3339(text).ok()?;
    let ticks = (date.timestamp() as i128 + 11_644_473_600i128) * 10_000_000
        + date.timestamp_subsec_nanos() as i128 / 100;
    u64::try_from(ticks).ok()
}
fn ticks(time: FILETIME) -> u64 {
    ((time.dwHighDateTime as u64) << 32) | time.dwLowDateTime as u64
}
struct OwnedHandle(HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}
fn open_identity(row: &Identity, read_memory: bool) -> Result<OwnedHandle, &'static str> {
    let rights = if read_memory {
        PROCESS_QUERY_INFORMATION | PROCESS_VM_READ
    } else {
        PROCESS_QUERY_LIMITED_INFORMATION
    };
    let handle = unsafe { OpenProcess(rights, 0, row.process_id) };
    if handle.is_null() {
        return Err("process_open_denied_or_exited");
    }
    let handle = OwnedHandle(handle);
    let mut birth = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    if unsafe { GetProcessTimes(handle.0, &mut birth, &mut exit, &mut kernel, &mut user) } == 0 {
        return Err("process_identity_unavailable");
    }
    if ticks(birth).abs_diff(expected_birth(row).ok_or("creation_identity_missing")?) > 10_000 {
        return Err("process_identity_changed");
    }
    let mut code = 0;
    if unsafe { GetExitCodeProcess(handle.0, &mut code) } == 0 || code != 259 {
        return Err("process_exited");
    }
    Ok(handle)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame {
    address: u64,
    module: Option<String>,
    offset: Option<u64>,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
enum Record {
    Started {
        schema_version: u32,
        app_server_pid: u32,
        process_count: usize,
    },
    SystemMemory {
        physical_total_bytes: u64,
        physical_available_bytes: u64,
        commit_total_bytes: u64,
        commit_limit_bytes: u64,
    },
    ProcessMemory {
        process_id: u32,
        working_set_bytes: Option<u64>,
        private_commit_bytes: Option<u64>,
        peak_working_set_bytes: Option<u64>,
        peak_commit_bytes: Option<u64>,
        page_fault_count: Option<u32>,
        handle_count: Option<u32>,
        kernel_time_100ns: Option<u64>,
        user_time_100ns: Option<u64>,
        error: Option<String>,
    },
    ThreadStack {
        process_id: u32,
        thread_id: u32,
        sample: u8,
        captured_at_100ns: u64,
        kernel_time_100ns: u64,
        user_time_100ns: u64,
        best_effort: bool,
        frames: Vec<Frame>,
        error: Option<String>,
    },
    Error {
        stage: String,
        code: String,
    },
    Finished {
        elapsed_ms: u64,
        truncated: bool,
        error: Option<String>,
    },
}
struct Journal<W: Write> {
    writer: W,
    bytes: u64,
    sync_stdout: bool,
}
impl<W: Write> Journal<W> {
    fn emit(&mut self, record: &Record) -> std::io::Result<()> {
        // One bounded record only; no whole-snapshot serialization.
        let data = serde_json::to_vec(record)?;
        if self.bytes + data.len() as u64 + 1 > MAX_BYTES {
            return Err(std::io::ErrorKind::FileTooLarge.into());
        }
        self.writer.write_all(&data)?;
        self.writer.write_all(b"\n")?;
        self.writer.flush()?;
        self.bytes += data.len() as u64 + 1;
        if self.sync_stdout {
            use std::os::windows::io::FromRawHandle;
            use windows_sys::Win32::System::Console::{GetStdHandle, STD_OUTPUT_HANDLE};
            let h = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
            if h.is_null() || h == INVALID_HANDLE_VALUE {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            let file = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_handle(h) });
            file.sync_data()?;
        }
        Ok(())
    }
}
fn process_memory(row: &Identity) -> Record {
    let mut record = Record::ProcessMemory {
        process_id: row.process_id,
        working_set_bytes: None,
        private_commit_bytes: None,
        peak_working_set_bytes: None,
        peak_commit_bytes: None,
        page_fault_count: None,
        handle_count: None,
        kernel_time_100ns: None,
        user_time_100ns: None,
        error: None,
    };
    if let Record::ProcessMemory {
        working_set_bytes,
        private_commit_bytes,
        peak_working_set_bytes,
        peak_commit_bytes,
        page_fault_count,
        handle_count,
        kernel_time_100ns,
        user_time_100ns,
        error,
        ..
    } = &mut record
    {
        match open_identity(row, false) {
            Err(code) => *error = Some(code.into()),
            Ok(h) => unsafe {
                let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
                counters.cb = std::mem::size_of_val(&counters) as u32;
                if GetProcessMemoryInfo(
                    h.0,
                    (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
                    counters.cb,
                ) != 0
                {
                    *working_set_bytes = Some(counters.WorkingSetSize as u64);
                    *private_commit_bytes = Some(counters.PrivateUsage as u64);
                    *peak_working_set_bytes = Some(counters.PeakWorkingSetSize as u64);
                    *peak_commit_bytes = Some(counters.PeakPagefileUsage as u64);
                    *page_fault_count = Some(counters.PageFaultCount);
                } else {
                    *error = Some("memory_counters_unavailable".into());
                }
                let mut handles = 0;
                if GetProcessHandleCount(h.0, &mut handles) != 0 {
                    *handle_count = Some(handles);
                }
                let mut birth = FILETIME::default();
                let mut exit = FILETIME::default();
                let mut kernel = FILETIME::default();
                let mut user = FILETIME::default();
                if GetProcessTimes(h.0, &mut birth, &mut exit, &mut kernel, &mut user) != 0 {
                    *kernel_time_100ns = Some(ticks(kernel));
                    *user_time_100ns = Some(ticks(user));
                }
            },
        }
    }
    record
}

struct Module {
    base: u64,
    size: u64,
    name: String,
}
fn safe_module(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}
fn modules(pid: u32, process: HANDLE) -> Result<Vec<Module>, &'static str> {
    let h = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid) };
    if h == INVALID_HANDLE_VALUE {
        return Err("module_snapshot_unavailable");
    }
    let h = OwnedHandle(h);
    let mut entry = MODULEENTRY32W::default();
    entry.dwSize = std::mem::size_of_val(&entry) as u32;
    let mut found = unsafe { Module32FirstW(h.0, &mut entry) } != 0;
    let mut result = Vec::new();
    while found && result.len() < 512 {
        let name = String::from_utf16_lossy(
            &entry.szModule[..entry
                .szModule
                .iter()
                .position(|c| *c == 0)
                .unwrap_or(entry.szModule.len())],
        );
        // Local drive images only; never hand a UNC/device path to DbgHelp.
        let image = &entry.szExePath;
        if image.len() > 3
            && (image[0] as u8).is_ascii_alphabetic()
            && image[1] == b':' as u16
            && image[2] == b'\\' as u16
        {
            unsafe {
                SymLoadModuleExW(
                    process,
                    std::ptr::null_mut(),
                    image.as_ptr(),
                    std::ptr::null(),
                    entry.modBaseAddr as u64,
                    entry.modBaseSize,
                    std::ptr::null(),
                    SLMFLAG_NO_SYMBOLS,
                );
            }
        }
        result.push(Module {
            base: entry.modBaseAddr as u64,
            size: entry.modBaseSize as u64,
            name: if safe_module(&name) {
                name
            } else {
                "redacted_module".into()
            },
        });
        found = unsafe { Module32NextW(h.0, &mut entry) } != 0;
    }
    Ok(result)
}
fn frame(pc: u64, modules: &[Module]) -> Frame {
    let module = modules
        .iter()
        .find(|m| pc >= m.base && pc - m.base < m.size);
    Frame {
        address: pc,
        module: module.map(|m| m.name.clone()),
        offset: module.map(|m| pc - m.base),
    }
}
struct Symbols(HANDLE);
impl Drop for Symbols {
    fn drop(&mut self) {
        unsafe {
            SymCleanup(self.0);
        }
    }
}
struct Snapshot {
    process: HANDLE,
    snapshot: HPSS,
    marker: HPSSWALK,
}
impl Drop for Snapshot {
    fn drop(&mut self) {
        unsafe {
            PssWalkMarkerFree(self.marker);
            PssFreeSnapshot(self.process, self.snapshot);
        }
    }
}

#[cfg(target_arch = "x86_64")]
fn stacks<W: Write>(
    row: &Identity,
    sample: u8,
    deadline: Instant,
    journal: &mut Journal<W>,
) -> Result<bool, &'static str> {
    let h = open_identity(row, true)?;
    // NO_SYMBOLS on each explicitly local module suppresses PDB and symbol server access.
    unsafe {
        SymSetOptions(
            SYMOPT_IGNORE_NT_SYMPATH
                | SYMOPT_IGNORE_CVREC
                | SYMOPT_IGNORE_IMAGEDIR
                | SYMOPT_NO_PROMPTS
                | SYMOPT_FAIL_CRITICAL_ERRORS,
        );
    }
    let local: Vec<u16> = "C:\\Windows\\System32\0".encode_utf16().collect();
    if unsafe { SymInitializeW(h.0, local.as_ptr(), 0) } == 0 {
        return Err("symbols_init_failed");
    }
    let _symbols = Symbols(h.0);
    let modules = modules(row.process_id, h.0)?;
    if Instant::now() >= deadline {
        return Ok(true);
    }
    let mut snapshot = std::ptr::null_mut();
    if unsafe {
        PssCaptureSnapshot(
            h.0,
            PSS_CAPTURE_THREADS | PSS_CAPTURE_THREAD_CONTEXT,
            CONTEXT_FULL_AMD64,
            &mut snapshot,
        )
    } != 0
    {
        return Err("thread_context_capture_failed");
    }
    let mut marker = std::ptr::null_mut();
    if unsafe { PssWalkMarkerCreate(std::ptr::null(), &mut marker) } != 0 {
        unsafe {
            PssFreeSnapshot(h.0, snapshot);
        }
        return Err("thread_marker_failed");
    }
    let snapshot = Snapshot {
        process: h.0,
        snapshot,
        marker,
    };
    let mut count = 0;
    loop {
        if Instant::now() >= deadline {
            return Ok(true);
        }
        let mut entry = PSS_THREAD_ENTRY::default();
        let code = unsafe {
            PssWalkSnapshot(
                snapshot.snapshot,
                PSS_WALK_THREADS,
                snapshot.marker,
                (&mut entry as *mut PSS_THREAD_ENTRY).cast(),
                std::mem::size_of_val(&entry) as u32,
            )
        };
        if code == 259 {
            return Ok(false);
        }
        if code != 0 {
            return Err("thread_walk_failed");
        }
        if count >= MAX_THREADS {
            return Ok(true);
        }
        count += 1;
        if entry.ProcessId != row.process_id {
            return Err("thread_process_mismatch");
        }
        let mut frames = Vec::new();
        let mut error = None;
        if entry.ContextRecord.is_null()
            || (entry.SizeOfContextRecord as usize) < std::mem::size_of::<CONTEXT>()
        {
            error = Some("thread_context_missing".into());
        } else {
            // Context belongs to the live marker; copy it before moving the marker.
            let mut context = unsafe { std::ptr::read_unaligned(entry.ContextRecord) };
            let mut stack = STACKFRAME64::default();
            stack.AddrPC.Offset = context.Rip;
            stack.AddrPC.Mode = AddrModeFlat;
            stack.AddrStack.Offset = context.Rsp;
            stack.AddrStack.Mode = AddrModeFlat;
            stack.AddrFrame.Offset = context.Rbp;
            stack.AddrFrame.Mode = AddrModeFlat;
            if context.Rip != 0 {
                frames.push(frame(context.Rip, &modules));
            }
            let mut previous = (0u64, 0u64);
            while frames.len() < MAX_FRAMES && Instant::now() < deadline {
                let okay = unsafe {
                    StackWalk64(
                        0x8664,
                        h.0,
                        entry.ThreadId as usize as HANDLE,
                        &mut stack,
                        (&mut context as *mut CONTEXT).cast(),
                        None,
                        Some(SymFunctionTableAccess64),
                        Some(SymGetModuleBase64),
                        None,
                    )
                };
                if okay == 0 || stack.AddrPC.Offset == 0 {
                    break;
                }
                let current = (stack.AddrPC.Offset, stack.AddrStack.Offset);
                if current == previous {
                    break;
                }
                previous = current;
                if frames
                    .last()
                    .is_none_or(|f| f.address != stack.AddrPC.Offset)
                {
                    frames.push(frame(stack.AddrPC.Offset, &modules));
                }
            }
            if frames.len() < 2 {
                error = Some("unwind_partial".into());
            }
        }
        journal
            .emit(&Record::ThreadStack {
                process_id: row.process_id,
                thread_id: entry.ThreadId,
                sample,
                captured_at_100ns: ticks(entry.CaptureTime),
                kernel_time_100ns: ticks(entry.KernelTime),
                user_time_100ns: ticks(entry.UserTime),
                best_effort: true,
                frames,
                error,
            })
            .map_err(|_| "journal_write_failed")?;
    }
}
#[cfg(not(target_arch = "x86_64"))]
fn stacks<W: Write>(
    _: &Identity,
    _: u8,
    _: Instant,
    _: &mut Journal<W>,
) -> Result<bool, &'static str> {
    Err("architecture_unsupported")
}

pub(crate) fn stream_probe(path: &Path, writer: impl Write) -> i32 {
    let started = Instant::now();
    let deadline = started + BUDGET;
    let mut journal = Journal {
        writer,
        bytes: 0,
        sync_stdout: true,
    };
    let baseline = (|| {
        let file = std::fs::File::open(path).map_err(|_| "baseline_open_failed")?;
        if file.metadata().map_err(|_| "baseline_open_failed")?.len() > MAX_INPUT {
            return Err("baseline_limit");
        }
        let value: Baseline =
            serde_json::from_reader(file.take(MAX_INPUT)).map_err(|_| "baseline_invalid")?;
        validate_baseline(value)
    })();
    let (pid, rows) = match baseline {
        Ok(v) => v,
        Err(code) => {
            let _ = journal.emit(&Record::Error {
                stage: "baseline".into(),
                code: code.into(),
            });
            return 2;
        }
    };
    if journal
        .emit(&Record::Started {
            schema_version: 1,
            app_server_pid: pid,
            process_count: rows.len(),
        })
        .is_err()
    {
        return 3;
    }
    let mut system = PERFORMANCE_INFORMATION::default();
    system.cb = std::mem::size_of_val(&system) as u32;
    if unsafe { GetPerformanceInfo(&mut system, system.cb) } != 0 {
        if journal
            .emit(&Record::SystemMemory {
                physical_total_bytes: (system.PhysicalTotal as u64)
                    .saturating_mul(system.PageSize as u64),
                physical_available_bytes: (system.PhysicalAvailable as u64)
                    .saturating_mul(system.PageSize as u64),
                commit_total_bytes: (system.CommitTotal as u64)
                    .saturating_mul(system.PageSize as u64),
                commit_limit_bytes: (system.CommitLimit as u64)
                    .saturating_mul(system.PageSize as u64),
            })
            .is_err()
        {
            return 3;
        }
    } else if journal
        .emit(&Record::Error {
            stage: "system_memory".into(),
            code: "system_memory_unavailable".into(),
        })
        .is_err()
    {
        return 3;
    }
    let mut truncated = false;
    for row in &rows {
        if Instant::now() >= deadline {
            truncated = true;
            break;
        }
        if journal.emit(&process_memory(row)).is_err() {
            return 3;
        }
    }
    let mut error = None;
    for sample in 0..2 {
        if sample > 0 && Instant::now() + Duration::from_millis(250) < deadline {
            std::thread::sleep(Duration::from_millis(250));
        }
        match stacks(&rows[0], sample, deadline, &mut journal) {
            Ok(partial) => truncated |= partial,
            Err(code) => {
                error = Some(code.to_string());
                if journal
                    .emit(&Record::Error {
                        stage: "stacks".into(),
                        code: code.into(),
                    })
                    .is_err()
                {
                    return 3;
                }
                break;
            }
        }
        if Instant::now() >= deadline {
            truncated = true;
            break;
        }
    }
    if journal
        .emit(&Record::Finished {
            elapsed_ms: started.elapsed().as_millis() as u64,
            truncated,
            error,
        })
        .is_err()
    {
        return 3;
    }
    0
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct EvidenceSummary {
    pub memory_process_count: usize,
    pub stack_thread_count: usize,
    pub stack_frame_count: usize,
    pub complete: bool,
    pub truncated: bool,
    pub error: Option<String>,
    pub status: String,
}
pub(crate) fn read_summary(
    reader: impl BufRead,
    expected_pid: u32,
    termination: Option<&str>,
) -> EvidenceSummary {
    let mut result = EvidenceSummary::default();
    let mut seen_start = false;
    let mut finished = false;
    let mut bytes = 0u64;
    let mut expected_processes = 0usize;
    let mut samples = HashSet::new();
    let mut memory = HashSet::new();
    let mut threads = HashSet::new();
    let mut system = false;
    let mut lines = reader.take(MAX_BYTES + 1).split(b'\n');
    while let Some(line) = lines.next() {
        let Ok(line) = line else {
            result.error = Some("journal_read_failed".into());
            break;
        };
        bytes += line.len() as u64 + 1;
        if bytes > MAX_BYTES || line.len() > 32768 {
            result.error = Some("journal_limit".into());
            break;
        }
        if line.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<Record>(&line) else {
            result.error = Some("journal_invalid".into());
            break;
        };
        if finished {
            result.error = Some("journal_after_finish".into());
            break;
        }
        match record {
            Record::Started {
                schema_version: 1,
                app_server_pid,
                process_count,
            } if !seen_start
                && app_server_pid == expected_pid
                && process_count > 0
                && process_count <= MAX_PROCESSES =>
            {
                seen_start = true;
                expected_processes = process_count;
            }
            Record::SystemMemory { .. } if seen_start && !system => system = true,
            Record::ProcessMemory {
                process_id, error, ..
            } if seen_start
                && process_id > 0
                && memory.insert(process_id)
                && memory.len() <= MAX_PROCESSES =>
            {
                result.memory_process_count += 1;
                if error.is_some() {
                    result.truncated = true;
                }
            }
            Record::ThreadStack {
                process_id,
                thread_id,
                sample,
                frames,
                best_effort: true,
                error,
                ..
            } if seen_start
                && process_id == expected_pid
                && thread_id > 0
                && sample < 2
                && frames.len() <= MAX_FRAMES
                && threads.insert((thread_id, sample))
                && threads.len() <= MAX_THREADS * 2
                && frames
                    .iter()
                    .all(|f| f.address != 0 && f.module.as_deref().is_none_or(safe_module)) =>
            {
                result.stack_thread_count += 1;
                result.stack_frame_count += frames.len();
                samples.insert(sample);
                if error.is_some() {
                    result.truncated = true;
                }
            }
            Record::Error { .. } => result.truncated = true,
            Record::Finished {
                truncated, error, ..
            } if seen_start => {
                finished = true;
                result.truncated |= truncated;
                result.error = error.map(|_| "probe_reported_error".into());
            }
            _ => {
                result.error = Some("journal_sequence_invalid".into());
                break;
            }
        }
    }
    if let Some(code) = termination {
        result.error = Some(code.into());
    }
    if !finished {
        result.truncated = true;
    }
    result.complete = finished
        && seen_start
        && system
        && result.error.is_none()
        && !result.truncated
        && result.memory_process_count == expected_processes
        && samples.len() == 2
        && result.stack_thread_count > 0
        && result.stack_frame_count > result.stack_thread_count;
    result.status = if result.complete {
        "ok"
    } else if seen_start {
        "partial"
    } else {
        "unavailable"
    }
    .into();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Baseline {
        serde_json::from_value(serde_json::json!({"desktop_pid":10,"app_server_summary":{"app_server_pid":11},"processes":[
        {"ProcessId":10,"ParentProcessId":1,"Name":"ChatGPT.exe","CreationDate":"2026-11-06T15:00:00Z"},
        {"ProcessId":11,"ParentProcessId":10,"Name":"codex.exe","CreationDate":"2026-11-06T15:00:01Z"}]})).unwrap()
    }
    #[test]
    fn validates_root_and_refuses_missing_birth_or_cycle() {
        assert_eq!(validate_baseline(fixture()).unwrap().0, 11);
        let mut b = fixture();
        b.processes[1].creation_date = None;
        assert!(validate_baseline(b).is_err());
        let mut b = fixture();
        b.processes[1].parent_process_id = 11;
        assert!(validate_baseline(b).is_err());
        let mut b = fixture();
        b.processes.push(b.processes[1].clone());
        assert!(validate_baseline(b).is_err());
    }
    #[test]
    fn birth_round_trip_has_windows_precision() {
        let mut r = fixture().processes.remove(1);
        let iso = expected_birth(&r).unwrap();
        let ms = chrono::DateTime::parse_from_rfc3339(r.creation_date.as_deref().unwrap())
            .unwrap()
            .timestamp_millis();
        r.creation_date = Some(format!("/Date({ms})/"));
        assert_eq!(expected_birth(&r), Some(iso));
    }
    #[test]
    fn module_names_exclude_paths_and_arbitrary_strings() {
        assert!(safe_module("codex.exe"));
        assert!(!safe_module("C:\\secret\\key"));
        assert!(!safe_module("token=value"));
    }
    fn read(s: &str) -> EvidenceSummary {
        read_summary(std::io::Cursor::new(s.as_bytes()), 11, None)
    }
    #[test]
    fn old_identity_snapshot_cannot_claim_resource_success() {
        let result = read("{\"schema_version\":4,\"processes\":[]}\n");
        assert!(!result.complete);
        assert_eq!(result.status, "unavailable");
    }
    #[test]
    fn partial_evidence_survives_truncated_tail_and_timeout() {
        let input = "{\"event\":\"started\",\"schema_version\":1,\"app_server_pid\":11,\"process_count\":2}\n{\"event\":";
        let r = read_summary(std::io::Cursor::new(input), 11, Some("helper_timeout"));
        assert_eq!(r.status, "partial");
        assert!(r.truncated);
        assert_eq!(r.error.as_deref(), Some("helper_timeout"));
    }
    #[test]
    fn wrong_pid_and_unknown_fields_are_rejected() {
        let s = "{\"event\":\"started\",\"schema_version\":1,\"app_server_pid\":12,\"process_count\":2}\n";
        assert!(!read(s).complete);
        assert!(!read(&s.replace("12,", "11,\"secret\":\"x\",")).complete);
    }
    #[test]
    fn records_are_line_streamed_and_size_bounded() {
        let mut j = Journal {
            writer: Vec::new(),
            bytes: 0,
            sync_stdout: false,
        };
        j.emit(&Record::Started {
            schema_version: 1,
            app_server_pid: 11,
            process_count: 2,
        })
        .unwrap();
        assert_eq!(j.writer.last(), Some(&b'\n'));
        j.bytes = MAX_BYTES;
        assert!(j
            .emit(&Record::Finished {
                elapsed_ms: 0,
                truncated: false,
                error: None
            })
            .is_err());
    }
    fn complete_fixture() -> String {
        let mut journal = Journal {
            writer: Vec::new(),
            bytes: 0,
            sync_stdout: false,
        };
        journal
            .emit(&Record::Started {
                schema_version: 1,
                app_server_pid: 11,
                process_count: 1,
            })
            .unwrap();
        journal
            .emit(&Record::SystemMemory {
                physical_total_bytes: 100,
                physical_available_bytes: 20,
                commit_total_bytes: 90,
                commit_limit_bytes: 150,
            })
            .unwrap();
        journal
            .emit(&Record::ProcessMemory {
                process_id: 11,
                working_set_bytes: Some(10),
                private_commit_bytes: Some(12),
                peak_working_set_bytes: Some(15),
                peak_commit_bytes: Some(16),
                page_fault_count: Some(1),
                handle_count: Some(2),
                kernel_time_100ns: Some(3),
                user_time_100ns: Some(4),
                error: None,
            })
            .unwrap();
        for sample in 0..2 {
            journal
                .emit(&Record::ThreadStack {
                    process_id: 11,
                    thread_id: 22,
                    sample,
                    captured_at_100ns: 1,
                    kernel_time_100ns: 1,
                    user_time_100ns: 2,
                    best_effort: true,
                    frames: vec![
                        Frame {
                            address: 42,
                            module: Some("codex.exe".into()),
                            offset: Some(2),
                        },
                        Frame {
                            address: 52,
                            module: None,
                            offset: None,
                        },
                    ],
                    error: None,
                })
                .unwrap();
        }
        journal
            .emit(&Record::Finished {
                elapsed_ms: 300,
                truncated: false,
                error: None,
            })
            .unwrap();
        String::from_utf8(journal.writer).unwrap()
    }
    #[test]
    fn complete_requires_system_memory_and_both_stack_samples() {
        let s = complete_fixture();
        let r = read(&s);
        assert!(r.complete);
        assert_eq!(r.status, "ok");
        assert_eq!(r.stack_frame_count, 4);
        for missing in ["system_memory", "process_memory", "\"sample\":1"] {
            let modified = s
                .lines()
                .filter(|l| !l.contains(missing))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(!read(&modified).complete, "missing {missing}");
        }
    }
    #[test]
    fn duplicate_and_post_finish_records_cannot_claim_success() {
        let s = complete_fixture();
        let memory = s.lines().find(|l| l.contains("process_memory")).unwrap();
        assert!(!read(&s.replace(memory, &format!("{memory}\n{memory}"))).complete);
        assert!(!read(&format!("{s}{memory}\n")).complete);
        assert!(!read(&s.replace("\"sample\":1", "\"sample\":0")).complete);
    }
    #[test]
    fn partial_errors_and_excess_frames_remain_explicit() {
        let s = complete_fixture();
        let partial = read(&s.replace("\"error\":null", "\"error\":\"unwind_partial\""));
        assert!(!partial.complete);
        assert!(partial.truncated);
        let mut row: serde_json::Value =
            serde_json::from_str(s.lines().find(|l| l.contains("thread_stack")).unwrap()).unwrap();
        row["frames"] = serde_json::json!((0..49)
            .map(|i| serde_json::json!({"address":i+1,"module":null,"offset":null}))
            .collect::<Vec<_>>());
        let prefix = s.lines().next().unwrap();
        let excessive = read(&format!("{prefix}\n{row}\n"));
        assert_eq!(excessive.error.as_deref(), Some("journal_sequence_invalid"));
    }
    #[test]
    fn native_controlled_own_process_yields_memory_and_real_frames_and_stays_alive() {
        // Own test process only. No Desktop, Bridge, Core or unrelated PID is sampled.
        let pid = std::process::id();
        let mut birth = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        assert_ne!(
            unsafe {
                GetProcessTimes(
                    GetCurrentProcess(),
                    &mut birth,
                    &mut exit,
                    &mut kernel,
                    &mut user,
                )
            },
            0
        );
        let ms = ((ticks(birth) as i128 - 116_444_736_000_000_000i128) / 10_000) as i64;
        let row = Identity {
            process_id: pid,
            parent_process_id: 0,
            name: "own-test-fixture.exe".into(),
            creation_date: Some(format!("/Date({ms})/")),
        };
        let memory = process_memory(&row);
        match memory {
            Record::ProcessMemory {
                working_set_bytes,
                private_commit_bytes,
                error,
                ..
            } => {
                assert!(working_set_bytes.is_some_and(|n| n > 0), "{error:?}");
                assert!(private_commit_bytes.is_some_and(|n| n > 0), "{error:?}");
            }
            _ => panic!("wrong memory record"),
        }
        let mut journal = Journal {
            writer: Vec::new(),
            bytes: 0,
            sync_stdout: false,
        };
        let partial = stacks(
            &row,
            0,
            Instant::now() + Duration::from_secs(8),
            &mut journal,
        )
        .unwrap();
        assert!(
            !partial,
            "controlled own-process capture exceeded its budget"
        );
        let records: Vec<Record> = std::io::Cursor::new(journal.writer)
            .lines()
            .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
            .collect();
        assert!(
            records
                .iter()
                .any(|r| matches!(r,Record::ThreadStack { frames,.. } if frames.len()>1)),
            "native stack walk must yield multiple actual frames"
        );
        assert!(open_identity(&row, false).is_ok());
        let mut reused = row.clone();
        reused.creation_date = Some("2026-01-01T00:00:00Z".into());
        assert!(matches!(
            open_identity(&reused, false),
            Err("process_identity_changed")
        ));
    }
}
