use serde_json::{json, Value};
use std::{
    fs,
    io::{self, BufRead, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, SyncSender},
    time::Duration,
};

const MAX_REQUEST_BYTES: usize = 32 * 1024;
const MAX_RESPONSE_BYTES: usize = 256 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);
const WORKER_ERROR: &str = "accounts_worker_error";
const WORKER_TIMEOUT: &str = "accounts_worker_timeout";
const WORKER_PROTOCOL: &str = "accounts_worker_protocol";
const XIAOMI_LOGIN_URL: &str = "https://platform.xiaomimimo.com/console/plan-manage";
const XIAOMI_COOKIE_URL: &str = "https://platform.xiaomimimo.com";
const XIAOMI_COOKIE_NAMES: [&str; 4] = [
    "api-platform_serviceToken",
    "userId",
    "api-platform_ph",
    "api-platform_slh",
];

// Keep the collector sources and their imports in one private, content-addressed runtime.
// Native packaging can therefore never select a worker or module through caller input.
const PYTHON_SOURCES: [(&str, &str); 8] = [
    (
        "codex_probe.py",
        include_str!("../../accounts-backend/codex_probe.py"),
    ),
    (
        "codex_manual.py",
        include_str!("../../accounts-backend/codex_manual.py"),
    ),
    (
        "go_catalog.py",
        include_str!("../../accounts-backend/go_catalog.py"),
    ),
    (
        "go_probe.py",
        include_str!("../../accounts-backend/go_probe.py"),
    ),
    (
        "xiaomi_probe.py",
        include_str!("../../accounts-backend/xiaomi_probe.py"),
    ),
    (
        "xiaomi_session.py",
        include_str!("../../accounts-backend/xiaomi_session.py"),
    ),
    (
        "quota_engine.py",
        include_str!("../../accounts-backend/quota_engine.py"),
    ),
    (
        "native_worker.py",
        include_str!("../../accounts-backend/native_worker.py"),
    ),
];

fn caller_is_local_main(label: &str, url: &str) -> bool {
    if label != "main" {
        return false;
    }
    let Ok(url) = url::Url::parse(url) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default();
    let no_credentials = url.username().is_empty() && url.password().is_none();
    let no_port = url.port().is_none();
    let local_tauri = no_credentials
        && no_port
        && ((url.scheme() == "tauri" && host == "localhost")
            || (url.scheme() == "http" && host == "tauri.localhost"));
    let exact_dev =
        no_credentials && url.scheme() == "http" && host == "localhost" && url.port() == Some(1420);
    local_tauri || exact_dev
}

fn xiaomi_navigation_allowed(raw_url: &str) -> bool {
    let Ok(url) = url::Url::parse(raw_url) else {
        return false;
    };
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return false;
    }
    matches!(
        url.host_str(),
        Some("platform.xiaomimimo.com" | "id.mi.com" | "account.xiaomi.com")
    )
}

fn validate_request(request: &Value) -> Result<(), &'static str> {
    let encoded = serde_json::to_vec(request).map_err(|_| "accounts_invalid_request")?;
    if encoded.len() > MAX_REQUEST_BYTES {
        return Err("accounts_request_too_large");
    }
    let object = request.as_object().ok_or("accounts_invalid_request")?;
    let action = object
        .get("action")
        .and_then(Value::as_str)
        .ok_or("accounts_invalid_request")?;
    let allowed = matches!(
        action,
        "snapshot" | "refresh" | "model_options" | "set_model" | "greet" | "bind_xiaomi_key"
    );
    if !allowed
        || object
            .keys()
            .any(|key| !["action", "account_id", "model"].contains(&key.as_str()))
    {
        return Err("accounts_invalid_request");
    }
    match action {
        "snapshot" if object.len() == 1 => {}
        "refresh"
            if object.len() == 2
                && object
                    .get("account_id")
                    .is_some_and(|value| value.is_null() || value.is_string()) => {}
        "model_options" | "greet" | "bind_xiaomi_key"
            if object.len() == 2 && object.get("account_id").is_some_and(Value::is_string) => {}
        "set_model"
            if object.len() == 3
                && object.get("account_id").is_some_and(Value::is_string)
                && object.get("model").is_some_and(Value::is_string) => {}
        _ => return Err("accounts_invalid_request"),
    }
    Ok(())
}

