//! Bounded, content-free request trace from Codex technical sources.
//! The journal stores allowlisted metadata only; request IDs are hashed before persistence.

use chrono::{DateTime, Utc};
use notify::{Config, Event, RecommendedWatcher, RecursiveMode, Watcher};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

const JOURNAL_LIMIT: u64 = 2 * 1024 * 1024;
const JOURNAL_ROTATIONS: usize = 3;
const MAX_LINE: usize = 16 * 1024;
const MAX_ROWS: i64 = 2000;
const MAX_BATCHES_PER_WAKE: usize = 5;
const MAX_DESKTOP_BYTES_PER_FILE: u64 = 256 * 1024;
const MAX_DESKTOP_BYTES_PER_WAKE: u64 = 512 * 1024;
const MAX_DESKTOP_FILES_PER_WAKE: usize = 17;
const MAX_PENDING: usize = 128;
const MAX_FAILURES: usize = 64;
const MAX_NETWORK: usize = 64;
// Even treating every valid event as only 64 bytes, this bounds the number of
// in-memory keys by the complete physical retention budget (4 files).
const MAX_RETAINED_JOURNAL_BYTES: usize =
    (JOURNAL_LIMIT as usize + MAX_LINE + 1) * (JOURNAL_ROTATIONS + 1);
const MAX_RETAINED_EVENTS: usize = MAX_RETAINED_JOURNAL_BYTES / 64;
pub(crate) const ALLOWED_METHODS: &[&str] = &[
    "getAuthStatus",
    "plugin/list",
    "plugin/installed",
    "model/list",
    "account/read",
    "config/read",
    "configRequirements/read",
    "thread/list",
    "thread/read",
    "thread/turns/list",
    "thread/items/list",
    "thread/resume",
    "mcpServerStatus/list",
];
const ALLOWED_HOSTS: &[&str] = &[
    "chatgpt.com",
    "auth.openai.com",
    "api.openai.com",
    "ab.chatgpt.com",
];

