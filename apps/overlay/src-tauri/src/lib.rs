mod codex_black_box;
mod codex_desktop_control;
mod codex_request_trace;
#[cfg(windows)]
mod codex_resource_probe;
#[cfg(windows)]
mod codex_wait_chain;
mod codex_wait_ownership;

#[cfg(windows)]
pub fn run_resource_probe(path: &std::path::Path) -> i32 {
    codex_resource_probe::stream_probe(path, std::io::stdout().lock())
}

#[cfg(windows)]
pub fn run_wait_chain_probe(process_id: u32) -> i32 {
    codex_wait_chain::stream_probe(process_id, std::io::stdout().lock())
}

#[cfg(windows)]
pub fn run_snapshot_preflight_only() -> i32 {
    let Ok(path) = codex_desktop_control::snapshot_preflight_only() else {
        return 2;
    };
    println!("{}", path.to_string_lossy());
    0
}

#[cfg(windows)]
pub fn run_pressure_inspection_only() -> i32 {
    let Ok(result) = codex_desktop_control::inspect_codex_pressure_blocking() else {
        return 2;
    };
    if serde_json::to_writer(std::io::stdout(), &result).is_err() {
        return 3;
    }
    0
}

#[cfg(windows)]
pub fn run_request_trace_capture_only() -> i32 {
    let Some((home, logs, output)) = request_trace_paths() else {
        return 2;
    };
    let Some(trace) = codex_request_trace::RequestTraceHandle::spawn(&home, &logs, &output) else {
        return 2;
    };
    // This is one bounded passive capture. It sends no request to Codex.
    std::thread::sleep(std::time::Duration::from_secs(3));
    let result = codex_desktop_control::inspect_codex_pressure_blocking();
    drop(trace);
    let Ok(result) = result else {
        return 2;
    };
    if serde_json::to_writer(std::io::stdout(), &result).is_err() {
        return 3;
    }
    0
}

pub(crate) const CARD_CONTRACT: &str = "petcrew.card-protection.v1";

#[derive(serde::Serialize)]
pub(crate) struct CardContractReport {
    pub(crate) schema_version: u32,
    pub(crate) contract: &'static str,
    pub(crate) entrypoint: String,
    pub(crate) checks: std::collections::BTreeMap<String, bool>,
    pub(crate) source_sha256: std::collections::BTreeMap<String, String>,
}

#[derive(serde::Serialize)]
struct CardContractFailureReport {
    schema_version: u32,
    contract: &'static str,
    entrypoint: String,
    error: CardContractFailure,
}

#[derive(serde::Serialize)]
struct CardContractFailure {
    check: &'static str,
    message: &'static str,
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

pub(crate) fn card_contract_source_sha256(
    entrypoint: &str,
    entrypoint_source: &[u8],
) -> std::collections::BTreeMap<String, String> {
    let mut map = std::collections::BTreeMap::new();
    map.insert("hub.rs".to_string(), sha256_hex(include_bytes!("hub.rs")));
    map.insert("lib.rs".to_string(), sha256_hex(include_bytes!("lib.rs")));
    map.insert(
        "native_return_protocol.rs".to_string(),
        sha256_hex(include_bytes!("native_return_protocol.rs")),
    );
    map.insert(
        "native_return_relation.rs".to_string(),
        sha256_hex(include_bytes!("native_return_relation.rs")),
    );
    map.insert(
        "core_ownership.rs".to_string(),
        sha256_hex(include_bytes!("core_ownership.rs")),
    );
    map.insert(
        "codex_desktop_control.rs".to_string(),
        sha256_hex(include_bytes!("codex_desktop_control.rs")),
    );
    let entrypoint_file = if entrypoint == "core" {
        "core_main.rs"
    } else {
        "main.rs"
    };
    map.insert(entrypoint_file.to_string(), sha256_hex(entrypoint_source));
    map
}

pub(crate) fn card_contract_check_report(
    entrypoint: &str,
    entrypoint_source: &[u8],
) -> CardContractReport {
    let mut checks = std::collections::BTreeMap::new();
    for name in hub::CARD_CONTRACT_CHECK_NAMES {
        checks.insert(name.to_string(), true);
    }
    CardContractReport {
        schema_version: 1,
        contract: CARD_CONTRACT,
        entrypoint: entrypoint.to_string(),
        checks,
        source_sha256: card_contract_source_sha256(entrypoint, entrypoint_source),
    }
}

pub fn run_card_contract_check_only(entrypoint: &str, entrypoint_source: &[u8]) -> i32 {
    if let Err(error) = hub::card_contract_check() {
        let failure = CardContractFailureReport {
            schema_version: 1,
            contract: CARD_CONTRACT,
            entrypoint: entrypoint.to_string(),
            error: CardContractFailure {
                check: error.check,
                message: error.message,
            },
        };
        if serde_json::to_writer(std::io::stdout(), &failure).is_err() {
            return 3;
        }
        return 2;
    }
    let report = card_contract_check_report(entrypoint, entrypoint_source);
    if serde_json::to_writer(std::io::stdout(), &report).is_err() {
        return 3;
    }
    0
}

pub fn run_project_overview_check_only() -> i32 {
    project_overview::run_project_overview_check_only()
}
#[cfg(feature = "desktop")]
mod accounts;
#[cfg(feature = "desktop")]
mod background_checks;
mod core_ownership;
mod core_startup;
mod hub;
mod native_return_relation;
mod project_overview;
#[cfg(feature = "desktop")]
mod project_overview_watch;
mod relay_control;
mod settings;
mod startup_core;
#[cfg(feature = "desktop")]
mod startup_diag;

#[cfg(feature = "desktop")]
struct RequestTraceState(std::sync::Mutex<Option<codex_request_trace::RequestTraceHandle>>);

fn request_trace_paths() -> Option<(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf)> {
    let home = std::env::var_os("CODEX_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE").map(|p| std::path::PathBuf::from(p).join(".codex"))
        })?;
    let local = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    Some((
        home,
        local.join("Codex").join("Logs"),
        local.join("app.petcrew.overlay").join("diagnostics"),
    ))
}