fn cookie_header(cookies: &[(String, String)]) -> Result<String, &'static str> {
    let mut kept = Vec::new();
    for (name, value) in cookies {
        if !XIAOMI_COOKIE_NAMES.contains(&name.as_str()) {
            continue;
        }
        if value.is_empty() || value.chars().any(|ch| matches!(ch, '\r' | '\n' | ';')) {
            continue;
        }
        kept.push((name.as_str(), value.as_str()));
    }
    let has_token = kept
        .iter()
        .any(|(name, _)| *name == "api-platform_serviceToken");
    let has_user = kept.iter().any(|(name, _)| *name == "userId");
    if !has_token || !has_user {
        return Err("accounts_xiaomi_login_incomplete");
    }
    Ok(kept
        .into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; "))
}

fn materialize_runtime(app_data: &Path) -> Result<PathBuf, &'static str> {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    for (name, source) in PYTHON_SOURCES {
        digest.update(name.as_bytes());
        digest.update([0]);
        digest.update(source.as_bytes());
        digest.update([0]);
    }
    let version = format!("runtime-{:x}", digest.finalize());
    let dir = app_data.join("accounts").join(version);
    fs::create_dir_all(&dir).map_err(|_| WORKER_ERROR)?;
    for (name, source) in PYTHON_SOURCES {
        let path = dir.join(name);
        if fs::read(&path).ok().as_deref() == Some(source.as_bytes()) {
            continue;
        }
        let temp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
        fs::write(&temp, source.as_bytes()).map_err(|_| WORKER_ERROR)?;
        if fs::rename(&temp, &path).is_err() {
            let _ = fs::remove_file(&temp);
            return Err(WORKER_ERROR);
        }
    }
    Ok(dir)
}

#[cfg(feature = "desktop")]
pub(crate) mod desktop {
    use super::*;
    use std::{
        process::{Child, ChildStdin, Command, Stdio},
        sync::{
            atomic::{AtomicU64, Ordering},
            Arc, Mutex,
        },
        thread,
    };
    use tauri::{AppHandle, Manager, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

    pub struct AccountsState(Arc<Mutex<Option<NativeWorker>>>);

    struct NativeWorker {
        child: Mutex<Child>,
        input: SyncSender<String>,
        output: Receiver<Result<Vec<u8>, &'static str>>,
        next_id: AtomicU64,
    }

    impl NativeWorker {
        fn start(app_data: &Path) -> Result<Self, &'static str> {
            let runtime = materialize_runtime(app_data)?;
            let data_dir = app_data.join("accounts");
            fs::create_dir_all(&data_dir).map_err(|_| WORKER_ERROR)?;
            let mut command = Command::new("python");
            command
                .arg("-u")
                .arg(runtime.join("native_worker.py"))
                .arg("--data-dir")
                .arg(&data_dir)
                .arg("--seed")
                .arg(
                    std::env::current_exe()
                        .ok()
                        .and_then(|path| {
                            path.parent()
                                .map(|parent| parent.join("accounts-import.json"))
                        })
                        .ok_or(WORKER_ERROR)?,
                )
                .current_dir(&runtime)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                command.creation_flags(0x08000000); // CREATE_NO_WINDOW
            }
            let mut child = command.spawn().map_err(|_| WORKER_ERROR)?;
            let stdin = child.stdin.take().ok_or(WORKER_ERROR)?;
            let stdout = child.stdout.take().ok_or(WORKER_ERROR)?;
            let (input_tx, input_rx) = mpsc::sync_channel::<String>(1);
            let (output_tx, output_rx) = mpsc::channel();
            if thread::Builder::new()
                .name("petcrew-accounts-stdin".into())
                .spawn(move || write_requests(stdin, input_rx))
                .is_err()
            {
                let _ = child.kill();
                let _ = child.wait();
                return Err(WORKER_ERROR);
            }
            if thread::Builder::new()
                .name("petcrew-accounts-stdout".into())
                .spawn(move || read_responses(stdout, output_tx))
                .is_err()
            {
                let _ = child.kill();
                let _ = child.wait();
                return Err(WORKER_ERROR);
            }
            Ok(Self {
                child: Mutex::new(child),
                input: input_tx,
                output: output_rx,
                next_id: AtomicU64::new(1),
            })
        }