#[derive(Clone, Debug, Serialize)]
pub(crate) struct PendingRequest {
    pub method: String,
    pub request_key: String,
    pub received_at: String,
    pub age_seconds: i64,
    pub handling_pid: Option<u32>,
    pub connection_id: Option<u32>,
    pub wait_owner_status: String,
    pub process_key: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct OperationFailure {
    pub method: Option<String>,
    pub request_key: Option<String>,
    pub occurred_at: String,
    pub code: String,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct NetworkFailure {
    pub code: String,
    pub service: String,
    pub hostname: Option<String>,
    pub occurred_at: String,
    pub request_key: Option<String>,
    pub association: String,
    pub action: String,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct RequestTraceProjection {
    pub status: String,
    pub pending: Vec<PendingRequest>,
    pub recent_failures: Vec<OperationFailure>,
    pub network: Vec<NetworkFailure>,
    pub gap: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum JournalEvent {
    Request {
        source_id: String,
        method: String,
        request_key: String,
        received_at: String,
        handling_pid: Option<u32>,
        connection_id: Option<u32>,
        process_key: Option<String>,
    },
    Response {
        method: String,
        request_key: Option<String>,
        occurred_at: String,
        generation: String,
    },
    OperationFailure {
        method: Option<String>,
        request_key: Option<String>,
        occurred_at: String,
        code: String,
        generation: String,
    },
    NetworkFailure {
        code: String,
        service: String,
        hostname: Option<String>,
        occurred_at: String,
        request_key: Option<String>,
        association: String,
        action: String,
        generation: String,
    },
    Gap {
        occurred_at: String,
    },
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Cursor {
    schema: u32,
    #[serde(default)]
    observed_after: Option<String>,
    db_name: String,
    last_id: i64,
    desktop: HashMap<String, DesktopCursor>,
    #[serde(default)]
    desktop_after: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct DesktopCursor {
    offset: u64,
    generation: String,
    signature: String,
    file_identity: Option<u128>,
    #[serde(skip)]
    partial: Vec<u8>,
}

pub(crate) struct RequestTraceHandle {
    stop: Arc<AtomicBool>,
    signal: mpsc::SyncSender<()>,
    worker: Option<thread::JoinHandle<()>>,
}

impl RequestTraceHandle {
    pub(crate) fn spawn(codex_home: &Path, desktop_logs: &Path, output: &Path) -> Option<Self> {
        fs::create_dir_all(output).ok()?;
        // Register both roots before establishing the fresh baseline. Notifications coalesce.
        let (tx, rx) = mpsc::sync_channel(1);
        let callback_tx = tx.clone();
        let callback_gap = Arc::new(AtomicBool::new(false));
        let worker_gap = callback_gap.clone();
        let worker_signal = tx.clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let codex = codex_home.to_path_buf();
        let desktop = desktop_logs.to_path_buf();
        let out = output.to_path_buf();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let worker = thread::Builder::new()
            .name("petcrew-request-trace".into())
            .spawn(move || {
                let lock_path = out.join("codex-request-trace.writer.lock");
                let lock = match OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .open(lock_path)
                {
                    Ok(f) => f,
                    Err(_) => {
                        let _ = ready_tx.try_send(false);
                        let _ = append(
                            &out,
                            &JournalEvent::Gap {
                                occurred_at: Utc::now().to_rfc3339(),
                            },
                        );
                        return;
                    }
                };
                if lock.try_lock().is_err() {
                    let _ = ready_tx.try_send(false);
                    return;
                }
                let watched_desktop = desktop.clone();
                let watched_codex = codex.clone();
                let mut watcher = match RecommendedWatcher::new(
                    move |result: notify::Result<Event>| {
                        let should_wake = match result {
                            Ok(e) if e.kind.is_access() => false,
                            Ok(e) => e.paths.iter().any(|p| {
                                is_sqlite_hint(p, &watched_codex)
                                    || is_technical_log(p, &watched_desktop)
                                    || (e.kind.is_create()
                                        && p.starts_with(&watched_desktop)
                                        && p.is_dir())
                            }),
                            Err(_) => {
                                callback_gap.store(true, Ordering::Release);
                                true
                            }
                        };
                        if should_wake {
                            let _ = callback_tx.try_send(());
                        }
                    },
                    Config::default(),
                ) {
                    Ok(w) => w,
                    Err(_) => {
                        let _ = ready_tx.try_send(false);
                        return;
                    }
                };
                if watcher.watch(&codex, RecursiveMode::NonRecursive).is_err()
                    || watcher.watch(&desktop, RecursiveMode::Recursive).is_err()
                {
                    let _ = ready_tx.try_send(false);
                    let _ = append(
                        &out,
                        &JournalEvent::Gap {
                            occurred_at: Utc::now().to_rfc3339(),
                        },
                    );
                    return;
                }
                let mut state = match load_cursor(&out) {
                    Ok(c) => c,
                    Err(_) => {
                        let _ = append(
                            &out,
                            &JournalEvent::Gap {
                                occurred_at: Utc::now().to_rfc3339(),
                            },
                        );
                        Cursor::default()
                    }
                };
                let mut fresh_boundary = state.schema != 2
                    || state
                        .observed_after
                        .as_deref()
                        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                        .is_none();
                state.schema = 2;
                let db = latest_database(&codex);
                if let Some(path) = db.as_deref() {
                    let name = path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                    if state.db_name != name {
                        fresh_boundary = true;
                        state.db_name = name;
                        match max_id(path) {
                            Ok(maximum) => state.last_id = maximum,
                            Err(_) => {
                                let _ = append(
                                    &out,
                                    &JournalEvent::Gap {
                                        occurred_at: Utc::now().to_rfc3339(),
                                    },
                                );
                            }
                        }
                    }
                } else {
                    let _ = append(
                        &out,
                        &JournalEvent::Gap {
                            occurred_at: Utc::now().to_rfc3339(),
                        },
                    );
                }
                // Startup is intentionally a fresh baseline: existing desktop bytes are not replayed.
                if fresh_boundary {
                    baseline_desktop(&desktop, &mut state);
                }
                match scan_desktop(&desktop, &out, &mut state) {
                    Ok(true) => {
                        let _ = worker_signal.try_send(());
                    }
                    Ok(false) => {}
                    Err(_) => {
                        let _ = append(
                            &out,
                            &JournalEvent::Gap {
                                occurred_at: Utc::now().to_rfc3339(),
                            },
                        );
                    }
                }
                if fresh_boundary {
                    // SQLite batches can arrive after Desktop has already written their
                    // responses. Admit only requests begun after both initial baselines.
                    state.observed_after = Some(Utc::now().to_rfc3339());
                }
                if save_cursor(&out, &state).is_err() {
                    let _ = ready_tx.try_send(false);
                    return;
                }
                let _ = ready_tx.try_send(true);
                while !thread_stop.load(Ordering::Acquire) {
                    if rx.recv().is_err() {
                        break;
                    }
                    if thread_stop.load(Ordering::Acquire) {
                        break;
                    }
                    if worker_gap.swap(false, Ordering::AcqRel) {
                        let _ = append(
                            &out,
                            &JournalEvent::Gap {
                                occurred_at: Utc::now().to_rfc3339(),
                            },
                        );
                    }
                    if let Some(db) = latest_database(&codex) {
                        if state.db_name != db.file_name().unwrap_or_default().to_string_lossy() {
                            state.db_name = db
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .into_owned();
                            state.last_id = max_id(&db).unwrap_or(0);
                            state.observed_after = Some(Utc::now().to_rfc3339());
                            let _ = append(
                                &out,
                                &JournalEvent::Gap {
                                    occurred_at: Utc::now().to_rfc3339(),
                                },
                            );
                        }
                        match scan_sqlite(&db, &out, &mut state) {
                            Ok(true) => {
                                let _ = worker_signal.try_send(());
                            }
                            Ok(false) => {}
                            Err(_) => {
                                let _ = append(
                                    &out,
                                    &JournalEvent::Gap {
                                        occurred_at: Utc::now().to_rfc3339(),
                                    },
                                );
                            }
                        }
                    } else {
                        let _ = append(
                            &out,
                            &JournalEvent::Gap {
                                occurred_at: Utc::now().to_rfc3339(),
                            },
                        );
                    }
                    match scan_desktop(&desktop, &out, &mut state) {
                        Ok(true) => {
                            let _ = worker_signal.try_send(());
                        }
                        Ok(false) => {}
                        Err(_) => {
                            let _ = append(
                                &out,
                                &JournalEvent::Gap {
                                    occurred_at: Utc::now().to_rfc3339(),
                                },
                            );
                        }
                    }
                    let _ = save_cursor(&out, &state);
                }
            })
            .ok()?;
        match ready_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(true) => {}
            Ok(false) => {
                let _ = worker.join();
                return None;
            }
            Err(_) => {
                stop.store(true, Ordering::Release);
                let _ = tx.try_send(());
                drop(worker); // startup timeout stays bounded; the worker exits after its bounded read.
                return None;
            }
        }
        Some(Self {
            stop,
            signal: tx,
            worker: Some(worker),
        })
    }
}

impl Drop for RequestTraceHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.signal.try_send(());
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

pub(crate) fn read_projection(
    output: &Path,
    desktop_pid: u32,
    transport_pid: u32,
    app_server_pid: u32,
    birth: DateTime<Utc>,
    now: DateTime<Utc>,
) -> RequestTraceProjection {
    let birth = load_cursor(output)
        .ok()
        .and_then(|c| c.observed_after)
        .and_then(|at| {
            DateTime::parse_from_rfc3339(&at)
                .ok()
                .map(|v| v.with_timezone(&Utc))
        })
        .map_or(birth, |boundary| birth.max(boundary));
    let (files, mut gap, readable) = open_journal_snapshot(output);
    if !readable {
        return RequestTraceProjection {
            status: "missing".into(),
            pending: Vec::new(),
            recent_failures: Vec::new(),
            network: Vec::new(),
            gap: false,
        };
    }
    let expected_generation = format!("desktop-pid:{transport_pid}");
    let desktop_generation = format!("desktop-pid:{desktop_pid}");
    let mut responses: HashMap<(String, String), Vec<DateTime<Utc>>> = HashMap::new();
    let mut response_count = 0usize;
    let mut pass1_gap = false;
    let scan_gap = scan_journal_snapshot(&files, |line| {
        match serde_json::from_slice::<JournalEvent>(line) {
            Ok(JournalEvent::Response {
                method,
                request_key,
                occurred_at,
                generation,
            }) if generation == expected_generation => {
                if let Some(at) = parse_trace_time(&occurred_at) {
                    if at > now {
                        pass1_gap = true;
                    } else if at >= birth {
                        // Older writers represented valid non-tracked Desktop methods as
                        // empty method/null key. They carry no tracked correlation identity.
                        if !ALLOWED_METHODS.contains(&method.as_str()) {
                            return;
                        }
                        response_count += 1;
                        if response_count <= MAX_RETAINED_EVENTS {
                            if let Some(key) = request_key.filter(|key| valid_digest(key)) {
                                responses.entry((method, key)).or_default().push(at);
                            } else {
                                pass1_gap = true;
                            }
                        } else {
                            pass1_gap = true;
                        }
                    }
                } else {
                    pass1_gap = true;
                }
            }
            Ok(_) => {}
            Err(_) => pass1_gap = true,
        }
    });
    gap |= pass1_gap || scan_gap;
    for values in responses.values_mut() {
        values.sort();
    }

    let mut requests: HashMap<(String, String), Vec<PendingRequest>> = HashMap::new();
    let mut request_count = 0usize;
    let mut seen_source_rows = HashSet::new();
    let mut failures = Vec::new();
    let mut network = Vec::new();
    let mut seen_failures = HashSet::new();
    let mut seen_network = HashSet::new();
    let mut pass2_gap = false;
    let scan_gap = scan_journal_snapshot(&files, |line| {
        let event = match serde_json::from_slice::<JournalEvent>(line) {
            Ok(e) => e,
            Err(_) => {
                pass2_gap = true;
                return;
            }
        };
        match event {
            JournalEvent::Request {
                source_id,
                method,
                request_key,
                received_at,
                handling_pid,
                connection_id,
                process_key,
            } => {
                if seen_source_rows.contains(&source_id) {
                    return;
                }
                if source_id.len() > 256
                    || !ALLOWED_METHODS.contains(&method.as_str())
                    || !valid_digest(&request_key)
                {
                    pass2_gap = true;
                    return;
                }
                if seen_source_rows.len() >= MAX_RETAINED_EVENTS {
                    pass2_gap = true;
                    return;
                }
                seen_source_rows.insert(source_id);
                let Some(at) = parse_trace_time(&received_at) else {
                    pass2_gap = true;
                    return;
                };
                if at < birth || handling_pid != Some(app_server_pid) {
                    return;
                }
                if at > now {
                    pass2_gap = true;
                    return;
                }
                if process_key.as_deref().is_none_or(|key| {
                    parse_process(key) != (Some(app_server_pid), Some(key.to_string()))
                }) {
                    pass2_gap = true;
                    return;
                }
                let age = now.signed_duration_since(at).num_seconds().max(0);
                if age > 24 * 60 * 60 {
                    return;
                }
                request_count += 1;
                if request_count > MAX_RETAINED_EVENTS {
                    pass2_gap = true;
                    return;
                }
                requests
                    .entry((method.clone(), request_key.clone()))
                    .or_default()
                    .push(PendingRequest {
                        method,
                        request_key,
                        received_at,
                        age_seconds: age,
                        handling_pid,
                        connection_id,
                        wait_owner_status: "unknown".into(),
                        process_key,
                    });
            }
            JournalEvent::Response {
                method,
                request_key,
                occurred_at,
                generation,
            } => {
                if generation == expected_generation
                    && ALLOWED_METHODS.contains(&method.as_str())
                    && parse_trace_time(&occurred_at).is_none_or(|at| at >= birth && at <= now)
                    && request_key.as_deref().is_none_or(|key| !valid_digest(key))
                {
                    pass2_gap = true;
                }
            }
            JournalEvent::OperationFailure {
                method,
                request_key,
                occurred_at,
                code,
                generation,
            } => {
                if generation == expected_generation
                    && parse_trace_time(&occurred_at).is_some_and(|at| at >= birth && at <= now)
                {
                    let key = format!("{method:?}|{request_key:?}|{occurred_at}|{code}");
                    if seen_failures.len() < MAX_RETAINED_EVENTS && seen_failures.insert(key) {
                        failures.push(OperationFailure {
                            method,
                            request_key,
                            occurred_at,
                            code,
                        });
                        if failures.len() > MAX_FAILURES {
                            failures.sort_by_key(|f| f.occurred_at.clone());
                            failures.remove(0);
                        }
                    }
                }
            }
            JournalEvent::NetworkFailure {
                code,
                service,
                hostname,
                occurred_at,
                request_key,
                association,
                action,
                generation,
            } => {
                if (generation == expected_generation || generation == desktop_generation)
                    && parse_trace_time(&occurred_at).is_some_and(|at| at >= birth && at <= now)
                {
                    let key =
                        format!("{code}|{service}|{hostname:?}|{occurred_at}|{request_key:?}");
                    if seen_network.len() < MAX_RETAINED_EVENTS && seen_network.insert(key) {
                        network.push(NetworkFailure {
                            code,
                            service,
                            hostname,
                            occurred_at,
                            request_key,
                            association,
                            action,
                        });
                        if network.len() > MAX_NETWORK {
                            network.sort_by_key(|f| f.occurred_at.clone());
                            network.remove(0);
                        }
                    }
                }
            }
            JournalEvent::Gap { occurred_at } => {
                pass2_gap |=
                    parse_trace_time(&occurred_at).is_none_or(|at| at >= birth && at <= now)
            }
        }
    });
    gap |= pass2_gap || scan_gap;
    let mut pending = Vec::new();
    for (key, mut rows) in requests {
        rows.sort_by_key(|r| r.received_at.clone());
        let times = responses.remove(&key).unwrap_or_default();
        let mut ordered: Vec<(DateTime<Utc>, bool, usize)> = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            if let Some(at) = parse_trace_time(&row.received_at) {
                ordered.push((at, false, i));
            }
        }
        for at in times {
            ordered.push((at, true, 0));
        }
        ordered.sort_by_key(|(at, is_response, _)| (*at, *is_response));
        let mut active: Vec<usize> = Vec::new();
        let mut resolved = false;
        for (at, is_response, index) in ordered {
            if !is_response {
                active.push(index);
                continue;
            }
            let matches: Vec<usize> = active
                .iter()
                .copied()
                .filter(|i| {
                    parse_trace_time(&rows[*i].received_at)
                        .is_some_and(|request_at| request_at <= at)
                })
                .collect();
            if matches.len() == 1 {
                active.retain(|i| *i != matches[0]);
                resolved = true;
            } else if matches.len() > 1 {
                gap = true;
            } else if !resolved {
                gap = true;
            }
        }
        pending.extend(active.into_iter().map(|i| rows[i].clone()));
    }
    if responses
        .values()
        .flatten()
        .any(|at| *at >= birth && *at <= now)
    {
        gap = true;
    }
    if !verify_journal_snapshot(output, &files) {
        gap = true;
    }
    pending.sort_by_key(|p| std::cmp::Reverse(p.age_seconds));
    pending.truncate(MAX_PENDING);
    failures.sort_by_key(|f| f.occurred_at.clone());
    failures.reverse();
    failures.truncate(MAX_FAILURES);
    network.sort_by_key(|f| f.occurred_at.clone());
    network.reverse();
    network.truncate(MAX_NETWORK);
    let status = if gap { "partial" } else { "available" }.to_string();
    RequestTraceProjection {
        status,
        pending,
        recent_failures: failures,
        network,
        gap,
    }
}

fn parse_trace_time(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|v| v.with_timezone(&Utc))
}
struct JournalSnapshotFile {
    path: PathBuf,
    file: File,
    len: u64,
    digest: String,
    identity: Option<(u32, u64)>,
    paths_at_capture: Vec<(PathBuf, bool)>,
}
fn open_journal_snapshot(root: &Path) -> (Vec<JournalSnapshotFile>, bool, bool) {
    let mut files = Vec::new();
    let mut gap = false;
    let paths: Vec<_> = journal_paths(root)
        .into_iter()
        .map(|p| {
            let exists = p.exists();
            (p, exists)
        })
        .collect();
    let present = paths.iter().any(|(_, exists)| *exists);
    for (path, exists) in &paths {
        if !exists {
            continue;
        }
        let mut file = match File::open(&path) {
            Ok(f) => f,
            Err(_) => {
                gap = true;
                continue;
            }
        };
        let meta = match file.metadata() {
            Ok(m) => m,
            Err(_) => {
                gap = true;
                continue;
            }
        };
        if meta.len() > JOURNAL_LIMIT + MAX_LINE as u64 + 1 {
            gap = true;
        }
        let len = meta.len().min(JOURNAL_LIMIT + MAX_LINE as u64 + 1);
        let identity = journal_file_identity(&file);
        #[cfg(windows)]
        if identity.is_none() {
            gap = true;
            continue;
        }
        let digest = match hash_prefix(&mut file, len) {
            Ok(v) => v,
            Err(_) => {
                gap = true;
                continue;
            }
        };
        if file.seek(SeekFrom::Start(0)).is_err() {
            gap = true;
            continue;
        }
        files.push(JournalSnapshotFile {
            path: path.clone(),
            file,
            len,
            digest,
            identity,
            paths_at_capture: paths.clone(),
        });
    }
    (files, gap, present)
}
#[cfg(windows)]
fn journal_file_identity(file: &File) -> Option<(u32, u64)> {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    #[derive(Default)]
    struct FileInfo {
        attributes: u32,
        creation_low: u32,
        creation_high: u32,
        access_low: u32,
        access_high: u32,
        write_low: u32,
        write_high: u32,
        volume_serial: u32,
        size_high: u32,
        size_low: u32,
        links: u32,
        index_high: u32,
        index_low: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(handle: *mut std::ffi::c_void, info: *mut FileInfo) -> i32;
    }
    let mut info = FileInfo::default();
    // The handle is a live File handle; the API only fills a fixed-size identity record.
    let ok = unsafe {
        GetFileInformationByHandle(file.as_raw_handle() as *mut std::ffi::c_void, &mut info)
    };
    (ok != 0).then_some((
        info.volume_serial,
        ((info.index_high as u64) << 32) | info.index_low as u64,
    ))
}
#[cfg(not(windows))]
fn journal_file_identity(_file: &File) -> Option<(u32, u64)> {
    None
}
fn hash_prefix(file: &mut File, len: u64) -> std::io::Result<String> {
    file.seek(SeekFrom::Start(0))?;
    let mut take = file.take(len);
    let mut hash = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = take.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(format!("{:x}", hash.finalize()))
}
fn scan_journal_snapshot(files: &[JournalSnapshotFile], mut visit: impl FnMut(&[u8])) -> bool {
    let mut incomplete = false;
    for snap in files {
        let mut file = match snap.file.try_clone() {
            Ok(f) => f,
            Err(_) => {
                incomplete = true;
                continue;
            }
        };
        if file.seek(SeekFrom::Start(0)).is_err() {
            incomplete = true;
            continue;
        }
        let mut reader = BufReader::new(file.take(snap.len));
        loop {
            let mut line = Vec::with_capacity(512);
            let mut oversize = false;
            let mut ended = false;
            let mut file_eof = false;
            while !ended {
                let (used, done, eof) = match reader.fill_buf() {
                    Ok(buf) if buf.is_empty() => (0, true, true),
                    Ok(buf) => {
                        let end = buf.iter().position(|b| *b == b'\n');
                        let take = end.map_or(buf.len(), |i| i + 1);
                        let room = MAX_LINE.saturating_add(1).saturating_sub(line.len());
                        if take > room {
                            oversize = true;
                        }
                        let copy = take.min(room);
                        line.extend_from_slice(&buf[..copy]);
                        (take, end.is_some(), false)
                    }
                    Err(_) => {
                        incomplete = true;
                        (0, true, true)
                    }
                };
                if used > 0 {
                    reader.consume(used);
                }
                if done {
                    if eof && line.is_empty() {
                        file_eof = true;
                        break;
                    }
                    if eof {
                        incomplete = true;
                    }
                    ended = true;
                }
            }
            if file_eof {
                break;
            }
            if oversize || line.len() > MAX_LINE {
                incomplete = true;
                continue;
            }
            if line.last() == Some(&b'\n') {
                line.pop();
            }
            if !line.is_empty() {
                visit(&line);
            }
        }
    }
    incomplete
}
fn verify_journal_snapshot(root: &Path, files: &[JournalSnapshotFile]) -> bool {
    for snap in files {
        let Ok(mut file) = File::open(&snap.path) else {
            return false;
        };
        let Ok(meta) = file.metadata() else {
            return false;
        };
        if meta.len() < snap.len {
            return false;
        }
        #[cfg(windows)]
        if snap.identity.is_none() || journal_file_identity(&file) != snap.identity {
            return false;
        }
        if hash_prefix(&mut file, snap.len).ok().as_deref() != Some(snap.digest.as_str()) {
            return false;
        }
    }
    if let Some(first) = files.first() {
        if first
            .paths_at_capture
            .iter()
            .any(|(path, was_present)| path.exists() != *was_present)
        {
            return false;
        }
    }
    let _ = root;
    true
}
#[derive(Debug)]
struct DbRow {
    id: i64,
    ts: i64,
    nanos: i64,
    body: Option<String>,
    body_len: i64,
    proc: String,
}
fn scan_sqlite(db: &Path, out: &Path, state: &mut Cursor) -> rusqlite::Result<bool> {
    let c = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    c.busy_timeout(Duration::from_millis(50))?;
    let max: i64 = c.query_row("SELECT COALESCE(MAX(id),0) FROM logs", [], |r| r.get(0))?;
    if max < state.last_id {
        state.last_id = max;
        let _ = append(
            out,
            &JournalEvent::Gap {
                occurred_at: Utc::now().to_rfc3339(),
            },
        );
    }
    let mut batches = 0;
    while state.last_id < max && batches < MAX_BATCHES_PER_WAKE {
        batches += 1;
        let mut st=c.prepare("SELECT id,ts,ts_nanos,CASE WHEN length(COALESCE(feedback_log_body,''))<=?3 THEN COALESCE(feedback_log_body,'') ELSE NULL END,COALESCE(process_uuid,''),length(COALESCE(feedback_log_body,'')) FROM logs WHERE id>?1 AND target='codex_app_server::message_processor' ORDER BY id LIMIT ?2")?;
        let rows = st.query_map(
            rusqlite::params![state.last_id, MAX_ROWS, MAX_LINE as i64],
            |r| {
                Ok(DbRow {
                    id: r.get(0)?,
                    ts: r.get(1)?,
                    nanos: r.get(2)?,
                    body: r.get(3)?,
                    proc: r.get(4)?,
                    body_len: r.get(5)?,
                })
            },
        )?;
        let mut count = 0;
        for row in rows {
            let row = row?;
            count += 1;
            if row.body_len > MAX_LINE as i64 {
                if let Err(error) = append(
                    out,
                    &JournalEvent::Gap {
                        occurred_at: Utc::now().to_rfc3339(),
                    },
                ) {
                    return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error)));
                }
                state.last_id = row.id;
                continue;
            }
            if let Some((method, id, connection)) = row.body.as_deref().and_then(parse_request) {
                let Some(key) = safe_request_key(&id, &method) else {
                    append(
                        out,
                        &JournalEvent::Gap {
                            occurred_at: Utc::now().to_rfc3339(),
                        },
                    )
                    .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
                    state.last_id = row.id;
                    continue;
                };
                let (pid, process_key) = parse_process(&row.proc);
                let Some(received) =
                    DateTime::<Utc>::from_timestamp(row.ts, row.nanos.clamp(0, 999_999_999) as u32)
                else {
                    if let Err(error) = append(
                        out,
                        &JournalEvent::Gap {
                            occurred_at: Utc::now().to_rfc3339(),
                        },
                    ) {
                        return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error)));
                    }
                    state.last_id = row.id;
                    continue;
                };
                if state
                    .observed_after
                    .as_deref()
                    .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                    .is_some_and(|boundary| received < boundary.with_timezone(&Utc))
                {
                    state.last_id = row.id;
                    continue;
                }
                let received = received.to_rfc3339();
                if let Err(error) = append(
                    out,
                    &JournalEvent::Request {
                        source_id: format!(
                            "{}:{}:{}",
                            db.file_name().unwrap_or_default().to_string_lossy(),
                            row.id,
                            process_key.as_deref().unwrap_or("unknown")
                        ),
                        method,
                        request_key: key,
                        received_at: received,
                        handling_pid: pid,
                        connection_id: connection,
                        process_key,
                    },
                ) {
                    return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error)));
                }
            }
            state.last_id = row.id;
        }
        if count < MAX_ROWS as usize {
            state.last_id = max;
            break;
        }
    }
    Ok(state.last_id < max)
}
fn parse_request(s: &str) -> Option<(String, String, Option<u32>)> {
    let s = s.strip_prefix("app-server request: ")?;
    let m = s.split_whitespace().next()?;
    if !ALLOWED_METHODS.contains(&m) {
        return None;
    }
    let request_field = s.split("request_id=").nth(1)?;
    let id = if let Some((_, value)) = request_field.split_once('"') {
        value.split('"').next()?
    } else {
        request_field
            .split(|c: char| c.is_ascii_whitespace() || c == ')')
            .next()?
    };
    if id.is_empty() || id.len() > 256 {
        return None;
    }
    let conn = s.split("connection_id=").nth(1).and_then(|value| {
        let value = value.split_once('(').map(|(_, v)| v).unwrap_or(value);
        value
            .split(|c: char| !c.is_ascii_digit())
            .next()?
            .parse()
            .ok()
    });
    Some((m.to_string(), id.to_string(), conn))
}
fn safe_request_key(id: &str, method: &str) -> Option<String> {
    let (prefix, suffix) = id.rsplit_once(':')?;
    // Desktop's auth bootstrap uses a distinct ID prefix for this same method.
    // Canonicalizing only that exact alias keeps both source joins content-free.
    let matches_method =
        prefix == method || (method == "getAuthStatus" && prefix == "desktop-auth");
    if !matches_method || !ALLOWED_METHODS.contains(&method) || !valid_uuid(suffix) {
        return None;
    }
    Some(digest(&format!("{method}:{}", suffix.to_ascii_lowercase())))
}
fn parse_process(s: &str) -> (Option<u32>, Option<String>) {
    let mut p = s.split(':');
    if p.next() != Some("pid") {
        return (None, None);
    }
    let pid = p.next().and_then(|x| x.parse::<u32>().ok());
    let uuid = p.next();
    if p.next().is_some() || !uuid.is_some_and(valid_uuid) {
        return (pid, None);
    }
    let Some(pid_value) = pid else {
        return (None, None);
    };
    (
        Some(pid_value),
        Some(format!(
            "pid:{}:{}",
            pid_value,
            uuid.unwrap().to_ascii_lowercase()
        )),
    )
}
fn valid_uuid(s: &str) -> bool {
    s.len() == 36
        && s.chars().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}