#[cfg(feature = "desktop")]
fn setup_request_trace(app: &mut tauri::App) {
    use tauri::Manager;
    let trace = (|| {
        let (home, logs, output) = request_trace_paths()?;
        codex_request_trace::RequestTraceHandle::spawn(&home, &logs, &output)
    })();
    app.manage(RequestTraceState(std::sync::Mutex::new(trace)));
}

#[cfg(feature = "desktop")]
fn cleanup_request_trace(app: &tauri::AppHandle) {
    use tauri::Manager;
    if let Some(state) = app.try_state::<RequestTraceState>() {
        if let Ok(mut trace) = state.0.lock() {
            drop(trace.take());
        }
    }
}

pub async fn run_core(app_data: std::path::PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    hub::run_headless(app_data).await
}

#[cfg(feature = "desktop")]
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    use startup_diag::Phase;
    startup_diag::install();
    startup_diag::phase(Phase::Builder);
    let app = tauri::Builder::default()
        .setup(|app| {
            startup_diag::phase(Phase::Settings);
            if settings::setup(app).is_err() {
                startup_diag::managed_failure("settings_app_data", None);
                app.handle().exit(1);
                return Ok(());
            }
            startup_diag::phase(Phase::Accounts);
            if accounts::setup(app).is_err() {
                startup_diag::managed_failure("accounts_setup", None);
                app.handle().exit(1);
                return Ok(());
            }
            startup_diag::phase(Phase::HubSetup);
            if hub::setup(app).is_err() {
                startup_diag::managed_failure("core_app_data", None);
                app.handle().exit(1);
                return Ok(());
            }
            project_overview_watch::setup(app);
            setup_request_trace(app);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            background_checks::list_background_checks,
            background_checks::disable_background_check,
            background_checks::enable_background_check,
            accounts::desktop::accounts_request,
            accounts::desktop::accounts_open_xiaomi_login,
            accounts::desktop::accounts_finish_xiaomi_login,
            hub::get_hub_connection,
            hub::get_hub_snapshot,
            hub::open_codex_thread,
            hub::open_opencode_project,
            hub::acknowledge_hub_agent,
            hub::clear_hub,
            project_overview::get_project_overview,
            project_overview_watch::get_project_overview_watch_status,
            relay_control::get_relay_health,
            relay_control::recover_relay,
            codex_desktop_control::inspect_codex_pressure,
            codex_desktop_control::cleanup_orphan_tool_app_servers,
            codex_desktop_control::restart_codex_desktop,
            codex_desktop_control::codex_auth_recovery::recover_codex_auth,
            settings::get_app_settings,
            settings::update_app_preferences,
            settings::update_window_placement
        ])
        .build(tauri::generate_context!())
        .expect("error while building PetCrew");

    startup_diag::phase(Phase::WaitingForReady);
    app.run(|app_handle, event| match &event {
        tauri::RunEvent::Ready => startup_diag::phase(Phase::Running),
        tauri::RunEvent::WindowEvent {
            label,
            event: tauri::WindowEvent::CloseRequested { .. },
            ..
        } if label == "main" => accounts::close_xiaomi_login_window(app_handle),
        tauri::RunEvent::Resumed => hub::resume(app_handle),
        tauri::RunEvent::Exit => {
            accounts::cleanup(app_handle);
            hub::cleanup(app_handle);
            project_overview_watch::cleanup(app_handle);
            cleanup_request_trace(app_handle);
        }
        _ => {}
    });
}