        fn request(&self, mut request: Value) -> Result<Value, &'static str> {
            let id = format!(
                "accounts-{:016x}",
                self.next_id.fetch_add(1, Ordering::Relaxed)
            );
            let object = request.as_object_mut().ok_or("accounts_invalid_request")?;
            object.insert("id".into(), Value::String(id.clone()));
            let encoded = serde_json::to_vec(&request).map_err(|_| "accounts_invalid_request")?;
            if encoded.len().saturating_add(1) > MAX_REQUEST_BYTES {
                return Err("accounts_request_too_large");
            }
            let mut line = String::from_utf8(encoded).map_err(|_| "accounts_invalid_request")?;
            line.push('\n');
            self.input.send(line).map_err(|_| WORKER_ERROR)?;
            let response = match self.output.recv_timeout(REQUEST_TIMEOUT) {
                Ok(Ok(line)) => line,
                Ok(Err(error)) => return Err(error),
                Err(mpsc::RecvTimeoutError::Timeout) => return Err(WORKER_TIMEOUT),
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(WORKER_ERROR),
            };
            let envelope: Value = serde_json::from_slice(&response).map_err(|_| WORKER_PROTOCOL)?;
            if envelope.get("id").and_then(Value::as_str) != Some(id.as_str()) {
                return Err(WORKER_PROTOCOL);
            }
            if envelope.get("ok").and_then(Value::as_bool) == Some(true) {
                return envelope.get("result").cloned().ok_or(WORKER_PROTOCOL);
            }
            let code = envelope.get("error").and_then(Value::as_str).unwrap_or("");
            if let Some(code) = fixed_worker_error(code) {
                Err(code)
            } else {
                Err(WORKER_ERROR)
            }
        }

        fn terminate(&self) {
            if let Ok(mut child) = self.child.lock() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn fixed_worker_error(code: &str) -> Option<&'static str> {
        Some(match code {
            "invalid_request" => "invalid_request",
            "invalid_request_id" => "invalid_request_id",
            "invalid_account_id" => "invalid_account_id",
            "unknown_account" => "unknown_account",
            "unknown_action" => "unknown_action",
            "invalid_cookie" => "invalid_cookie",
            "xiaomi_session_save_failed" => "xiaomi_session_save_failed",
            "xiaomi_account_not_verified" => "xiaomi_account_not_verified",
            "xiaomi_api_key_unavailable" => "xiaomi_api_key_unavailable",
            "model_not_allowed" => "model_not_allowed",
            "model_not_selected" => "model_not_selected",
            "model_selection_save_failed" => "model_selection_save_failed",
            "provider_timeout" => "provider_timeout",
            "provider_request_failed" => "provider_request_failed",
            "provider_redirect_refused" => "provider_redirect_refused",
            "provider_response_invalid" => "provider_response_invalid",
            "provider_response_too_large" => "provider_response_too_large",
            "provider_route_unavailable" => "provider_route_unavailable",
            "provider_credential_unavailable" => "provider_credential_unavailable",
            "codex_manual_turn_route_unverified" => "codex_manual_turn_route_unverified",
            "remote_profile_route_unverified" => "remote_profile_route_unverified",
            "xiaomi_account_binding_unverified" => "xiaomi_account_binding_unverified",
            "opencode_go_account_credential_unavailable" => {
                "opencode_go_account_credential_unavailable"
            }
            "provider_unsupported" => "provider_unsupported",
            "codex_timeout" => "codex_timeout",
            "codex_unavailable" => "codex_unavailable",
            "codex_connection_failed" => "codex_connection_failed",
            "codex_connection_closed" => "codex_connection_closed",
            "codex_response_too_large" => "codex_response_too_large",
            "codex_protocol_invalid" => "codex_protocol_invalid",
            "codex_request_failed" => "codex_request_failed",
            "codex_account_identity_unavailable" => "codex_account_identity_unavailable",
            "account_identity_changed" => "account_identity_changed",
            "codex_model_catalog_invalid" => "codex_model_catalog_invalid",
            "codex_tool_activity_blocked" => "codex_tool_activity_blocked",
            "codex_turn_failed" => "codex_turn_failed",
            "codex_response_invalid" => "codex_response_invalid",
            "codex_model_selection_required" => "codex_model_selection_required",
            "account_identity_stale" => "account_identity_stale",
            "request_failed" => "request_failed",
            "request_too_large" => "request_too_large",
            "response_too_large" => "response_too_large",
            "accounts_worker_error" => "accounts_worker_error",
            _ => return None,
        })
    }

    fn write_requests(stdin: ChildStdin, requests: Receiver<String>) {
        let mut writer = BufWriter::new(stdin);
        while let Ok(line) = requests.recv() {
            if writer.write_all(line.as_bytes()).is_err() || writer.flush().is_err() {
                break;
            }
        }
    }

    fn read_responses(stdout: impl Read, sender: mpsc::Sender<Result<Vec<u8>, &'static str>>) {
        let mut reader = BufReader::new(stdout);
        loop {
            match bounded_line(&mut reader) {
                Ok(Some(line)) => {
                    if sender.send(Ok(line)).is_err() {
                        break;
                    }
                }
                Ok(None) => {
                    let _ = sender.send(Err(WORKER_ERROR));
                    break;
                }
                Err(()) => {
                    let _ = sender.send(Err(WORKER_PROTOCOL));
                    break;
                }
            }
        }
    }

    fn bounded_line(reader: &mut impl BufRead) -> Result<Option<Vec<u8>>, ()> {
        let mut line = Vec::new();
        loop {
            let available = reader.fill_buf().map_err(|_| ())?;
            if available.is_empty() {
                return if line.is_empty() { Ok(None) } else { Err(()) };
            }
            let take = available
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(available.len(), |position| position + 1);
            if line.len().saturating_add(take) > MAX_RESPONSE_BYTES + 1 {
                return Err(());
            }
            let ended = available[take - 1] == b'\n';
            line.extend_from_slice(&available[..take]);
            reader.consume(take);
            if ended {
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                if line.len() > MAX_RESPONSE_BYTES {
                    return Err(());
                }
                return Ok(Some(line));
            }
        }
    }

    fn with_worker<T>(
        state: &Mutex<Option<NativeWorker>>,
        app: &AppHandle,
        call: impl FnOnce(&NativeWorker) -> Result<T, &'static str>,
    ) -> Result<T, &'static str> {
        let mut slot = state.lock().map_err(|_| WORKER_ERROR)?;
        if slot.is_none() {
            let app_data = app.path().app_data_dir().map_err(|_| WORKER_ERROR)?;
            *slot = Some(NativeWorker::start(&app_data)?);
        }
        let result = call(slot.as_ref().expect("worker was initialized"));
        if matches!(result, Err(WORKER_TIMEOUT | WORKER_PROTOCOL | WORKER_ERROR)) {
            if let Some(worker) = slot.take() {
                worker.terminate();
            }
        }
        result
    }

    fn authorize(window: &WebviewWindow) -> Result<(), &'static str> {
        let label = window.label();
        let url = window.url().map_err(|_| "accounts_forbidden")?;
        if caller_is_local_main(label, url.as_str()) {
            Ok(())
        } else {
            Err("accounts_forbidden")
        }
    }

    #[tauri::command]
    pub async fn accounts_request(
        request: Value,
        window: WebviewWindow,
        app: AppHandle,
        state: State<'_, AccountsState>,
    ) -> Result<Value, String> {
        authorize(&window).map_err(str::to_owned)?;
        validate_request(&request).map_err(str::to_owned)?;
        let state = state.0.clone();
        tauri::async_runtime::spawn_blocking(move || {
            with_worker(&state, &app, |worker| worker.request(request))
        })
        .await
        .map_err(|_| WORKER_ERROR.to_owned())?
        .map_err(str::to_owned)
    }

    #[tauri::command]
    pub async fn accounts_open_xiaomi_login(
        window: WebviewWindow,
        app: AppHandle,
    ) -> Result<(), String> {
        authorize(&window).map_err(str::to_owned)?;
        tauri::async_runtime::spawn_blocking(move || {
            let app_data = app.path().app_data_dir().map_err(|_| WORKER_ERROR)?;
            fs::create_dir_all(app_data.join("accounts").join("browser"))
                .map_err(|_| WORKER_ERROR)?;
            if let Some(login) = app.get_webview_window("accounts-xiaomi-login") {
                login.show().map_err(|_| WORKER_ERROR)?;
                login.set_focus().map_err(|_| WORKER_ERROR)?;
                return Ok(());
            }
            let url = url::Url::parse(XIAOMI_LOGIN_URL).map_err(|_| WORKER_ERROR)?;
            let browser_data = app_data.join("accounts").join("browser");
            WebviewWindowBuilder::new(&app, "accounts-xiaomi-login", WebviewUrl::External(url))
                .title("Вход в Xiaomi")
                .data_directory(browser_data)
                .on_navigation(|url| xiaomi_navigation_allowed(url.as_str()))
                .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
                .build()
                .map_err(|_| WORKER_ERROR)?;
            Ok(())
        })
        .await
        .map_err(|_| WORKER_ERROR.to_owned())?
        .map_err(str::to_owned)
    }

    #[tauri::command]
    pub async fn accounts_finish_xiaomi_login(
        window: WebviewWindow,
        app: AppHandle,
        state: State<'_, AccountsState>,
    ) -> Result<Value, String> {
        authorize(&window).map_err(str::to_owned)?;
        let login = app
            .get_webview_window("accounts-xiaomi-login")
            .ok_or("accounts_xiaomi_login_not_open")?;
        let login_for_cookie_read = login.clone();
        let state = state.0.clone();
        let connected = tauri::async_runtime::spawn_blocking(move || {
            let url = url::Url::parse(XIAOMI_COOKIE_URL).map_err(|_| WORKER_ERROR)?;
            let cookies = login_for_cookie_read
                .cookies_for_url(url)
                .map_err(|_| WORKER_ERROR)?;
            let pairs = cookies
                .into_iter()
                .map(|cookie| (cookie.name().to_owned(), cookie.value().to_owned()))
                .collect::<Vec<_>>();
            let cookie = cookie_header(&pairs)?;
            let request = json!({"action":"connect_xiaomi", "cookie":cookie});
            with_worker(&state, &app, |worker| worker.request(request))
        })
        .await
        .map_err(|_| WORKER_ERROR.to_owned())?
        .map_err(str::to_owned)?;
        if connected.as_bool() != Some(true) {
            return Err("accounts_xiaomi_login_failed".into());
        }
        let _ = login.close();
        Ok(json!({"connected":true}))
    }

    pub fn setup(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
        app.manage(AccountsState(Arc::new(Mutex::new(None))));
        Ok(())
    }

    pub fn cleanup(app: &AppHandle) {
        if let Some(state) = app.try_state::<AccountsState>() {
            if let Ok(mut slot) = state.0.lock() {
                if let Some(worker) = slot.take() {
                    worker.terminate();
                }
            }
        }
    }
}

