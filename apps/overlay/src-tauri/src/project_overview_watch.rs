use notify::event::{CreateKind, ModifyKind};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::Serialize;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use tauri::{App, AppHandle, Emitter, Manager, State};

const INVALIDATED: &str = "petcrew-project-overview-invalidated";
const WATCH_STATUS: &str = "petcrew-project-overview-watch-status";
const COALESCE: Duration = Duration::from_millis(120);

#[derive(Clone, Copy, Serialize)]
struct Invalidation {
    version: u32,
    generation: u64,
}

#[derive(Clone, Copy, Serialize)]
struct WatchStatus {
    available: bool,
}

pub(crate) struct WatcherState(Mutex<Option<OverviewWatcher>>);

struct OverviewWatcher {
    stop: Arc<AtomicBool>,
    available: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for OverviewWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn nearest_existing_directory(path: &Path) -> Option<PathBuf> {
    let mut current = path.to_path_buf();
    loop {
        if current.is_dir() {
            return Some(current);
        }
        if !current.pop() {
            return None;
        }
    }
}

fn register_paths(
    watcher: &mut RecommendedWatcher,
    targets: &[PathBuf],
    watched: &mut HashSet<PathBuf>,
) -> notify::Result<()> {
    for target in targets {
        for candidate in [
            target.clone(),
            target.parent().unwrap_or(target).to_path_buf(),
        ] {
            if !crate::project_overview::root_has_no_reparse_components(&candidate) {
                return Err(notify::Error::generic("unsafe_watch_path"));
            }
            let Some(directory) = nearest_existing_directory(&candidate) else {
                continue;
            };
            if !crate::project_overview::root_has_no_reparse_components(&directory) {
                return Err(notify::Error::generic("unsafe_watch_path"));
            }
            if watched.insert(directory.clone()) {
                watcher.watch(&directory, RecursiveMode::NonRecursive)?;
            }
        }
    }
    Ok(())
}

fn relevant(event: &Event, targets: &[PathBuf]) -> bool {
    if matches!(event.kind, EventKind::Access(_)) {
        return false;
    }
    let directory_change = matches!(
        event.kind,
        EventKind::Create(CreateKind::Any | CreateKind::Folder)
            | EventKind::Modify(ModifyKind::Name(_))
    );
    event.paths.iter().any(|path| {
        targets.iter().enumerate().any(|(index, target)| {
            if directory_change && target.starts_with(path) {
                return true;
            }
            if path == target || path.starts_with(target) {
                let relative = path.strip_prefix(target).unwrap_or(Path::new(""));
                return relative.as_os_str().is_empty()
                    || (relative.components().count() == 1 && relevant_filename(relative, index));
            }
            target.parent() == path.parent() && path.file_name() == target.file_name()
        })
    })
}

fn relevant_filename(path: &Path, target_index: usize) -> bool {
    match (
        target_index,
        path.extension().and_then(|value| value.to_str()),
    ) {
        (0 | 1, Some("md")) => true,
        (2 | 3, Some("json")) => path
            .file_stem()
            .and_then(|value| value.to_str())
            .is_some_and(|stem| {
                stem.len() == 64 && stem.bytes().all(|byte| byte.is_ascii_hexdigit())
            }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{ModifyKind, RenameMode};
    use std::fs;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    #[cfg(windows)]
    fn create_junction(link: &Path, target: &Path) -> bool {
        let quote = |path: &Path| format!("'{}'", path.to_string_lossy().replace('\'', "''"));
        let command = format!(
            "New-Item -ItemType Junction -Path {} -Target {} | Out-Null",
            quote(link),
            quote(target)
        );
        std::process::Command::new("powershell.exe")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &command,
            ])
            .status()
            .is_ok_and(|status| status.success())
    }

    #[test]
    fn filters_fixed_card_and_journal_filenames_and_directory_replacements() {
        let root = PathBuf::from("C:/Profiles/test/Documents/Obsidian/_control");
        let journal =
            PathBuf::from("C:/Profiles/test/AppData/Local/opencode-bridge/relay/return-journal");
        let recovery = PathBuf::from(
            "C:/Profiles/test/AppData/Local/app.petcrew.overlay/coordinator-recoveries",
        );
        let targets = vec![
            root.join("projects"),
            root.join("tasks"),
            journal.clone(),
            recovery.clone(),
        ];
        let card = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(root.join("projects/card.md"));
        let unrelated = Event::new(EventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(root.join("projects/other.txt"));
        let access = Event::new(EventKind::Access(notify::event::AccessKind::Read))
            .add_path(root.join("tasks/task.md"));
        let replacement = Event::new(EventKind::Create(notify::event::CreateKind::Folder))
            .add_path(root.join("projects"));
        let journal_write = Event::new(EventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(journal.join(format!("{}.json", "a".repeat(64))));
        let unrelated_journal = Event::new(EventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(journal.join("receipt.json"));
        assert!(relevant(&card, &targets));
        assert!(!relevant(&unrelated, &targets));
        assert!(!relevant(&access, &targets));
        assert!(relevant(&replacement, &targets));
        assert!(relevant(&journal_write, &targets));
        assert!(!relevant(&unrelated_journal, &targets));
        let recovery_write = Event::new(EventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(recovery.join(format!("{}.json", "b".repeat(64))));
        let unrelated_recovery = Event::new(EventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(recovery.join("receipt.tmp"));
        assert!(relevant(&recovery_write, &targets));
        assert!(!relevant(&unrelated_recovery, &targets));
    }

    #[test]
    fn real_file_write_and_atomic_directory_replacement_invalidate_and_shutdown() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("petcrew-overview-watch-{unique}"));
        let projects = root.join("projects");
        let tasks = root.join("tasks");
        let journal = root.join("return-journal");
        let recovery = root.join("coordinator-recoveries");
        fs::create_dir_all(&projects).unwrap();
        fs::create_dir_all(&tasks).unwrap();
        fs::create_dir_all(&journal).unwrap();
        fs::create_dir_all(&recovery).unwrap();
        let targets = vec![projects.clone(), tasks, journal, recovery.clone()];
        let (notify_tx, notify_rx) = mpsc::sync_channel(1);
        let callback_targets = targets.clone();
        let callback_failed = Arc::new(AtomicBool::new(false));
        let callback_failure = callback_failed.clone();
        let mut os_watcher = notify::recommended_watcher(move |event| match event {
            Ok(event) if relevant(&event, &callback_targets) => {
                let _ = notify_tx.try_send(Ok(event));
            }
            Ok(_) => {}
            Err(_) => callback_failure.store(true, Ordering::Release),
        })
        .unwrap();
        let mut watched = HashSet::new();
        register_paths(&mut os_watcher, &targets, &mut watched).unwrap();
        let (invalidated_tx, invalidated_rx) = mpsc::channel();
        let watcher = spawn_worker(
            os_watcher,
            notify_rx,
            targets,
            watched,
            callback_failed,
            move |event| {
                let _ = invalidated_tx.send(event);
            },
            || {},
        )
        .unwrap();

        fs::write(projects.join("new.md.tmp"), "candidate").unwrap();
        fs::rename(projects.join("new.md.tmp"), projects.join("new.md")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let first = loop {
            if let Ok(event) = invalidated_rx.recv_timeout(Duration::from_millis(50)) {
                break event;
            }
            assert!(
                Instant::now() < deadline,
                "file write did not invalidate the overview"
            );
        };
        assert_eq!(first.version, 1);
        std::thread::sleep(COALESCE + Duration::from_millis(50));
        assert!(
            invalidated_rx.try_recv().is_err(),
            "write burst was emitted more than once"
        );

        fs::rename(&projects, root.join("projects-old")).unwrap();
        let replacement = root.join("projects-new");
        fs::create_dir(&replacement).unwrap();
        fs::write(replacement.join("replacement.md"), "replacement").unwrap();
        fs::rename(&replacement, &projects).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let second = loop {
            if let Ok(event) = invalidated_rx.recv_timeout(Duration::from_millis(50)) {
                break event;
            }
            assert!(
                Instant::now() < deadline,
                "atomic directory replacement did not invalidate the overview"
            );
        };
        assert!(second.generation > first.generation);

        std::thread::sleep(COALESCE + Duration::from_millis(50));
        fs::write(
            projects.join("after-replacement.md"),
            "new watcher attached",
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let third = loop {
            if let Ok(event) = invalidated_rx.recv_timeout(Duration::from_millis(50)) {
                break event;
            }
            assert!(
                Instant::now() < deadline,
                "replacement directory was not rewatched"
            );
        };
        assert!(third.generation > second.generation);

        // Separate this write from late directory-replacement notifications.
        let settle_deadline = Instant::now() + Duration::from_secs(5);
        let mut previous_generation = third.generation;
        while let Ok(event) = invalidated_rx.recv_timeout(Duration::from_millis(300)) {
            previous_generation = event.generation;
            assert!(Instant::now() < settle_deadline, "watcher did not settle");
        }
        fs::write(recovery.join(format!("{}.json", "b".repeat(64))), "{}").unwrap();
        let fourth = invalidated_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("recovery receipt write did not invalidate the overview");
        assert!(fourth.generation > previous_generation);

        let shutdown = Instant::now();
        drop(watcher);
        assert!(shutdown.elapsed() < Duration::from_secs(1));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn finds_deeply_missing_source_directories_from_parent_watch() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("petcrew-overview-missing-{unique}"));
        fs::create_dir_all(&root).unwrap();
        let project_dir = root.join("Obsidian/_control/projects");
        let tasks = root.join("tasks");
        let journal = root.join("return-journal");
        fs::create_dir_all(&tasks).unwrap();
        fs::create_dir_all(&journal).unwrap();
        let targets = vec![project_dir.clone(), tasks, journal];
        let (notify_tx, notify_rx) = mpsc::sync_channel(1);
        let callback_targets = targets.clone();
        let callback_failed = Arc::new(AtomicBool::new(false));
        let callback_failure = callback_failed.clone();
        let mut os_watcher = notify::recommended_watcher(move |event| match event {
            Ok(event) if relevant(&event, &callback_targets) => {
                let _ = notify_tx.try_send(Ok(event));
            }
            Ok(_) => {}
            Err(_) => callback_failure.store(true, Ordering::Release),
        })
        .unwrap();
        let mut watched = HashSet::new();
        register_paths(&mut os_watcher, &targets, &mut watched).unwrap();
        let (invalidated_tx, invalidated_rx) = mpsc::channel();
        let watcher = spawn_worker(
            os_watcher,
            notify_rx,
            targets,
            watched,
            callback_failed,
            move |event| {
                let _ = invalidated_tx.send(event);
            },
            || {},
        )
        .unwrap();

        fs::create_dir_all(&project_dir).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let created = loop {
            if let Ok(event) = invalidated_rx.recv_timeout(Duration::from_millis(50)) {
                break event;
            }
            assert!(
                Instant::now() < deadline,
                "creation under the watched ancestor was missed"
            );
        };
        fs::write(
            project_dir.join("new.md"),
            "created after directory registration",
        )
        .unwrap();
        let next = loop {
            if let Ok(event) = invalidated_rx.recv_timeout(Duration::from_millis(50)) {
                break event;
            }
            assert!(
                Instant::now() < deadline,
                "new source directory was not registered"
            );
        };
        assert!(next.generation > created.generation);
        drop(watcher);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn notify_error_reports_degraded_manual_refresh_state() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("petcrew-overview-degraded-{unique}"));
        fs::create_dir_all(&root).unwrap();
        let targets = vec![
            root.join("projects"),
            root.join("tasks"),
            root.join("journal"),
        ];
        fs::create_dir_all(&targets[0]).unwrap();
        fs::create_dir_all(&targets[1]).unwrap();
        fs::create_dir_all(&targets[2]).unwrap();
        let (sender, receiver) = mpsc::sync_channel(1);
        let mut os_watcher = notify::recommended_watcher(|_| {}).unwrap();
        let mut watched = HashSet::new();
        register_paths(&mut os_watcher, &targets, &mut watched).unwrap();
        let callback_failed = Arc::new(AtomicBool::new(true));
        let (degraded_tx, degraded_rx) = mpsc::channel();
        let watcher = spawn_worker(
            os_watcher,
            receiver,
            targets,
            watched,
            callback_failed,
            |_| {},
            move || {
                let _ = degraded_tx.send(());
            },
        )
        .unwrap();
        let _ = sender;
        degraded_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("degraded status was not surfaced");
        assert!(!watcher.available.load(Ordering::Acquire));
        drop(watcher);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn reparse_swap_degrades_watcher_and_emits_no_outside_invalidation() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("petcrew-overview-junction-{unique}"));
        let source = root.join("source");
        let outside_projects = root.join("outside/projects");
        let projects = source.join("projects");
        fs::create_dir_all(&projects).unwrap();
        fs::create_dir_all(source.join("tasks")).unwrap();
        fs::create_dir_all(source.join("return-journal")).unwrap();
        fs::create_dir_all(&outside_projects).unwrap();
        let targets = vec![
            projects.clone(),
            source.join("tasks"),
            source.join("return-journal"),
        ];
        let (event_tx, event_rx) = mpsc::sync_channel(1);
        let callback_targets = targets.clone();
        let callback_failed = Arc::new(AtomicBool::new(false));
        let callback_failure = callback_failed.clone();
        let mut os_watcher = notify::recommended_watcher(move |event| match event {
            Ok(event) if relevant(&event, &callback_targets) => {
                let _ = event_tx.try_send(Ok(event));
            }
            Ok(_) => {}
            Err(_) => callback_failure.store(true, Ordering::Release),
        })
        .unwrap();
        let mut watched = HashSet::new();
        register_paths(&mut os_watcher, &targets, &mut watched).unwrap();
        let (invalidated_tx, invalidated_rx) = mpsc::channel();
        let (degraded_tx, degraded_rx) = mpsc::channel();
        let watcher = spawn_worker(
            os_watcher,
            event_rx,
            targets,
            watched,
            callback_failed,
            move |event| {
                let _ = invalidated_tx.send(event);
            },
            move || {
                let _ = degraded_tx.send(());
            },
        )
        .unwrap();

        fs::remove_dir(&projects).unwrap();
        assert!(
            create_junction(&projects, &outside_projects),
            "could not create a temporary directory junction"
        );
        degraded_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reparse swap did not degrade the watcher");
        assert!(!watcher.available.load(Ordering::Acquire));
        while invalidated_rx.try_recv().is_ok() {}
        fs::write(outside_projects.join("outside.md"), "outside change").unwrap();
        std::thread::sleep(Duration::from_millis(250));
        assert!(
            invalidated_rx.try_recv().is_err(),
            "reparse target produced an overview invalidation"
        );

        drop(watcher);
        fs::remove_dir(&projects).unwrap();
        fs::remove_dir_all(root).unwrap();
    }
}

fn spawn_worker<F>(
    watcher: RecommendedWatcher,
    receiver: mpsc::Receiver<notify::Result<Event>>,
    targets: Vec<PathBuf>,
    mut watched: HashSet<PathBuf>,
    callback_failed: Arc<AtomicBool>,
    mut on_invalidation: F,
    mut on_degraded: impl FnMut() + Send + 'static,
) -> Result<OverviewWatcher, String>
where
    F: FnMut(Invalidation) + Send + 'static,
{
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = stop.clone();
    let available = Arc::new(AtomicBool::new(true));
    let worker_available = available.clone();
    let worker_callback_failed = callback_failed;
    let worker = thread::Builder::new()
        .name("petcrew-project-overview-watch".into())
        .spawn(move || {
            let mut watcher = watcher;
            let mut generation = 0u64;
            while !worker_stop.load(Ordering::Acquire) {
                if worker_callback_failed.load(Ordering::Acquire) {
                    worker_available.store(false, Ordering::Release);
                    on_degraded();
                    break;
                }
                let event = match receiver.recv_timeout(Duration::from_millis(250)) {
                    Ok(Ok(event)) => event,
                    Ok(Err(_)) => {
                        worker_available.store(false, Ordering::Release);
                        on_degraded();
                        break;
                    }
                    Err(_) => continue,
                };
                let changed = relevant(&event, &targets);
                if changed {
                    let deadline = std::time::Instant::now() + COALESCE;
                    while std::time::Instant::now() < deadline {
                        if let Ok(Ok(next)) = receiver.recv_timeout(Duration::from_millis(20)) {
                            if relevant(&next, &targets) {
                                continue;
                            }
                        }
                        break;
                    }
                    for target in &targets {
                        if watched.remove(target) {
                            let _ = watcher.unwatch(target);
                        }
                    }
                    if register_paths(&mut watcher, &targets, &mut watched).is_err() {
                        worker_available.store(false, Ordering::Release);
                        on_degraded();
                        break;
                    }
                    generation = generation.saturating_add(1);
                    on_invalidation(Invalidation {
                        version: 1,
                        generation,
                    });
                }
            }
        })
        .map_err(|error| error.to_string())?;
    Ok(OverviewWatcher {
        stop,
        available,
        worker: Some(worker),
    })
}

fn start(app: AppHandle, targets: Vec<PathBuf>) -> Result<OverviewWatcher, String> {
    let (sender, receiver) = mpsc::sync_channel::<notify::Result<Event>>(1);
    let callback_targets = targets.clone();
    let callback_failed = Arc::new(AtomicBool::new(false));
    let callback_failure = callback_failed.clone();
    let mut watcher = notify::recommended_watcher(move |event| match event {
        Ok(event) if relevant(&event, &callback_targets) => {
            let _ = sender.try_send(Ok(event));
        }
        Ok(_) => {}
        Err(_) => callback_failure.store(true, Ordering::Release),
    })
    .map_err(|error| error.to_string())?;
    let mut watched = HashSet::new();
    register_paths(&mut watcher, &targets, &mut watched).map_err(|error| error.to_string())?;
    if watched.is_empty() {
        return Err("no_existing_watch_parent".into());
    }
    let degraded_handle = app.clone();
    spawn_worker(
        watcher,
        receiver,
        targets,
        watched,
        callback_failed,
        move |event| {
            let _ = app.emit(INVALIDATED, event);
        },
        move || {
            let _ = degraded_handle.emit(WATCH_STATUS, WatchStatus { available: false });
        },
    )
}

pub fn setup(app: &mut App) {
    let handle = app.handle().clone();
    let result =
        crate::project_overview::watch_paths().and_then(|paths| start(handle.clone(), paths));
    let available = result.is_ok();
    let watcher = result.ok();
    app.manage(WatcherState(Mutex::new(watcher)));
    let _ = handle.emit(WATCH_STATUS, WatchStatus { available });
}

pub fn cleanup(app: &AppHandle) {
    if let Some(state) = app.try_state::<WatcherState>() {
        if let Ok(mut watcher) = state.0.lock() {
            drop(watcher.take());
        }
    }
}

#[tauri::command]
pub fn get_project_overview_watch_status(state: State<'_, WatcherState>) -> bool {
    state
        .0
        .lock()
        .map(|watcher| {
            watcher
                .as_ref()
                .is_some_and(|watcher| watcher.available.load(Ordering::Acquire))
        })
        .unwrap_or(false)
}
