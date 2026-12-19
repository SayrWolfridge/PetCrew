use std::{
    backtrace::Backtrace,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicU8, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

const BUILD_MARKER: &str = concat!(env!("CARGO_PKG_VERSION"), "/monitor-20261219");
const MAX_STACK_BYTES: usize = 24 * 1024;
static PHASE: AtomicU8 = AtomicU8::new(0);
static CORE_PHASE: AtomicU8 = AtomicU8::new(0);
static PANIC_RECORDED: AtomicBool = AtomicBool::new(false);
static WRITING: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
#[repr(u8)]
pub(crate) enum Phase {
    Builder = 1,
    WaitingForReady,
    Settings,
    Accounts,
    HubSetup,
    Running,
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub(crate) enum CorePhase {
    Discovery = 1,
    Preparation,
    WaitingForOwner,
    Attached,
}

pub(crate) fn phase(value: Phase) {
    PHASE.store(value as u8, Ordering::Relaxed);
}

pub(crate) fn core_phase(value: CorePhase) {
    CORE_PHASE.store(value as u8, Ordering::Relaxed);
}

fn phase_name() -> &'static str {
    match PHASE.load(Ordering::Relaxed) {
        1 => "tauri_builder",
        2 => "tauri_ready",
        3 => "settings_setup",
        4 => "accounts_setup",
        5 => "hub_setup",
        6 => "running",
        _ => "entry",
    }
}

fn core_phase_name() -> &'static str {
    match CORE_PHASE.load(Ordering::Relaxed) {
        1 => "discovery",
        2 => "preparation",
        3 => "waiting_for_owner",
        4 => "attached",
        _ => "idle",
    }
}

fn report_path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)?;
    if !base.is_absolute() {
        return None;
    }
    Some(
        base.join("app.petcrew.overlay")
            .join("startup-diagnostic.txt"),
    )
}

struct StackWriter<'a, W> {
    writer: &'a mut W,
    remaining: usize,
}

impl<W: Write> std::fmt::Write for StackWriter<'_, W> {
    fn write_str(&mut self, value: &str) -> std::fmt::Result {
        let mut count = value.len().min(self.remaining);
        while !value.is_char_boundary(count) {
            count -= 1;
        }
        self.writer
            .write_all(&value.as_bytes()[..count])
            .map_err(|_| std::fmt::Error)?;
        self.remaining -= count;
        if count < value.len() {
            return Err(std::fmt::Error);
        }
        Ok(())
    }
}

fn write_report(
    code: &'static str,
    os_code: Option<i32>,
    location: Option<&std::panic::Location<'_>>,
    with_stack: bool,
) -> io::Result<()> {
    let Some(path) = report_path() else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    writeln!(
        file,
        "timestamp_ms={timestamp}\npid={}\nbuild={BUILD_MARKER}\nphase={}\ncore_phase={}\ncode={code}",
        std::process::id(),
        phase_name(),
        core_phase_name(),
    )?;
    if let Some(os_code) = os_code {
        writeln!(file, "os_code={os_code}")?;
    }
    if let Some(location) = location {
        writeln!(
            file,
            "location={}:{}:{}",
            location.file(),
            location.line(),
            location.column()
        )?;
    }
    if with_stack {
        let mut output = StackWriter {
            writer: &mut file,
            remaining: MAX_STACK_BYTES,
        };
        let _ = std::fmt::write(
            &mut output,
            format_args!("stack:\n{}", Backtrace::force_capture()),
        );
    }
    file.flush()
}

pub(crate) fn managed_failure(code: &'static str, os_code: Option<i32>) {
    if PANIC_RECORDED.load(Ordering::Relaxed)
        || WRITING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    let _ = write_report(code, os_code, None, false);
    WRITING.store(false, Ordering::Release);
}

pub(crate) fn install() {
    std::panic::set_hook(Box::new(|info| {
        if !PANIC_RECORDED.swap(true, Ordering::AcqRel)
            && WRITING
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            let _ = write_report("rust_panic", None, info.location(), true);
            WRITING.store(false, Ordering::Release);
        }
    }));
}