#[cfg(feature = "desktop")]
pub fn setup(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    desktop::setup(app)
}

#[cfg(feature = "desktop")]
pub fn cleanup(app: &tauri::AppHandle) {
    desktop::cleanup(app)
}

#[cfg(feature = "desktop")]
pub fn close_xiaomi_login_window(app: &tauri::AppHandle) {
    use tauri::Manager;

    if let Some(login) = app.get_webview_window("accounts-xiaomi-login") {
        let _ = login.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caller_requires_main_and_exact_local_origin() {
        assert!(caller_is_local_main("main", "http://localhost:1420/"));
        assert!(caller_is_local_main("main", "http://tauri.localhost/"));
        assert!(caller_is_local_main("main", "tauri://localhost/"));
        assert!(!caller_is_local_main(
            "accounts-xiaomi-login",
            "http://localhost:1420/"
        ));
        assert!(!caller_is_local_main("main", "https://localhost:1420/"));
        assert!(!caller_is_local_main("main", "http://localhost:1421/"));
        assert!(!caller_is_local_main("main", "http://evil.example/"));
        assert!(!caller_is_local_main(
            "main",
            "http://localhost:1420.evil.example/"
        ));
    }

    #[test]
    fn xiaomi_navigation_is_https_and_exact_host_only() {
        assert!(xiaomi_navigation_allowed(
            "https://platform.xiaomimimo.com/console/"
        ));
        assert!(xiaomi_navigation_allowed("https://id.mi.com/"));
        assert!(xiaomi_navigation_allowed("https://account.xiaomi.com/"));
        assert!(!xiaomi_navigation_allowed(
            "http://platform.xiaomimimo.com/"
        ));
        assert!(!xiaomi_navigation_allowed(
            "https://evil.platform.xiaomimimo.com/"
        ));
        assert!(!xiaomi_navigation_allowed(
            "https://platform.xiaomimimo.com.evil.test/"
        ));
        assert!(!xiaomi_navigation_allowed(concat!(
            "https://user",
            "@platform.xiaomimimo.com/"
        )));
    }

    #[test]
    fn request_shape_is_bounded_and_has_no_path_or_url_overrides() {
        assert!(validate_request(&json!({"action":"snapshot"})).is_ok());
        assert!(validate_request(&json!({"action":"refresh","account_id":null})).is_ok());
        assert!(validate_request(
            &json!({"action":"bind_xiaomi_key","account_id":"xiaomi-console"})
        )
        .is_ok());
        assert!(validate_request(&json!({"action":"bind_xiaomi_key","account_id":null})).is_err());
        assert!(
            validate_request(&json!({"action":"refresh","url":"https://example.test"})).is_err()
        );
        assert!(validate_request(&json!({"action":"shell","args":"whoami"})).is_err());
        assert!(validate_request(
            &json!({"action":"snapshot","payload":"x".repeat(MAX_REQUEST_BYTES)})
        )
        .is_err());
    }

    #[test]
    fn cookie_header_keeps_only_required_allowlisted_values() {
        let result = cookie_header(&[
            ("api-platform_serviceToken".into(), "opaque-token".into()),
            ("userId".into(), "123".into()),
            ("api-platform_ph".into(), "ph".into()),
            ("api-platform_slh".into(), "slh".into()),
            ("session".into(), "must-not-pass".into()),
        ])
        .unwrap();
        assert_eq!(result, "api-platform_serviceToken=opaque-token; userId=123; api-platform_ph=ph; api-platform_slh=slh");
        assert_eq!(
            cookie_header(&[("userId".into(), "123".into())]),
            Err("accounts_xiaomi_login_incomplete")
        );
        assert!(cookie_header(&[
            ("api-platform_serviceToken".into(), "a\r\nb".into()),
            ("userId".into(), "123".into()),
        ])
        .is_err());
    }

    #[test]
    fn embedded_runtime_names_are_fixed_and_include_worker() {
        let names = PYTHON_SOURCES
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>();
        assert!(names.contains(&"native_worker.py"));
        assert!(names.contains(&"go_catalog.py"));
        assert_eq!(names.len(), 8);
        assert!(names
            .iter()
            .all(|name| !name.chars().any(|ch| matches!(ch, '/' | '\\'))));
    }
}