fn scan_desktop(root: &Path, out: &Path, state: &mut Cursor) -> std::io::Result<bool> {
    let _ = fs::read_dir(root)?;
    let mut more = false;
    let mut remaining = MAX_DESKTOP_BYTES_PER_WAKE;
    let mut paths = technical_files(root);
    if let Some(after) = state.desktop_after.as_ref() {
        if let Some(index) = paths
            .iter()
            .position(|path| path.to_string_lossy() == after.as_str())
        {
            let len = paths.len();
            paths.rotate_left((index + 1) % len);
        }
    }
    let mut last_scanned = None;
    for path in paths.iter().take(MAX_DESKTOP_FILES_PER_WAKE) {
        if remaining == 0 {
            more = true;
            break;
        }
        let key = path.to_string_lossy().into_owned();
        last_scanned = Some(key.clone());
        let meta = match fs::metadata(path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let signature = file_signature(path).unwrap_or_default();
        let identity = file_identity(&meta);
        let mut cur = state.desktop.remove(&key).unwrap_or(DesktopCursor {
            offset: 0,
            generation: format!("desktop-pid:{}", desktop_pid(path).unwrap_or_default()),
            signature: signature.clone(),
            file_identity: identity,
            partial: Vec::new(),
        });
        let old_cursor = cur.clone();
        if meta.len() < cur.offset
            || (meta.len() == cur.offset && signature != cur.signature)
            || (identity.is_some() && cur.file_identity.is_some() && identity != cur.file_identity)
        {
            cur.offset = 0;
            cur.partial.clear();
            cur.signature = signature;
            cur.file_identity = identity;
            if let Err(error) = append(
                out,
                &JournalEvent::Gap {
                    occurred_at: Utc::now().to_rfc3339(),
                },
            ) {
                state.desktop.insert(key, old_cursor);
                return Err(error);
            }
        }
        let mut f = File::open(path)?;
        f.seek(SeekFrom::Start(cur.offset))?;
        let budget = remaining.min(MAX_DESKTOP_BYTES_PER_FILE);
        let mut reader = BufReader::new(f).take(budget);
        let mut consumed = 0u64;
        while consumed < budget {
            let mut line = Vec::new();
            let old_partial_len = cur.partial.len() as u64;
            let n = reader.read_until(b'\n', &mut line)?;
            if n == 0 {
                break;
            }
            consumed += n as u64;
            if line.len() > MAX_LINE {
                cur.partial.clear();
                append(
                    out,
                    &JournalEvent::Gap {
                        occurred_at: Utc::now().to_rfc3339(),
                    },
                )?;
                continue;
            }
            if !line.ends_with(b"\n") {
                if cur.partial.len().saturating_add(line.len()) > MAX_LINE {
                    cur.partial.clear();
                    append(
                        out,
                        &JournalEvent::Gap {
                            occurred_at: Utc::now().to_rfc3339(),
                        },
                    )?;
                } else {
                    cur.partial.extend_from_slice(&line);
                }
                break;
            }
            if cur.partial.len().saturating_add(line.len()) > MAX_LINE {
                cur.partial.clear();
                append(
                    out,
                    &JournalEvent::Gap {
                        occurred_at: Utc::now().to_rfc3339(),
                    },
                )?;
                continue;
            }
            let mut complete = std::mem::take(&mut cur.partial);
            complete.extend_from_slice(&line);
            if let Ok(s) = std::str::from_utf8(&complete) {
                if let Err(error) = observe_desktop(s, &cur.generation, out) {
                    cur.offset = cur
                        .offset
                        .saturating_add(consumed.saturating_sub(n as u64))
                        .saturating_sub(old_partial_len);
                    cur.partial.clear();
                    state.desktop.insert(key, cur);
                    return Err(error);
                }
            }
        }
        cur.offset = cur.offset.saturating_add(consumed);
        cur.signature = file_signature(path).unwrap_or(cur.signature);
        remaining = remaining.saturating_sub(consumed);
        more |= cur.offset < meta.len();
        state.desktop.insert(key, cur);
    }
    state.desktop_after = last_scanned.or_else(|| state.desktop_after.clone());
    Ok(more)
}
fn observe_desktop(s: &str, generation: &str, out: &Path) -> std::io::Result<()> {
    let Some((time, rest)) = s.split_once(' ') else {
        return Ok(());
    };
    let Ok(dt) = DateTime::parse_from_rfc3339(time) else {
        return Ok(());
    };
    let at = dt.with_timezone(&Utc).to_rfc3339();
    let method = field(rest, "method=")
        .filter(|x| ALLOWED_METHODS.contains(&x.as_str()))
        .or_else(|| {
            ALLOWED_METHODS
                .iter()
                .find(|m| rest.contains(**m))
                .map(|m| m.to_string())
        });
    let request = field(rest, "requestId=")
        .filter(|x| !x.is_empty() && x.len() <= 256)
        .and_then(|x| method.as_deref().and_then(|m| safe_request_key(&x, m)));
    if rest.contains("response_routed")
        && (rest.contains("hadPending=true") || rest.contains("hadPending=false"))
    {
        // The trace is intentionally limited to ALLOWED_METHODS. A recognized
        // method outside that set has no correlation role in this projection.
        // Ignore it before journaling; malformed tracked methods remain fail-closed.
        if field(rest, "method=").is_some_and(|value| !ALLOWED_METHODS.contains(&value.as_str())) {
            return Ok(());
        }
        append(
            out,
            &JournalEvent::Response {
                method: method.unwrap_or_default(),
                request_key: request,
                occurred_at: at,
                generation: generation.to_string(),
            },
        )?;
        return Ok(());
    }
    let lower = rest.to_ascii_lowercase();
    if lower.contains("failed to load local plugin inventory")
        || lower.contains("timed out waiting for mcp response")
        || lower.contains("app server request timed out after dispatch")
    {
        let code = if lower.contains("timed out") || lower.contains("timeout") {
            "request_timeout"
        } else {
            "operation_failure"
        };
        append(
            out,
            &JournalEvent::OperationFailure {
                method: operation_failure_method(rest),
                request_key: request,
                occurred_at: at,
                code: code.into(),
                generation: generation.to_string(),
            },
        )?;
        return Ok(());
    }
    let known_accounts =
        lower.contains("chatgpt-account-lookup") || lower.contains("accounts_request_failed");
    let allowed_host = field(rest, "hostname=").filter(|h| ALLOWED_HOSTS.contains(&h.as_str()));
    let network_marker = lower.contains("accounts_request_failed")
        || lower.contains("eai_again")
        || lower.contains("enotfound")
        || lower.contains("econnreset")
        || lower.contains("econnrefused")
        || lower.contains("proxy_error");
    if network_marker && (known_accounts || allowed_host.is_some()) {
        let status = field(rest, "accountsHttpStatus=").and_then(|s| s.parse::<u16>().ok());
        let transport = lower.contains("accounts_request_failed") && status.unwrap_or(0) == 0;
        let code = match status {
            Some(401) => Some(("unauthorized", "check_sign_in")),
            Some(403) => Some(("access_denied", "check_sign_in")),
            _ if lower.contains("eai_again") || lower.contains("enotfound") => {
                Some(("dns_failure", "check_tunnel"))
            }
            _ if lower.contains("econnreset") => Some(("connection_reset", "check_tunnel")),
            _ if lower.contains("econnrefused") => Some(("connection_failure", "check_tunnel")),
            _ if lower.contains("proxy_error") => Some(("proxy_failure", "check_tunnel")),
            _ if transport => Some(("account_transport_failure", "check_tunnel")),
            _ => None,
        };
        if let Some((code, action)) = code {
            let association = if request.is_some() {
                "explicit_request"
            } else {
                "temporal"
            };
            append(
                out,
                &JournalEvent::NetworkFailure {
                    code: code.into(),
                    service: if known_accounts {
                        "accounts".into()
                    } else {
                        "openai".into()
                    },
                    hostname: allowed_host,
                    occurred_at: at,
                    request_key: request,
                    association: association.into(),
                    action: action.into(),
                    generation: generation.to_string(),
                },
            )?;
        }
    }
    Ok(())
}
fn operation_failure_method(rest: &str) -> Option<String> {
    // Recovery consumes positive failure evidence. Restrict attribution to an
    // explicit method field or the known Desktop timeout message, so an
    // unrelated plugin error mentioning an auth method cannot authorize a reset.
    if let Some(method) = field(rest, "method=") {
        return ALLOWED_METHODS.contains(&method.as_str()).then_some(method);
    }
    let (_, tail) = rest.split_once("Timed out waiting for MCP response to ")?;
    let method = tail
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '/')
        .next()?;
    ALLOWED_METHODS
        .contains(&method)
        .then(|| method.to_string())
}
fn field(s: &str, key: &str) -> Option<String> {
    let tail = s.split(key).nth(1)?;
    let v = tail
        .split(|c: char| c.is_ascii_whitespace() || c == ',' || c == ')')
        .next()?
        .trim_matches(['"', '\'']);
    (!v.is_empty() && v.len() <= 256).then(|| v.to_string())
}
fn is_sqlite_hint(p: &Path, root: &Path) -> bool {
    p.parent() == Some(root)
        && p.file_name().is_some_and(|n| {
            n.to_string_lossy().starts_with("logs_") && n.to_string_lossy().contains(".sqlite")
        })
}
fn is_technical_log(p: &Path, root: &Path) -> bool {
    p.starts_with(root) && desktop_pid(p).is_some() && p.extension().is_some_and(|x| x == "log")
}
fn technical_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    fn descend(dir: &Path, root: &Path, depth: usize, visited: &mut usize, out: &mut Vec<PathBuf>) {
        if depth > 4 || out.len() >= 128 || *visited >= 256 {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = entries
            .flatten()
            .take(256usize.saturating_sub(*visited))
            .collect();
        entries.sort_by_key(|entry| {
            std::cmp::Reverse(entry.metadata().ok().and_then(|m| m.modified().ok()))
        });
        for entry in entries {
            *visited += 1;
            if *visited > 256 {
                break;
            }
            let path = entry.path();
            if path.is_dir() {
                descend(&path, root, depth + 1, visited, out);
            } else if is_technical_log(&path, root) {
                out.push(path);
                if out.len() >= 128 {
                    break;
                }
            }
        }
    }
    let cutoff = std::time::SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60);
    let mut visited = 0;
    descend(root, root, 0, &mut visited, &mut out);
    out.retain(|p| {
        fs::metadata(p)
            .ok()
            .and_then(|m| m.modified().ok())
            .is_some_and(|m| m >= cutoff)
    });
    out.sort_by_key(|p| std::cmp::Reverse(fs::metadata(p).ok().and_then(|m| m.modified().ok())));
    out.truncate(MAX_DESKTOP_FILES_PER_WAKE);
    out
}
fn baseline_desktop(root: &Path, state: &mut Cursor) {
    for p in technical_files(root) {
        if let Ok(m) = fs::metadata(&p) {
            state
                .desktop
                .entry(p.to_string_lossy().into_owned())
                .or_insert(DesktopCursor {
                    offset: m.len(),
                    generation: format!("desktop-pid:{}", desktop_pid(&p).unwrap_or_default()),
                    signature: file_signature(&p).unwrap_or_default(),
                    file_identity: file_identity(&m),
                    partial: Vec::new(),
                });
        }
    }
}
fn file_identity(meta: &fs::Metadata) -> Option<u128> {
    meta.created()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_nanos())
}
fn file_signature(path: &Path) -> Option<String> {
    let mut f = File::open(path).ok()?;
    let mut b = vec![0; 256];
    let n = f.read(&mut b).ok()?;
    Some(digest(&String::from_utf8_lossy(&b[..n])))
}
fn desktop_pid(p: &Path) -> Option<u32> {
    let name = p.file_name()?.to_str()?;
    let mut parts = name.strip_prefix("codex-desktop-")?.split('-');
    let uuid = (0..5)
        .map(|_| parts.next())
        .collect::<Option<Vec<_>>>()?
        .join("-");
    if !valid_uuid(&uuid) {
        return None;
    }
    parts.next()?.parse().ok()
}
fn latest_database(root: &Path) -> Option<PathBuf> {
    fs::read_dir(root)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            let v = n
                .strip_prefix("logs_")?
                .strip_suffix(".sqlite")?
                .parse::<u64>()
                .ok()?;
            Some((v, e.path()))
        })
        .max_by_key(|x| x.0)
        .map(|x| x.1)
}
fn max_id(path: &Path) -> rusqlite::Result<i64> {
    let c = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    c.busy_timeout(Duration::from_millis(50))?;
    c.query_row("SELECT COALESCE(MAX(id),0) FROM logs", [], |r| r.get(0))
}
fn digest(s: &str) -> String {
    format!("{:x}", Sha256::digest(s.as_bytes()))
}
fn valid_digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}
fn journal_paths(root: &Path) -> Vec<PathBuf> {
    let p = root.join("codex-request-trace.jsonl");
    let mut v = vec![p.clone()];
    v.extend((1..=JOURNAL_ROTATIONS).map(|i| p.with_extension(format!("jsonl.{i}"))));
    v
}
fn rotate(path: &Path) -> std::io::Result<()> {
    if fs::metadata(path).map(|m| m.len()).unwrap_or(0) < JOURNAL_LIMIT {
        return Ok(());
    }
    let _ = fs::remove_file(path.with_extension(format!("jsonl.{JOURNAL_ROTATIONS}")));
    for i in (1..JOURNAL_ROTATIONS).rev() {
        let a = path.with_extension(format!("jsonl.{i}"));
        if a.exists() {
            fs::rename(a, path.with_extension(format!("jsonl.{}", i + 1)))?
        }
    }
    fs::rename(path, path.with_extension("jsonl.1"))
}
fn append(root: &Path, event: &JournalEvent) -> std::io::Result<()> {
    let p = root.join("codex-request-trace.jsonl");
    rotate(&p)?;
    let mut f = OpenOptions::new().create(true).append(true).open(p)?;
    serde_json::to_writer(&mut f, event).map_err(std::io::Error::other)?;
    f.write_all(b"\n")?;
    f.flush()
}
fn cursor_path(root: &Path) -> PathBuf {
    root.join("codex-request-trace.cursor.json")
}
fn load_cursor(root: &Path) -> std::io::Result<Cursor> {
    let p = cursor_path(root);
    match fs::read(p) {
        Ok(b) => serde_json::from_slice(&b).map_err(std::io::Error::other),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Cursor::default()),
        Err(e) => Err(e),
    }
}
fn save_cursor(root: &Path, c: &Cursor) -> std::io::Result<()> {
    // Commit event bytes before the durable source position advances.
    for journal in journal_paths(root) {
        match OpenOptions::new().read(true).write(true).open(journal) {
            Ok(file) => file.sync_data()?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    let p = cursor_path(root);
    let tmp = p.with_extension("tmp");
    let mut f = File::create(&tmp)?;
    let mut persisted = c.clone();
    for desktop in persisted.desktop.values_mut() {
        desktop.offset = desktop.offset.saturating_sub(desktop.partial.len() as u64);
        desktop.partial.clear();
    }
    serde_json::to_writer(&mut f, &persisted).map_err(std::io::Error::other)?;
    f.sync_all()?;
    fs::rename(tmp, p)
}

#[cfg(test)]
pub(crate) fn write_test_recovery_trace(
    output: &Path,
    now: DateTime<Utc>,
    response: bool,
    gap: bool,
) {
    observe_desktop(&format!("{} info [AppServerConnection] response_routed hadPending=true method=fs/readFile requestId=fixture-untracked",now.to_rfc3339()),"desktop-pid:10",output).unwrap();
    append(
        output,
        &JournalEvent::Response {
            method: String::new(),
            request_key: None,
            occurred_at: now.to_rfc3339(),
            generation: "desktop-pid:10".into(),
        },
    )
    .unwrap();
    let id = "getAuthStatus:01234567-89ab-4cde-8fab-0123456789ab";
    let key = safe_request_key(id, "getAuthStatus").unwrap();
    append(
        output,
        &JournalEvent::Request {
            source_id: "fixture:auth".into(),
            method: "getAuthStatus".into(),
            request_key: key.clone(),
            received_at: (now - chrono::Duration::seconds(100)).to_rfc3339(),
            handling_pid: Some(42),
            connection_id: Some(0),
            process_key: Some("pid:42:01234567-89ab-4cde-8fab-0123456789ab".into()),
        },
    )
    .unwrap();
    if response {
        append(
            output,
            &JournalEvent::Response {
                method: "getAuthStatus".into(),
                request_key: Some(key),
                occurred_at: now.to_rfc3339(),
                generation: "desktop-pid:10".into(),
            },
        )
        .unwrap();
    }
    if gap {
        append(
            output,
            &JournalEvent::Gap {
                occurred_at: now.to_rfc3339(),
            },
        )
        .unwrap();
    }
}
#[cfg(test)]
pub(crate) fn write_test_large_trace(output: &Path, now: DateTime<Utc>, pairs: usize) {
    let req_at = (now - chrono::Duration::seconds(180)).to_rfc3339();
    let resp_at = (now - chrono::Duration::seconds(120)).to_rfc3339();
    for i in 0..pairs {
        let key = format!("{:064x}", i + 1);
        append(
            output,
            &JournalEvent::Request {
                source_id: format!("fixture:pair:{i}"),
                method: "thread/list".into(),
                request_key: key.clone(),
                received_at: req_at.clone(),
                handling_pid: Some(42),
                connection_id: Some(0),
                process_key: Some("pid:42:01234567-89ab-4cde-8fab-0123456789ab".into()),
            },
        )
        .unwrap();
        append(
            output,
            &JournalEvent::Response {
                method: "thread/list".into(),
                request_key: Some(key),
                occurred_at: resp_at.clone(),
                generation: "desktop-pid:10".into(),
            },
        )
        .unwrap();
    }
    write_test_recovery_trace(output, now, false, false);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn out_of_scope_desktop_responses_do_not_gap_but_unidentified_tracked_response_does() {
        let dir = std::env::temp_dir().join(format!(
            "trace-untracked-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let now = Utc::now();
        observe_desktop(&format!("{} info [AppServerConnection] response_routed hadPending=true method=fs/readFile requestId=read-1",now.to_rfc3339()),"desktop-pid:10",&dir).unwrap();
        // Retained rows produced by older writers had no tracked-method identity.
        append(
            &dir,
            &JournalEvent::Response {
                method: String::new(),
                request_key: None,
                occurred_at: now.to_rfc3339(),
                generation: "desktop-pid:10".into(),
            },
        )
        .unwrap();
        let key = safe_request_key(
            "getAuthStatus:01234567-89ab-4cde-8fab-0123456789ab",
            "getAuthStatus",
        )
        .unwrap();
        append(
            &dir,
            &JournalEvent::Request {
                source_id: "auth:pending".into(),
                method: "getAuthStatus".into(),
                request_key: key.clone(),
                received_at: (now - chrono::Duration::seconds(100)).to_rfc3339(),
                handling_pid: Some(42),
                connection_id: Some(0),
                process_key: Some("pid:42:01234567-89ab-4cde-8fab-0123456789ab".into()),
            },
        )
        .unwrap();
        let pending = read_projection(&dir, 10, 10, 42, now - chrono::Duration::hours(1), now);
        assert_eq!(pending.status, "available");
        assert!(!pending.gap);
        assert_eq!(pending.pending.len(), 1);
        append(
            &dir,
            &JournalEvent::Response {
                method: "getAuthStatus".into(),
                request_key: Some(key),
                occurred_at: now.to_rfc3339(),
                generation: "desktop-pid:10".into(),
            },
        )
        .unwrap();
        let complete = read_projection(&dir, 10, 10, 42, now - chrono::Duration::hours(1), now);
        assert_eq!(complete.status, "available");
        assert!(complete.pending.is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn routed_auth_response_matches_transport_owner_and_current_server() {
        let dir = std::env::temp_dir().join(format!(
            "trace-transport-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let now = Utc::now();
        let birth = now - chrono::Duration::minutes(5);
        let received = now - chrono::Duration::seconds(100);
        let key = safe_request_key(
            "getAuthStatus:01234567-89ab-4cde-8fab-0123456789ab",
            "getAuthStatus",
        )
        .unwrap();
        append(
            &dir,
            &JournalEvent::Request {
                source_id: "auth:current".into(),
                method: "getAuthStatus".into(),
                request_key: key.clone(),
                received_at: received.to_rfc3339(),
                handling_pid: Some(42),
                connection_id: Some(0),
                process_key: Some("pid:42:01234567-89ab-4cde-8fab-0123456789ab".into()),
            },
        )
        .unwrap();
        let answer = |owner: u32, at: DateTime<Utc>| {
            append(
                &dir,
                &JournalEvent::Response {
                    method: "getAuthStatus".into(),
                    request_key: Some(key.clone()),
                    occurred_at: at.to_rfc3339(),
                    generation: format!("desktop-pid:{owner}"),
                },
            )
            .unwrap();
        };
        answer(10, now);
        answer(99, now);
        answer(20, birth - chrono::Duration::seconds(1));
        assert_eq!(
            read_projection(&dir, 10, 20, 42, birth, now).pending.len(),
            1
        );
        answer(20, now);
        assert!(read_projection(&dir, 10, 20, 42, birth, now)
            .pending
            .is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tracked_response_without_correlation_identity_keeps_projection_partial() {
        let dir = std::env::temp_dir().join(format!(
            "trace-missing-id-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let now = Utc::now();
        append(
            &dir,
            &JournalEvent::Response {
                method: "getAuthStatus".into(),
                request_key: None,
                occurred_at: now.to_rfc3339(),
                generation: "desktop-pid:10".into(),
            },
        )
        .unwrap();
        let projection = read_projection(&dir, 10, 10, 42, now - chrono::Duration::hours(1), now);
        assert_eq!(projection.status, "partial");
        assert!(projection.gap);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn retained_failures_keep_latest_after_more_than_256_events() {
        let dir = std::env::temp_dir().join(format!(
            "trace-many-failures-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let now = Utc::now();
        for i in 0..300 {
            append(
                &dir,
                &JournalEvent::OperationFailure {
                    method: Some("getAuthStatus".into()),
                    request_key: None,
                    occurred_at: (now - chrono::Duration::seconds(300 - i)).to_rfc3339(),
                    code: "request_timeout".into(),
                    generation: "desktop-pid:10".into(),
                },
            )
            .unwrap();
        }
        let observed = read_projection(&dir, 10, 10, 42, now - chrono::Duration::hours(1), now);
        let _ = fs::remove_dir_all(dir);
        assert_eq!(observed.status, "available");
        assert_eq!(observed.recent_failures.len(), MAX_FAILURES);
        assert_eq!(
            observed.recent_failures[0].occurred_at,
            (now - chrono::Duration::seconds(1)).to_rfc3339()
        );
    }
    #[test]
    fn failure_method_uses_explicit_evidence_and_ignores_incidental_auth_names() {
        assert_eq!(
            operation_failure_method(
                "App server request timed out after dispatch method=account/read"
            ),
            Some("account/read".into())
        );
        assert_eq!(operation_failure_method("errorMessage=\"Timed out waiting for MCP response to getAuthStatus\" errorName=Error"),Some("getAuthStatus".into()));
        assert_eq!(
            operation_failure_method(
                "Failed to load local plugin inventory; context=getAuthStatus"
            ),
            None
        );
        assert_eq!(
            operation_failure_method("Timed out waiting for MCP response to getAuthStatusOther"),
            None
        );
        assert_eq!(
            operation_failure_method(
                "App server request timed out after dispatch method=unknown context=getAuthStatus"
            ),
            None
        );
    }
    #[test]
    fn real_desktop_auth_timeout_retains_positive_failure_through_gap() {
        let dir = std::env::temp_dir().join(format!(
            "trace-positive-timeout-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let now = Utc::now();
        write_test_recovery_trace(&dir, now, false, true);
        observe_desktop(&format!("{} info errorMessage=\"Timed out waiting for MCP response to getAuthStatus\" errorName=Error",now.to_rfc3339()),"desktop-pid:10",&dir).unwrap();
        let projection = read_projection(&dir, 10, 10, 42, now - chrono::Duration::minutes(5), now);
        assert_eq!(projection.status, "partial");
        assert!(projection.gap);
        assert_eq!(projection.recent_failures.len(), 1);
        assert_eq!(
            projection.recent_failures[0].method.as_deref(),
            Some("getAuthStatus")
        );
        assert_eq!(projection.recent_failures[0].code, "request_timeout");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cross_source_append_order_reconciles_by_event_time() {
        let dir = std::env::temp_dir().join(format!(
            "trace-reversed-capture-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let now = Utc::now();
        let key = "b".repeat(64);
        append(
            &dir,
            &JournalEvent::Response {
                method: "getAuthStatus".into(),
                request_key: Some(key.clone()),
                occurred_at: (now - chrono::Duration::seconds(5)).to_rfc3339(),
                generation: "desktop-pid:10".into(),
            },
        )
        .unwrap();
        append(
            &dir,
            &JournalEvent::Request {
                source_id: "reversed:request".into(),
                method: "getAuthStatus".into(),
                request_key: key,
                received_at: (now - chrono::Duration::seconds(100)).to_rfc3339(),
                handling_pid: Some(42),
                connection_id: Some(0),
                process_key: Some("pid:42:01234567-89ab-4cde-8fab-0123456789ab".into()),
            },
        )
        .unwrap();
        let observed = read_projection(&dir, 10, 10, 42, now - chrono::Duration::hours(1), now);
        let _ = fs::remove_dir_all(dir);
        assert_eq!(observed.status, "available");
        assert!(observed.pending.is_empty());
    }

    #[test]
    fn partial_or_oversize_current_journal_is_incomplete() {
        for bytes in [b"{\"kind\":\"gap\"".to_vec(), vec![b'x'; MAX_LINE + 2]] {
            let dir = std::env::temp_dir().join(format!(
                "trace-invalid-boundary-{}",
                Utc::now().timestamp_nanos_opt().unwrap()
            ));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("codex-request-trace.jsonl"), bytes).unwrap();
            let now = Utc::now();
            let observed = read_projection(&dir, 10, 10, 42, now - chrono::Duration::hours(1), now);
            let _ = fs::remove_dir_all(dir);
            assert_eq!(observed.status, "partial");
            assert!(observed.gap);
        }
    }
    #[test]
    fn size_limit_original() {
        let dir = std::env::temp_dir().join(format!(
            "trace-size-original-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let now = Utc::now();
        write_test_large_trace(&dir, now, 4000);
        let projection =
            read_projection(&dir, 10, 10, 42, now - chrono::Duration::seconds(240), now);
        assert_eq!(projection.status, "available");
        assert!(!projection.gap);
        assert_eq!(projection.pending.len(), 1);
        assert_eq!(projection.pending[0].method, "getAuthStatus");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn retained_rows_above_eight_thousand_pairings_do_not_hit_an_arbitrary_cap() {
        let dir = std::env::temp_dir().join(format!(
            "trace-many-pairs-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let now = Utc::now();
        write_test_large_trace(&dir, now, 10_000);
        let projection =
            read_projection(&dir, 10, 10, 42, now - chrono::Duration::seconds(240), now);
        assert_eq!(projection.status, "available");
        assert_eq!(projection.pending.len(), 1);
        assert_eq!(projection.pending[0].method, "getAuthStatus");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn journal_snapshot_allows_append_and_detects_same_size_replacement() {
        let dir = std::env::temp_dir().join(format!(
            "trace-snapshot-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("codex-request-trace.jsonl");
        fs::write(&path, b"{}\n").unwrap();
        let (files, _, _) = open_journal_snapshot(&dir);
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{}\n")
            .unwrap();
        assert!(
            verify_journal_snapshot(&dir, &files),
            "growth beyond captured length belongs to the next observation"
        );
        let (files, _, _) = open_journal_snapshot(&dir);
        fs::write(&path, b"[]\n{}\n").unwrap();
        assert!(
            !verify_journal_snapshot(&dir, &files),
            "same-size replacement must invalidate captured content"
        );
        fs::write(&path, b"{}\n").unwrap();
        let (files, _, _) = open_journal_snapshot(&dir);
        fs::rename(&path, dir.join("codex-request-trace.jsonl.1")).unwrap();
        fs::write(&path, b"{}\n").unwrap();
        assert!(
            !verify_journal_snapshot(&dir, &files),
            "rotation adding a path must invalidate the snapshot"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn request_id_hash_and_uuid_validation() {
        let id = "getAuthStatus:01234567-89ab-4cde-8fab-0123456789ab";
        let parsed=parse_request(&format!("app-server request: getAuthStatus connection_id=ConnectionId(0) request_id=String(\"{id}\")")).unwrap();
        assert_eq!(parsed.0, "getAuthStatus");
        assert_eq!(parsed.2, Some(0));
        assert_ne!(digest(&parsed.1), id);
        assert!(valid_uuid("01234567-89ab-4cde-8fab-0123456789ab"));
        assert!(parse_request("app-server request: dangerous x request_id=SECRET").is_none());
        let thread=parse_request("app-server request: thread/list connection_id=ConnectionId(4) request_id=String(\"thread/list:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa\")").unwrap();
        assert_eq!(thread.1, "thread/list:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa");
        assert_eq!(thread.2, Some(4));
    }
    #[test]
    fn desktop_auth_alias_is_exact_and_method_scoped() {
        let uuid = "01234567-89ab-4cde-8fab-0123456789ab";
        assert_eq!(
            safe_request_key(&format!("desktop-auth:{uuid}"), "getAuthStatus"),
            safe_request_key(&format!("getAuthStatus:{uuid}"), "getAuthStatus")
        );
        assert!(safe_request_key(&format!("desktop-auth:{uuid}"), "getAuthStatus").is_some());
        for (id, method) in [
            (format!("desktop-auth:{uuid}"), "thread/read"),
            (format!("desktop-auth:{uuid}"), "dangerous"),
            (format!("arbitrary:{uuid}"), "getAuthStatus"),
            (format!("desktop-auth:extra:{uuid}"), "getAuthStatus"),
            ("desktop-auth:SECRET".into(), "getAuthStatus"),
        ] {
            assert!(safe_request_key(&id, method).is_none(), "{method}");
        }
    }
    #[test]
    fn desktop_auth_sqlite_pending_and_exact_response_close_without_process_action() {
        let dir = std::env::temp_dir().join(format!(
            "trace-desktop-auth-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let out = dir.join("out");
        fs::create_dir_all(&out).unwrap();
        let db = dir.join("logs_2.sqlite");
        let writer = Connection::open(&db).unwrap();
        writer.execute_batch("CREATE TABLE logs (id INTEGER PRIMARY KEY, ts INTEGER, ts_nanos INTEGER, level TEXT, target TEXT, feedback_log_body TEXT, process_uuid TEXT);").unwrap();
        let now = Utc::now();
        let received = now - chrono::Duration::seconds(100);
        let auth = "desktop-auth:01234567-89ab-4cde-8fab-0123456789ab";
        let other = "thread/read:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        for (row, method, id) in [(1, "getAuthStatus", auth), (2, "thread/read", other)] {
            writer.execute("INSERT INTO logs VALUES(?1,?2,?3,'TRACE','codex_app_server::message_processor',?4,'pid:42:01234567-89ab-4cde-8fab-0123456789ab')",
                rusqlite::params![row, received.timestamp(), received.timestamp_subsec_nanos(),
                    format!("app-server request: {method} connection_id=ConnectionId(0) request_id=String(\"{id}\") PRIVATE_PROMPT_SENTINEL")]).unwrap();
        }
        let before = fs::read(&db).unwrap();
        let mut cursor = Cursor {
            schema: 2,
            db_name: "logs_2.sqlite".into(),
            ..Cursor::default()
        };
        assert!(!scan_sqlite(&db, &out, &mut cursor).unwrap());
        let pending = read_projection(
            &out,
            10,
            10,
            42,
            received - chrono::Duration::seconds(10),
            now,
        );
        assert_eq!(pending.pending.len(), 2);
        assert!(!pending.gap);
        assert!(pending
            .pending
            .iter()
            .any(|r| r.method == "getAuthStatus" && r.age_seconds == 100));
        observe_desktop(&format!("{} info [AppServerConnection] response_routed hadPending=false method=getAuthStatus requestId={auth}", now.to_rfc3339()), "desktop-pid:10", &out).unwrap();
        let closed = read_projection(
            &out,
            10,
            10,
            42,
            received - chrono::Duration::seconds(10),
            now,
        );
        assert_eq!(closed.pending.len(), 1);
        assert_eq!(closed.pending[0].method, "thread/read");
        assert!(!closed.gap);
        let journal = fs::read_to_string(out.join("codex-request-trace.jsonl")).unwrap();
        assert!(!journal.contains(auth));
        assert!(!journal.contains("PRIVATE_PROMPT_SENTINEL"));
        assert_eq!(before, fs::read(&db).unwrap());
        drop(writer);
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn process_key_requires_exact_validated_identity() {
        assert_eq!(
            parse_process("pid:42:01234567-89ab-4cde-8fab-0123456789ab"),
            (
                Some(42),
                Some("pid:42:01234567-89ab-4cde-8fab-0123456789ab".into())
            )
        );
        assert_eq!(parse_process("pid:42:SECRET"), (Some(42), None));
    }
    #[test]
    fn operation_and_network_metadata_are_fixed_and_content_free() {
        let dir = std::env::temp_dir().join(format!(
            "trace-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        observe_desktop("2026-11-07T12:00:00.000Z error [x] Timed out waiting for MCP response to getAuthStatus SECRET_BODY", "g", &dir).unwrap();
        observe_desktop("2026-11-07T12:00:01.000Z info [chatgpt-account-lookup] completed accountsHttpStatus=0 failureType=accounts_request_failed token=SECRET", "g", &dir).unwrap();
        observe_desktop(
            "2026-11-07T12:00:02.000Z error [rmcp::service] MCP localhost EAI_AGAIN MCP_SECRET",
            "g",
            &dir,
        )
        .unwrap();
        let b = fs::read_to_string(dir.join("codex-request-trace.jsonl")).unwrap();
        assert!(b.contains("request_timeout"));
        assert!(b.contains("account_transport_failure"));
        assert!(!b.contains("SECRET"));
        assert!(!b.contains("MCP_SECRET"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn network_transport_access_and_operation_timeout_stay_separate() {
        let dir = std::env::temp_dir().join(format!(
            "trace-network-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        observe_desktop("2026-11-07T12:00:00.000Z info [chatgpt-account-lookup] accountsHttpStatus=401 failureType=accounts_request_failed", "desktop-pid:10", &dir).unwrap();
        observe_desktop("2026-11-07T12:00:01.000Z info [chatgpt-account-lookup] accountsHttpStatus=403 failureType=accounts_request_failed", "desktop-pid:10", &dir).unwrap();
        observe_desktop("2026-11-07T12:00:02.000Z info [chatgpt-account-lookup] accountsHttpStatus=0 failureType=accounts_request_failed", "desktop-pid:10", &dir).unwrap();
        observe_desktop("2026-11-07T12:00:03.000Z error [electron-message-handler] App server request timed out after dispatch method=plugin/list", "desktop-pid:10", &dir).unwrap();
        let body = fs::read_to_string(dir.join("codex-request-trace.jsonl")).unwrap();
        assert!(body.contains("unauthorized"));
        assert!(body.contains("access_denied"));
        assert!(body.contains("account_transport_failure"));
        assert!(body.contains("request_timeout"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn exact_late_response_closes_only_its_unique_current_request() {
        let dir = std::env::temp_dir().join(format!(
            "trace-match-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let now = Utc::now();
        let id = "getAuthStatus:01234567-89ab-4cde-8fab-0123456789ab";
        let key = safe_request_key(id, "getAuthStatus").unwrap();
        append(
            &dir,
            &JournalEvent::Request {
                source_id: "test:1".into(),
                method: "getAuthStatus".into(),
                request_key: key.clone(),
                received_at: (now - chrono::Duration::seconds(40)).to_rfc3339(),
                handling_pid: Some(42),
                connection_id: Some(0),
                process_key: Some("pid:42:01234567-89ab-4cde-8fab-0123456789ab".into()),
            },
        )
        .unwrap();
        append(
            &dir,
            &JournalEvent::Request {
                source_id: "test:2".into(),
                method: "plugin/list".into(),
                request_key: digest("plugin/list:99999999-89ab-4cde-8fab-0123456789ab"),
                received_at: (now - chrono::Duration::seconds(35)).to_rfc3339(),
                handling_pid: Some(42),
                connection_id: Some(0),
                process_key: Some("pid:42:01234567-89ab-4cde-8fab-0123456789ab".into()),
            },
        )
        .unwrap();
        append(
            &dir,
            &JournalEvent::Response {
                method: "getAuthStatus".into(),
                request_key: Some(key.clone()),
                occurred_at: now.to_rfc3339(),
                generation: "desktop-pid:10".into(),
            },
        )
        .unwrap();
        append(
            &dir,
            &JournalEvent::Response {
                method: "getAuthStatus".into(),
                request_key: Some(key),
                occurred_at: now.to_rfc3339(),
                generation: "desktop-pid:10".into(),
            },
        )
        .unwrap();
        let p = read_projection(&dir, 10, 10, 42, now - chrono::Duration::seconds(60), now);
        assert_eq!(p.pending.len(), 1);
        assert_eq!(p.pending[0].method, "plugin/list");
        assert!(!p.gap);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn response_after_desktop_callback_expired_closes_exact_server_wait() {
        let dir = std::env::temp_dir().join(format!(
            "trace-expired-callback-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let now = Utc::now();
        let id = "getAuthStatus:01234567-89ab-4cde-8fab-0123456789ab";
        append(
            &dir,
            &JournalEvent::Request {
                source_id: "test:expired-callback".into(),
                method: "getAuthStatus".into(),
                request_key: safe_request_key(id, "getAuthStatus").unwrap(),
                received_at: (now - chrono::Duration::seconds(95)).to_rfc3339(),
                handling_pid: Some(42),
                connection_id: Some(0),
                process_key: Some("pid:42:01234567-89ab-4cde-8fab-0123456789ab".into()),
            },
        )
        .unwrap();
        observe_desktop(&format!("{} info [AppServerConnection] response_routed hadPending=false method=getAuthStatus requestId={id} errorCode=null", now.to_rfc3339()), "desktop-pid:10", &dir).unwrap();
        let projection =
            read_projection(&dir, 10, 10, 42, now - chrono::Duration::seconds(120), now);
        assert!(projection.pending.is_empty(), "A late exact server response must close its saved wait after the Desktop callback expires");
        assert!(!projection.gap);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn ambiguous_duplicate_key_is_not_closed_by_one_response() {
        let dir = std::env::temp_dir().join(format!(
            "trace-collision-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let now = Utc::now();
        let key = digest("getAuthStatus:01234567-89ab-4cde-8fab-0123456789ab");
        for source_id in ["collision:1", "collision:2"] {
            append(
                &dir,
                &JournalEvent::Request {
                    source_id: source_id.into(),
                    method: "getAuthStatus".into(),
                    request_key: key.clone(),
                    received_at: (now - chrono::Duration::seconds(40)).to_rfc3339(),
                    handling_pid: Some(42),
                    connection_id: Some(0),
                    process_key: Some("pid:42:01234567-89ab-4cde-8fab-0123456789ab".into()),
                },
            )
            .unwrap();
        }
        append(
            &dir,
            &JournalEvent::Response {
                method: "getAuthStatus".into(),
                request_key: Some(key),
                occurred_at: now.to_rfc3339(),
                generation: "desktop-pid:10".into(),
            },
        )
        .unwrap();
        let p = read_projection(&dir, 10, 10, 42, now - chrono::Duration::seconds(60), now);
        assert_eq!(p.pending.len(), 2);
        assert!(p.gap);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn stale_generation_and_pid_reuse_are_filtered_by_birth() {
        let dir = std::env::temp_dir().join(format!(
            "trace-generation-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let now = Utc::now();
        append(
            &dir,
            &JournalEvent::Request {
                source_id: "old:1".into(),
                method: "getAuthStatus".into(),
                request_key: digest("old"),
                received_at: (now - chrono::Duration::seconds(90)).to_rfc3339(),
                handling_pid: Some(42),
                connection_id: Some(0),
                process_key: None,
            },
        )
        .unwrap();
        append(
            &dir,
            &JournalEvent::Response {
                method: "getAuthStatus".into(),
                request_key: Some(digest("new")),
                occurred_at: now.to_rfc3339(),
                generation: "desktop-pid:9".into(),
            },
        )
        .unwrap();
        let p = read_projection(&dir, 10, 10, 42, now - chrono::Duration::seconds(30), now);
        assert!(p.pending.is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn sqlite_and_desktop_files_flow_to_journal_without_source_mutation() {
        let dir = std::env::temp_dir().join(format!(
            "trace-files-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let codex = dir.join("codex");
        let desktop = dir.join("desktop");
        let out = dir.join("out");
        fs::create_dir_all(&codex).unwrap();
        fs::create_dir_all(&desktop).unwrap();
        fs::create_dir_all(&out).unwrap();
        let db = codex.join("logs_2.sqlite");
        let c = Connection::open(&db).unwrap();
        c.execute_batch("CREATE TABLE logs (id INTEGER PRIMARY KEY, ts INTEGER, ts_nanos INTEGER, level TEXT, target TEXT, feedback_log_body TEXT, process_uuid TEXT);").unwrap();
        let now = Utc::now();
        let id = "getAuthStatus:01234567-89ab-4cde-8fab-0123456789ab";
        c.execute("INSERT INTO logs VALUES(1,?1,0,'TRACE','codex_app_server::message_processor',?2,'pid:42:01234567-89ab-4cde-8fab-0123456789ab')",rusqlite::params![now.timestamp(),format!("app-server request: getAuthStatus connection_id=ConnectionId(0) request_id=String(\"{id}\")")]).unwrap();
        let source_before = fs::read(&db).unwrap();
        let mut cursor = Cursor {
            schema: 1,
            observed_after: None,
            db_name: "logs_2.sqlite".into(),
            last_id: 0,
            desktop: HashMap::new(),
            desktop_after: None,
        };
        scan_sqlite(&db, &out, &mut cursor).unwrap();
        let filename = desktop
            .join("codex-desktop-aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa-10-t0-i1-120000-0.log");
        let key = safe_request_key(id, "getAuthStatus").unwrap();
        fs::write(&filename,format!("2026-11-07T12:00:00.000Z info [AppServerConnection] response_routed hadPending=true method=getAuthStatus requestId={id} errorCode=null\n")).unwrap();
        scan_desktop(&desktop, &out, &mut cursor).unwrap();
        let journal = fs::read_to_string(out.join("codex-request-trace.jsonl")).unwrap();
        assert!(journal.contains(&key));
        assert!(!journal.contains(id));
        assert_eq!(source_before, fs::read(&db).unwrap());
        let _ = fs::remove_dir_all(dir);
    }
    #[test]
    fn malformed_projection_is_partial_and_bounded() {
        let dir = std::env::temp_dir().join(format!(
            "trace-read-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("codex-request-trace.jsonl"), b"{bad}\n").unwrap();
        let p = read_projection(&dir, 1, 1, 2, Utc::now(), Utc::now());
        assert!(p.gap);
        assert_eq!(p.status, "partial");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn actual_desktop_filename_is_selected_and_access_log_is_excluded() {
        let dir = std::env::temp_dir().join(format!(
            "trace-tree-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let logs = dir.join("2026").join("11").join("07");
        fs::create_dir_all(&logs).unwrap();
        let tech = logs
            .join("codex-desktop-aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa-45068-t0-i1-000008-3.log");
        let access = logs.join("access.log");
        fs::write(&tech, b"technical").unwrap();
        fs::write(&access, b"access").unwrap();
        assert_eq!(desktop_pid(&tech), Some(45068));
        assert!(is_technical_log(&tech, &dir));
        assert!(!is_technical_log(&access, &dir));
        assert_eq!(technical_files(&dir), vec![tech]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn raw_partial_tail_is_not_persisted_and_cursor_rewinds() {
        let dir = std::env::temp_dir().join(format!(
            "trace-cursor-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let mut c = Cursor {
            schema: 1,
            observed_after: None,
            db_name: String::new(),
            last_id: 0,
            desktop: HashMap::from([(
                "log".into(),
                DesktopCursor {
                    offset: 12,
                    generation: "desktop-pid:10".into(),
                    signature: String::new(),
                    file_identity: None,
                    partial: b"SECRET".to_vec(),
                },
            )]),
            desktop_after: None,
        };
        save_cursor(&dir, &c).unwrap();
        let persisted = fs::read_to_string(cursor_path(&dir)).unwrap();
        assert!(!persisted.contains("SECRET"));
        let loaded = load_cursor(&dir).unwrap();
        assert_eq!(loaded.desktop["log"].offset, 6);
        assert!(loaded.desktop["log"].partial.is_empty());
        c.desktop.clear();
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn sqlite_cursor_does_not_advance_when_journal_append_fails() {
        let dir = std::env::temp_dir().join(format!(
            "trace-write-fail-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let codex = dir.join("codex");
        fs::create_dir_all(&codex).unwrap();
        let db = codex.join("logs_1.sqlite");
        let c = Connection::open(&db).unwrap();
        c.execute_batch("CREATE TABLE logs (id INTEGER PRIMARY KEY, ts INTEGER, ts_nanos INTEGER, level TEXT, target TEXT, feedback_log_body TEXT, process_uuid TEXT);").unwrap();
        c.execute("INSERT INTO logs VALUES(1,1,0,'TRACE','codex_app_server::message_processor',?1,'pid:42:01234567-89ab-4cde-8fab-0123456789ab')",["app-server request: getAuthStatus connection_id=ConnectionId(0) request_id=String(\"getAuthStatus:01234567-89ab-4cde-8fab-0123456789ab\")"]).unwrap();
        let bad_out = dir.join("not-a-directory");
        fs::write(&bad_out, b"x").unwrap();
        let mut state = Cursor {
            schema: 1,
            observed_after: None,
            db_name: "logs_1.sqlite".into(),
            last_id: 0,
            desktop: HashMap::new(),
            desktop_after: None,
        };
        assert!(scan_sqlite(&db, &bad_out, &mut state).is_err());
        assert_eq!(state.last_id, 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn watcher_captures_real_sqlite_and_nested_desktop_events_then_drops() {
        let dir = std::env::temp_dir().join(format!(
            "trace-watcher-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let codex = dir.join("codex");
        let logs = dir.join("Logs");
        let nested = logs.join("2026").join("11").join("07");
        let out = dir.join("diagnostics");
        fs::create_dir_all(&codex).unwrap();
        fs::create_dir_all(&nested).unwrap();
        let db = codex.join("logs_2.sqlite");
        // Keep one WAL writer open while the watcher takes read-only snapshots.
        let writer = Connection::open(&db).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        writer.execute_batch("CREATE TABLE logs (id INTEGER PRIMARY KEY, ts INTEGER, ts_nanos INTEGER, level TEXT, target TEXT, feedback_log_body TEXT, process_uuid TEXT);").unwrap();
        let handle = RequestTraceHandle::spawn(&codex, &logs, &out)
            .expect("watcher should start after lock and registrations");
        let now = Utc::now();
        let id = "getAuthStatus:01234567-89ab-4cde-8fab-0123456789ab";
        writer.execute("INSERT INTO logs VALUES(1,?1,?2,'TRACE','codex_app_server::message_processor',?3,'pid:42:01234567-89ab-4cde-8fab-0123456789ab')",rusqlite::params![now.timestamp(),now.timestamp_subsec_nanos(),format!("app-server request: getAuthStatus connection_id=ConnectionId(0) request_id=String(\"{id}\")")]).unwrap();
        let desktop =
            nested.join("codex-desktop-aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa-10-t0-i1-000008-3.log");
        fs::write(&desktop,format!("{} info [AppServerConnection] response_routed hadPending=true method=getAuthStatus requestId={id} errorCode=null\n",(now+chrono::Duration::seconds(1)).to_rfc3339())).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let journal = out.join("codex-request-trace.jsonl");
        while std::time::Instant::now() < deadline
            && !fs::read_to_string(&journal).is_ok_and(|s| {
                s.ends_with('\n')
                    && s.contains("\"kind\":\"request\"")
                    && s.contains("\"kind\":\"response\"")
            })
        {
            thread::sleep(Duration::from_millis(20));
        }
        let bytes_before = fs::read(&db).unwrap();
        let projection = read_projection(
            &out,
            10,
            10,
            42,
            now - chrono::Duration::seconds(60),
            now + chrono::Duration::seconds(2),
        );
        let journal_text = fs::read_to_string(&journal).unwrap();
        assert!(journal_text.contains("\"kind\":\"request\""));
        assert!(journal_text.contains("\"kind\":\"response\""));
        assert!(projection.pending.is_empty());
        assert!(!projection.gap, "unexpected gap in fixture: {journal_text}");
        assert_eq!(bytes_before, fs::read(&db).unwrap());
        thread::sleep(Duration::from_millis(200));
        let quiet = fs::read_to_string(&journal).unwrap();
        thread::sleep(Duration::from_millis(200));
        assert_eq!(quiet, fs::read_to_string(&journal).unwrap());
        let start = std::time::Instant::now();
        drop(handle);
        assert!(start.elapsed() < Duration::from_secs(1));
        drop(writer);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn response_in_rotated_log_while_monitor_closed_reconciles_on_restart() {
        let dir = std::env::temp_dir().join(format!(
            "trace-restart-response-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let codex = dir.join("codex");
        let logs = dir.join("Logs");
        let out = dir.join("diagnostics");
        fs::create_dir_all(&codex).unwrap();
        fs::create_dir_all(&logs).unwrap();
        let db = codex.join("logs_2.sqlite");
        let writer = Connection::open(&db).unwrap();
        writer.execute_batch("CREATE TABLE logs (id INTEGER PRIMARY KEY, ts INTEGER, ts_nanos INTEGER, level TEXT, target TEXT, feedback_log_body TEXT, process_uuid TEXT);").unwrap();
        let handle = RequestTraceHandle::spawn(&codex, &logs, &out).unwrap();
        let now = Utc::now();
        let id = "getAuthStatus:01234567-89ab-4cde-8fab-0123456789ab";
        writer.execute("INSERT INTO logs VALUES(1,?1,?2,'TRACE','codex_app_server::message_processor',?3,'pid:42:01234567-89ab-4cde-8fab-0123456789ab')",rusqlite::params![now.timestamp(),now.timestamp_subsec_nanos(),format!("app-server request: getAuthStatus connection_id=ConnectionId(0) request_id=String(\"{id}\")")]).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while read_projection(
            &out,
            10,
            10,
            42,
            now - chrono::Duration::seconds(60),
            Utc::now(),
        )
        .pending
        .is_empty()
        {
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(20));
        }
        drop(handle);
        let desktop =
            logs.join("codex-desktop-aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa-10-t0-i1-000008-4.log");
        fs::write(&desktop,format!("{} info [AppServerConnection] response_routed hadPending=true method=getAuthStatus requestId={id}\n",Utc::now().to_rfc3339())).unwrap();
        let restarted = RequestTraceHandle::spawn(&codex, &logs, &out).unwrap();
        let projection = read_projection(
            &out,
            10,
            10,
            42,
            now - chrono::Duration::seconds(60),
            Utc::now(),
        );
        assert!(
            projection.pending.is_empty(),
            "closed-window response must close its saved request"
        );
        drop(restarted);
        drop(writer);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn delayed_sqlite_flush_before_fresh_baseline_cannot_create_a_false_wait() {
        let dir = std::env::temp_dir().join(format!(
            "trace-delayed-flush-{}",
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let codex = dir.join("codex");
        let logs = dir.join("Logs");
        let out = dir.join("diagnostics");
        fs::create_dir_all(&codex).unwrap();
        fs::create_dir_all(&logs).unwrap();
        let db = codex.join("logs_2.sqlite");
        let writer = Connection::open(&db).unwrap();
        // A concurrent trace reader must not see an unrelated rollback-journal
        // lock gap while the fixture commits the delayed rows on Windows.
        writer.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        writer.execute_batch("CREATE TABLE logs (id INTEGER PRIMARY KEY, ts INTEGER, ts_nanos INTEGER, level TEXT, target TEXT, feedback_log_body TEXT, process_uuid TEXT);").unwrap();
        let old = Utc::now() - chrono::Duration::seconds(5);
        let old_id = "getAuthStatus:01234567-89ab-4cde-8fab-0123456789ab";
        let new_id = "plugin/list:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let desktop =
            logs.join("codex-desktop-aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa-10-t0-i1-000008-3.log");
        fs::write(&desktop,format!("{} info [AppServerConnection] response_routed hadPending=true method=getAuthStatus requestId={old_id}\n",old.to_rfc3339())).unwrap();
        let handle = RequestTraceHandle::spawn(&codex, &logs, &out).unwrap();
        let current = Utc::now();
        for (row, at, method, id) in [
            (1, old, "getAuthStatus", old_id),
            (2, current, "plugin/list", new_id),
        ] {
            writer.execute("INSERT INTO logs VALUES(?1,?2,?3,'TRACE','codex_app_server::message_processor',?4,'pid:42:01234567-89ab-4cde-8fab-0123456789ab')",rusqlite::params![row,at.timestamp(),at.timestamp_subsec_nanos(),format!("app-server request: {method} connection_id=ConnectionId(0) request_id=String(\"{id}\")")]).unwrap();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let projection = read_projection(
                &out,
                10,
                10,
                42,
                old - chrono::Duration::seconds(30),
                Utc::now(),
            );
            if !projection.pending.is_empty() {
                assert_eq!(projection.pending.len(), 1);
                assert_eq!(projection.pending[0].method, "plugin/list");
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "current request was never captured"
            );
            thread::sleep(Duration::from_millis(20));
        }
        let cursor = load_cursor(&out).unwrap();
        assert!(cursor.observed_after.is_some());
        // The following records are injected by the fixture itself. Join the
        // real writer before using this second writer, as production admits a
        // single journal writer. Otherwise JSON field writes can interleave.
        drop(handle);
        append(
            &out,
            &JournalEvent::Response {
                method: "getAuthStatus".into(),
                request_key: Some(safe_request_key(old_id, "getAuthStatus").unwrap()),
                occurred_at: old.to_rfc3339(),
                generation: "desktop-pid:10".into(),
            },
        )
        .unwrap();
        append(
            &out,
            &JournalEvent::Gap {
                occurred_at: old.to_rfc3339(),
            },
        )
        .unwrap();
        assert!(
            !read_projection(
                &out,
                10,
                10,
                42,
                old - chrono::Duration::seconds(30),
                Utc::now()
            )
            .gap
        );
        let journal = fs::read_to_string(out.join("codex-request-trace.jsonl")).unwrap();
        assert_eq!(
            journal
                .matches(&safe_request_key(old_id, "getAuthStatus").unwrap())
                .count(),
            1
        );
        drop(writer);
        let _ = fs::remove_dir_all(dir);
    }
}
