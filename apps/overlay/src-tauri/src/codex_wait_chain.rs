//! Read-only bounded WCT evidence; each completed query is flushed independently.
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::{BufRead, Write};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::Debug::{
    CloseThreadWaitChainSession, GetThreadWaitChain, OpenThreadWaitChainSession,
    WctProcessWaitType, WctThreadType, WAITCHAIN_NODE_INFO, WCT_MAX_NODE_COUNT,
    WCT_OUT_OF_PROC_FLAG,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
};

const MAX_THREADS: usize = 1024;
const MAX_STREAM_BYTES: u64 = 4 * 1024 * 1024;
const SOFT_BUDGET: Duration = Duration::from_secs(35);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProcessWait {
    pub owner_thread_id: u32,
    pub target_process_id: u32,
    pub wait_ms: u32,
    pub cycle: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WaitNode {
    object_type: i32,
    object_status: i32,
    process_id: Option<u32>,
    thread_id: Option<u32>,
    wait_ms: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum ProbeRecord {
    Started {
        process_id: u32,
        total_threads: usize,
    },
    Thread {
        owner_thread_id: u32,
        query_succeeded: bool,
        win32_error: Option<u32>,
        cycle: bool,
        nodes: Vec<WaitNode>,
        waits: Vec<ProcessWait>,
    },
    Finished {
        elapsed_ms: u64,
        truncated: bool,
        error: Option<String>,
    },
}

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct ProbeSummary {
    pub waits: Vec<ProcessWait>,
    pub total_threads: usize,
    pub examined_threads: usize,
    pub failed_threads: usize,
    pub truncated: bool,
    pub elapsed_ms: u64,
    pub error: Option<String>,
}

impl ProbeSummary {
    pub fn unavailable(error: &str) -> Self {
        Self {
            error: Some(error.into()),
            truncated: true,
            ..Self::default()
        }
    }
    pub fn complete(&self) -> bool {
        self.error.is_none()
            && !self.truncated
            && self.failed_threads == 0
            && self.total_threads > 0
            && self.examined_threads == self.total_threads
    }
    pub fn status(&self) -> &str {
        self.error
            .as_deref()
            .unwrap_or(if self.complete() { "ok" } else { "partial" })
    }
}

fn emit(writer: &mut impl Write, record: &ProbeRecord) -> std::io::Result<()> {
    serde_json::to_writer(&mut *writer, record)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn thread_ids(process_id: u32) -> Result<Vec<u32>, String> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err("thread_snapshot_unavailable".into());
    }
    let mut entry = THREADENTRY32 {
        dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut ids = Vec::new();
    let mut found = unsafe { Thread32First(snapshot, &mut entry) } != 0;
    while found {
        if entry.th32OwnerProcessID == process_id {
            ids.push(entry.th32ThreadID);
        }
        found = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
    }
    unsafe { CloseHandle(snapshot) };
    if ids.is_empty() {
        return Err("app_server_threads_missing".into());
    }
    ids.sort_unstable();
    Ok(ids)
}

// Alternate low/high ids so a bounded sample covers both ends of the ID range.
fn query_order(ids: &[u32]) -> Vec<u32> {
    let mut result = Vec::with_capacity(ids.len().min(MAX_THREADS));
    let (mut left, mut right) = (0, ids.len());
    while left < right && result.len() < MAX_THREADS {
        result.push(ids[left]);
        left += 1;
        if left < right && result.len() < MAX_THREADS {
            right -= 1;
            result.push(ids[right]);
        }
    }
    result
}

// The production capture and the owned-hang control share this exact query.
// Object names stay outside the journal; typed owner edges survive projection.
fn query_thread(session: *mut std::ffi::c_void, process_id: u32, thread_id: u32) -> ProbeRecord {
    let mut nodes = [WAITCHAIN_NODE_INFO::default(); WCT_MAX_NODE_COUNT as usize];
    let mut count = WCT_MAX_NODE_COUNT;
    let mut cycle = 0;
    let ok = unsafe {
        GetThreadWaitChain(
            session,
            0,
            WCT_OUT_OF_PROC_FLAG,
            thread_id,
            &mut count,
            nodes.as_mut_ptr(),
            &mut cycle,
        )
    } != 0;
    let win32_error = if ok {
        None
    } else {
        Some(unsafe { GetLastError() })
    };
    let valid = ok && count > 0 && count <= WCT_MAX_NODE_COUNT;
    let mut waits = Vec::new();
    let mut evidence = Vec::new();
    if valid {
        for node in nodes.iter().take(count as usize) {
            let thread =
                (node.ObjectType == WctThreadType).then(|| unsafe { node.Anonymous.ThreadObject });
            evidence.push(WaitNode {
                object_type: node.ObjectType,
                object_status: node.ObjectStatus,
                process_id: thread.map(|t| t.ProcessId),
                thread_id: thread.map(|t| t.ThreadId),
                wait_ms: thread.map(|t| t.WaitTime),
            });
        }
        for index in 1..count.saturating_sub(1) as usize {
            if nodes[index].ObjectType != WctProcessWaitType
                || nodes[index + 1].ObjectType != WctThreadType
            {
                continue;
            }
            let thread = unsafe { nodes[index + 1].Anonymous.ThreadObject };
            if thread.ProcessId == 0 || thread.ProcessId == process_id {
                continue;
            }
            waits.push(ProcessWait {
                owner_thread_id: thread_id,
                target_process_id: thread.ProcessId,
                wait_ms: unsafe { nodes[0].Anonymous.ThreadObject }.WaitTime,
                cycle: cycle != 0,
            });
        }
    }
    ProbeRecord::Thread {
        owner_thread_id: thread_id,
        query_succeeded: valid,
        win32_error,
        cycle: cycle != 0,
        nodes: evidence,
        waits,
    }
}

fn capture(process_id: u32, writer: &mut impl Write) -> Result<(), String> {
    let mains = crate::codex_desktop_control::main_processes()?;
    let [main] = mains.as_slice() else {
        return Err("desktop_ambiguous".into());
    };
    if crate::codex_desktop_control::app_server_children(*main)? != vec![process_id] {
        return Err("app_server_identity_changed".into());
    }
    let ids = thread_ids(process_id)?;
    emit(
        writer,
        &ProbeRecord::Started {
            process_id,
            total_threads: ids.len(),
        },
    )
    .map_err(|_| "stream_write_failed")?;
    let session = unsafe { OpenThreadWaitChainSession(0, None) };
    if session.is_null() {
        return Err("wct_session_unavailable".into());
    }
    let started = Instant::now();
    let mut examined = 0;
    let mut write_failed = false;
    for thread_id in query_order(&ids) {
        if started.elapsed() >= SOFT_BUDGET {
            break;
        }
        examined += 1;
        if emit(writer, &query_thread(session, process_id, thread_id)).is_err() {
            write_failed = true;
            break;
        }
    }
    unsafe { CloseThreadWaitChainSession(session) };
    if write_failed {
        return Err("stream_write_failed".into());
    }
    emit(
        writer,
        &ProbeRecord::Finished {
            elapsed_ms: started.elapsed().as_millis() as u64,
            truncated: examined < ids.len(),
            error: None,
        },
    )
    .map_err(|_| "stream_write_failed".into())
}

pub(crate) fn stream_probe(process_id: u32, mut writer: impl Write) -> i32 {
    match capture(process_id, &mut writer) {
        Ok(()) => 0,
        Err(error) => {
            let _ = emit(
                &mut writer,
                &ProbeRecord::Finished {
                    elapsed_ms: 0,
                    truncated: true,
                    error: Some(error),
                },
            );
            3
        }
    }
}

pub(crate) fn read_stream(
    reader: impl BufRead,
    process_id: u32,
    termination: Option<&str>,
) -> ProbeSummary {
    let mut result = ProbeSummary::default();
    let mut started = false;
    let mut finished = false;
    let mut seen = HashSet::new();
    let mut bytes = 0u64;
    for line in reader.lines().take(MAX_THREADS + 3) {
        let Ok(line) = line else {
            result.error = Some("stream_read_failed".into());
            break;
        };
        bytes += line.len() as u64;
        if bytes > MAX_STREAM_BYTES || line.len() > 16384 {
            result.error = Some("stream_size_limit".into());
            break;
        }
        let record = serde_json::from_str::<ProbeRecord>(&line);
        let valid = match record {
            Ok(ProbeRecord::Started {
                process_id: pid,
                total_threads,
            }) if !started && !finished && pid == process_id && total_threads > 0 => {
                result.total_threads = total_threads;
                started = true;
                true
            }
            Ok(ProbeRecord::Thread {
                owner_thread_id,
                query_succeeded,
                nodes,
                waits,
                ..
            }) if started
                && !finished
                && result.examined_threads < MAX_THREADS
                && result.examined_threads < result.total_threads
                && owner_thread_id > 0
                && nodes.len() <= WCT_MAX_NODE_COUNT as usize
                && waits.len() <= WCT_MAX_NODE_COUNT as usize
                && waits.iter().all(|w| w.owner_thread_id == owner_thread_id)
                && seen.insert(owner_thread_id) =>
            {
                result.examined_threads += 1;
                result.failed_threads += usize::from(!query_succeeded);
                result.waits.extend(waits);
                true
            }
            Ok(ProbeRecord::Finished {
                elapsed_ms,
                truncated,
                error,
            }) if !finished => {
                result.elapsed_ms = elapsed_ms;
                result.truncated = truncated;
                result.error = error;
                finished = true;
                true
            }
            _ => false,
        };
        if !valid {
            result.error = Some("stream_invalid_suffix".into());
            break;
        }
    }
    if !started && result.error.is_none() {
        result.error = Some("stream_missing_start".into());
    }
    if let Some(error) = termination {
        result.error = Some(error.into());
    }
    if !finished && result.error.is_none() {
        result.error = Some("helper_interrupted".into());
    }
    result.truncated |= !finished || result.examined_threads < result.total_threads;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn owned_mutex_wait_records_real_owner_then_releases() {
        use windows_sys::Win32::System::Threading::{
            CreateMutexW, GetCurrentThreadId, ReleaseMutex, WaitForSingleObject,
        };
        let mutex = unsafe { CreateMutexW(std::ptr::null(), 1, std::ptr::null()) };
        assert!(!mutex.is_null());
        let owner_tid = unsafe { GetCurrentThreadId() };
        let process_id = std::process::id();
        let handle_bits = mutex as usize;
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            ready_tx.send(unsafe { GetCurrentThreadId() }).unwrap();
            let handle = handle_bits as windows_sys::Win32::Foundation::HANDLE;
            let result = unsafe { WaitForSingleObject(handle, 5000) };
            if result == 0 {
                unsafe {
                    ReleaseMutex(handle);
                }
            }
            result
        });
        let waiter_tid = ready_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let session = unsafe { OpenThreadWaitChainSession(0, None) };
        let mut captured = None;
        if !session.is_null() {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                let row = query_thread(session, process_id, waiter_tid);
                if let ProbeRecord::Thread {
                    query_succeeded: true,
                    nodes,
                    ..
                } = &row
                {
                    if nodes.len() >= 3
                        && nodes.iter().skip(1).any(|node| {
                            node.process_id == Some(process_id) && node.thread_id == Some(owner_tid)
                        })
                    {
                        captured = Some(row);
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            unsafe {
                CloseThreadWaitChainSession(session);
            }
        }
        // Release only this test's mutex before any assertion can unwind.
        let released = unsafe { ReleaseMutex(mutex) } != 0;
        let progressed = worker.join().unwrap();
        unsafe {
            CloseHandle(mutex);
        }
        assert!(released);
        assert_eq!(
            progressed, 0,
            "controlled waiter must resume after owner release"
        );
        let row = captured.expect("real WCT chain must identify the controlled owner thread");
        let mut journal = Vec::new();
        emit(
            &mut journal,
            &ProbeRecord::Started {
                process_id,
                total_threads: 1,
            },
        )
        .unwrap();
        emit(&mut journal, &row).unwrap();
        emit(
            &mut journal,
            &ProbeRecord::Finished {
                elapsed_ms: 0,
                truncated: false,
                error: None,
            },
        )
        .unwrap();
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("petcrew-owned-mutex-{unique}.jsonl"));
        std::fs::write(&path, &journal).unwrap();
        // This marker exercises graph plumbing only; production still requires an
        // independently observed request-to-native-thread correlation.
        let birth = chrono::Utc::now() - chrono::Duration::minutes(1);
        let tree = serde_json::json!([{"ProcessId":process_id,"CreationDate":birth.to_rfc3339()}]);
        let request = serde_json::json!({"gap":false,"pending":[{"method":"getAuthStatus",
            "request_key":"a".repeat(64),"handling_pid":process_id,
            "process_key":format!("pid:{process_id}:01234567-89ab-4cde-8fab-0123456789ab"),
            "received_at":chrono::Utc::now().to_rfc3339()}]});
        let graph =
            crate::codex_wait_ownership::project(Some(&request), &tree, Some(process_id), &path);
        std::fs::remove_file(&path).unwrap();
        println!(
            "OWNED_MUTEX_PROOF {}",
            serde_json::json!({"process_id":process_id,
            "waiter_tid":waiter_tid,"owner_tid":owner_tid,"waiter_resumed":true,
            "record":row,"graph":graph,"request_marker":"fixture_only","working_process_actions":0})
        );
        assert!(read_stream(&journal[..], process_id, None).complete());
        assert_eq!(graph["wait_chains"][0]["owners"][0]["thread_id"], owner_tid);
        assert_eq!(graph["wait_chains"][0]["waiter_thread_id"], waiter_tid);
        assert_eq!(graph["termination_authorized"], false);
        assert_eq!(
            graph["requests"][0]["request_to_wait_status"],
            "unavailable"
        );
    }

    fn record(thread_id: u32) -> ProbeRecord {
        ProbeRecord::Thread {
            owner_thread_id: thread_id,
            query_succeeded: true,
            win32_error: None,
            cycle: false,
            nodes: vec![],
            waits: vec![],
        }
    }
    #[test]
    fn streams_more_than_512_threads_and_reports_complete_coverage() {
        let mut bytes = Vec::new();
        emit(
            &mut bytes,
            &ProbeRecord::Started {
                process_id: 42,
                total_threads: 533,
            },
        )
        .unwrap();
        for id in 1..=533 {
            emit(&mut bytes, &record(id)).unwrap();
        }
        emit(
            &mut bytes,
            &ProbeRecord::Finished {
                elapsed_ms: 6,
                truncated: false,
                error: None,
            },
        )
        .unwrap();
        let parsed = read_stream(&bytes[..], 42, None);
        assert_eq!(parsed.examined_threads, 533);
        assert!(parsed.complete());
    }
    #[test]
    fn interrupted_suffix_keeps_exact_wait_and_partial_coverage() {
        let mut bytes = Vec::new();
        emit(
            &mut bytes,
            &ProbeRecord::Started {
                process_id: 42,
                total_threads: 533,
            },
        )
        .unwrap();
        emit(
            &mut bytes,
            &ProbeRecord::Thread {
                owner_thread_id: 1,
                query_succeeded: true,
                win32_error: None,
                cycle: true,
                nodes: vec![],
                waits: vec![ProcessWait {
                    owner_thread_id: 1,
                    target_process_id: 43,
                    wait_ms: 5000,
                    cycle: true,
                }],
            },
        )
        .unwrap();
        bytes.extend_from_slice(b"{\"event\":\"thr");
        let parsed = read_stream(&bytes[..], 42, Some("helper_timeout"));
        assert_eq!(parsed.examined_threads, 1);
        assert_eq!(parsed.waits[0].target_process_id, 43);
        assert!(parsed.truncated && !parsed.complete());
        assert_eq!(parsed.error.as_deref(), Some("helper_timeout"));
    }
    #[test]
    fn capped_query_covers_both_ends_once_and_budget_has_partial_semantics() {
        let ids: Vec<u32> = (1..=1600).collect();
        let chosen = query_order(&ids);
        assert_eq!(chosen.len(), MAX_THREADS);
        assert_eq!(&chosen[..4], &[1, 1600, 2, 1599]);
        assert_eq!(chosen.iter().collect::<HashSet<_>>().len(), MAX_THREADS);
        let mut bytes = Vec::new();
        emit(
            &mut bytes,
            &ProbeRecord::Started {
                process_id: 42,
                total_threads: 1600,
            },
        )
        .unwrap();
        emit(&mut bytes, &record(1)).unwrap();
        emit(
            &mut bytes,
            &ProbeRecord::Finished {
                elapsed_ms: 6001,
                truncated: true,
                error: None,
            },
        )
        .unwrap();
        assert!(!read_stream(&bytes[..], 42, None).complete());
    }
    #[test]
    fn duplicate_threads_and_identity_mismatch_fail_closed_with_prefix() {
        let mut bytes = Vec::new();
        emit(
            &mut bytes,
            &ProbeRecord::Started {
                process_id: 42,
                total_threads: 3,
            },
        )
        .unwrap();
        emit(&mut bytes, &record(1)).unwrap();
        emit(&mut bytes, &record(1)).unwrap();
        let parsed = read_stream(&bytes[..], 42, None);
        assert_eq!(parsed.examined_threads, 1);
        assert!(!parsed.complete());
        assert_eq!(read_stream(&bytes[..], 43, None).examined_threads, 0);
    }
    #[test]
    fn failed_queries_disallow_automatic_unique_target_recovery() {
        let mut bytes = Vec::new();
        emit(
            &mut bytes,
            &ProbeRecord::Started {
                process_id: 42,
                total_threads: 1,
            },
        )
        .unwrap();
        emit(
            &mut bytes,
            &ProbeRecord::Thread {
                owner_thread_id: 1,
                query_succeeded: false,
                win32_error: Some(5),
                cycle: false,
                nodes: vec![],
                waits: vec![],
            },
        )
        .unwrap();
        emit(
            &mut bytes,
            &ProbeRecord::Finished {
                elapsed_ms: 1,
                truncated: false,
                error: None,
            },
        )
        .unwrap();
        let parsed = read_stream(&bytes[..], 42, None);
        assert_eq!(parsed.failed_threads, 1);
        assert!(!parsed.complete());
    }
}
