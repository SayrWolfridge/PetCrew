use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::Read,
    path::{Component, Path, PathBuf},
};

const MAX_PROJECTS: usize = 256;
const MAX_TASKS: usize = 2048;
const MAX_HEADER: usize = 32 * 1024;
const MAX_FIELD: usize = 2000;
const MAX_FILE: u64 = 256 * 1024;
const MAX_JOURNAL_BYTES: u64 = 4 * 1024 * 1024;
const MAX_JOURNAL_RECORDS: usize = 512;
const MAX_TRANSFERS_PER_PROVIDER_SESSION: usize = 3;
const MAX_SOURCE_WAKE_RECEIPTS: usize = 512;
const MAX_SOURCE_WAKE_CLOSED_NOTICES: usize = 64;
const MAX_SOURCE_WAKE_NOTICES: usize = MAX_SOURCE_WAKE_CLOSED_NOTICES + 1;
const MAX_WAKE_TOKEN: usize = 200;
const MAX_WAKE_METADATA: usize = 1024;
const MAX_RECOVERY_BYTES: u64 = 8 * 1024;
const APP_DATA_FOLDER: &str = "app.petcrew.overlay";

#[derive(Clone, Debug, Serialize)]
pub struct ProjectOverview {
    schema_version: u32,
    read_at: String,
    projects: Vec<Project>,
    diagnostics: Vec<Diagnostic>,
}
#[derive(Clone, Debug, Serialize)]
struct Project {
    id: String,
    project: String,
    title: String,
    workspace: String,
    stage: String,
    last_change: String,
    next_action: String,
    owner: String,
    attention: String,
    blocker: String,
    updated: String,
    source_path: String,
    codex_thread_id: Option<String>,
    opencode_session_id: Option<String>,
    coordinator_transfers: Vec<CoordinatorTransfer>,
    tasks: Vec<Task>,
}
#[derive(Clone, Debug, Serialize)]
struct CoordinatorTransfer {
    provider: String,
    source_thread_id: String,
    agent_id: Option<String>,
    session_id: Option<String>,
    completion_id: String,
    terminal_phase: String,
    completed_at: String,
    updated_at: String,
    state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_wake_retry: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    terminal_recovery: Option<String>,
}
#[derive(Clone, Debug, Serialize)]
struct Task {
    id: String,
    title: String,
    stage: String,
    owner: String,
    attention: String,
    next_action: String,
    blocker: String,
    updated: String,
    source_path: String,
    codex_thread_id: Option<String>,
    opencode_session_id: Option<String>,
}
#[derive(Clone, Debug, Serialize)]
struct Diagnostic {
    code: String,
    count: usize,
}

#[derive(Default)]
struct Counts {
    malformed: usize,
    duplicate: usize,
    too_large: usize,
    unsafe_path: usize,
    missing_dir: usize,
    journal_invalid: usize,
}

fn safe_relative(path: &Path) -> bool {
    path.components().all(|c| matches!(c, Component::Normal(_)))
}

fn scalar(raw: &str) -> Result<Option<String>, ()> {
    let value = raw.trim();
    if value.is_empty()
        || matches!(
            value.chars().next(),
            Some('[' | '{' | '|' | '>' | '&' | '*' | '!')
        )
    {
        return Ok(None);
    }
    let decoded = if value.starts_with('"') {
        if !value.ends_with('"') || value.len() < 2 {
            return Err(());
        }
        let inner = &value[1..value.len() - 1];
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next().ok_or(())? {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    _ => return Err(()),
                }
            } else {
                out.push(ch);
            }
        }
        out
    } else if value.starts_with('\'') {
        if !value.ends_with('\'') || value.len() < 2 {
            return Err(());
        }
        value[1..value.len() - 1].replace("''", "'")
    } else {
        value
            .split_once(" #")
            .map_or(value, |(v, _)| v)
            .trim()
            .to_string()
    };
    if decoded.len() > MAX_FIELD
        || decoded
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err(());
    }
    Ok(Some(decoded))
}

fn parse_frontmatter(bytes: &[u8]) -> Result<std::collections::BTreeMap<String, String>, ()> {
    if bytes.len() > MAX_FILE as usize {
        return Err(());
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| ())?
        .trim_start_matches('\u{feff}');
    let mut lines = text.lines();
    if lines.next().map(|s| s.trim_end_matches('\r')) != Some("---") {
        return Err(());
    }
    let mut fields = std::collections::BTreeMap::new();
    let mut seen_keys = HashSet::new();
    let mut header_bytes = 4usize;
    let mut closed = false;
    for line in lines {
        header_bytes += line.len() + 1;
        if header_bytes > MAX_HEADER {
            return Err(());
        }
        let line = line.trim_end_matches('\r');
        if line == "---" {
            closed = true;
            break;
        }
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let (key, raw) = line.split_once(':').ok_or(())?;
        let key = key.trim();
        if !matches!(
            key,
            "id" | "project"
                | "title"
                | "workspace"
                | "stage"
                | "last_change"
                | "next_action"
                | "owner"
                | "attention"
                | "blocker"
                | "updated"
                | "codex_thread_id"
                | "opencode_session_id"
        ) {
            continue;
        }
        if !seen_keys.insert(key.to_string()) {
            return Err(());
        }
        if let Some(v) = scalar(raw)? {
            fields.insert(key.to_string(), v);
        }
    }
    if !closed {
        return Err(());
    }
    Ok(fields)
}

fn get(m: &std::collections::BTreeMap<String, String>, key: &str) -> String {
    m.get(key).cloned().unwrap_or_default()
}
fn optional(m: &std::collections::BTreeMap<String, String>, key: &str) -> Option<String> {
    m.get(key).filter(|s| !s.is_empty()).cloned()
}

#[cfg(windows)]
fn reparse(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    metadata.file_attributes() & 0x400 != 0
}
#[cfg(not(windows))]
fn reparse(_: &fs::Metadata) -> bool {
    false
}

fn files(folder: &Path, cap: usize, counts: &mut Counts) -> Vec<PathBuf> {
    let Ok(folder_meta) = fs::symlink_metadata(folder) else {
        counts.missing_dir += 1;
        return vec![];
    };
    if folder_meta.file_type().is_symlink() || reparse(&folder_meta) || !folder_meta.is_dir() {
        counts.unsafe_path += 1;
        return vec![];
    }
    let Ok(entries) = fs::read_dir(folder) else {
        counts.missing_dir += 1;
        return vec![];
    };
    let mut result = Vec::new();
    let max_entries = cap.saturating_mul(4).saturating_add(64);
    for (index, entry) in entries.enumerate() {
        if index >= max_entries {
            counts.too_large += 1;
            break;
        }
        let Ok(entry) = entry else {
            counts.malformed += 1;
            continue;
        };
        let name = entry.file_name();
        let rel = Path::new(&name);
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            counts.malformed += 1;
            continue;
        };
        if !safe_relative(rel) || meta.file_type().is_symlink() || reparse(&meta) || !meta.is_file()
        {
            counts.unsafe_path += 1;
            continue;
        }
        if rel.extension().is_none_or(|e| e != "md") {
            continue;
        }
        if meta.len() > MAX_FILE {
            counts.too_large += 1;
            continue;
        }
        if result.len() == cap {
            counts.too_large += 1;
            break;
        }
        result.push(entry.path());
    }
    result.sort();
    result
}

fn read_bounded(path: &Path) -> Result<Vec<u8>, ()> {
    let mut file = File::open(path).map_err(|_| ())?;
    let mut bytes = Vec::new();
    file.by_ref()
        .take(MAX_FILE + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    if bytes.len() > MAX_FILE as usize {
        return Err(());
    }
    Ok(bytes)
}

fn sha256_hex(value: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

fn canonical_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
            }
        })
}

fn normalized_workspace(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_FIELD || trimmed.contains('\0') {
        return None;
    }
    let replaced = trimmed.replace('/', "\\");
    let mut output = String::with_capacity(replaced.len());
    let mut previous_separator = false;
    for ch in replaced.chars() {
        let is_separator = ch == '\\';
        if is_separator && previous_separator {
            continue;
        }
        output.push(if is_separator {
            '\\'
        } else {
            ch.to_ascii_lowercase()
        });
        previous_separator = is_separator;
    }
    while output.len() > 3 && output.ends_with('\\') {
        output.pop();
    }
    Some(output)
}

fn journal_path(local_app_data: &Path, source_thread_id: &str) -> Option<PathBuf> {
    if !canonical_uuid(source_thread_id) {
        return None;
    }
    Some(
        local_app_data
            .join("opencode-bridge")
            .join("relay")
            .join("return-journal")
            .join(format!("{}.json", sha256_hex(source_thread_id))),
    )
}

/// Opens only a regular file beneath the fixed journal directory. Missing components
/// are reported distinctly so the normal no-journal case stays quiet.
fn safe_regular_file(path: &Path, max_bytes: u64) -> Result<Option<File>, ()> {
    let mut current = PathBuf::new();
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        current.push(component.as_os_str());
        let metadata = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(()),
        };
        if metadata.file_type().is_symlink() || reparse(&metadata) {
            return Err(());
        }
        let is_final = components.peek().is_none();
        if is_final {
            if !metadata.is_file() || metadata.len() > max_bytes {
                return Err(());
            }
        } else if !metadata.is_dir() {
            return Err(());
        }
    }
    File::open(path).map(Some).map_err(|_| ())
}

fn read_regular_bytes(path: &Path, max_bytes: u64) -> Result<Option<Vec<u8>>, ()> {
    let Some(mut file) = safe_regular_file(path, max_bytes)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.by_ref()
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    if bytes.len() as u64 > max_bytes {
        return Err(());
    }
    Ok(Some(bytes))
}

fn safe_journal_file(path: &Path) -> Result<Option<File>, ()> {
    safe_regular_file(path, MAX_JOURNAL_BYTES)
}

fn read_journal_bytes(path: &Path) -> Result<Option<Vec<u8>>, ()> {
    read_regular_bytes(path, MAX_JOURNAL_BYTES)
}

fn object_has_only_keys(value: &serde_json::Value, allowed: &[&str]) -> Result<(), ()> {
    let object = value.as_object().ok_or(())?;
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(());
    }
    Ok(())
}

fn wake_token(value: &serde_json::Value) -> Result<&str, ()> {
    let text = value.as_str().ok_or(())?;
    if text.is_empty()
        || text.len() > MAX_WAKE_TOKEN
        || text.contains('|')
        || text.chars().any(char::is_control)
    {
        return Err(());
    }
    Ok(text)
}

fn valid_wake_identity(identity: &str) -> bool {
    let mut fields = identity.split('|');
    let Some(provider) = fields.next() else {
        return false;
    };
    let Some(completion_id) = fields.next() else {
        return false;
    };
    let Some(binding_generation) = fields.next() else {
        return false;
    };
    let Some(job_id) = fields.next() else {
        return false;
    };
    fields.next().is_none()
        && matches!(provider, "opencode" | "codex")
        && completion_id
            .strip_prefix("completion:")
            .is_some_and(|hex| {
                hex.len() == 64
                    && hex
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
        && !binding_generation.is_empty()
        && binding_generation.len() <= MAX_WAKE_TOKEN
        && !binding_generation.chars().any(char::is_control)
        && !job_id.is_empty()
        && job_id.len() <= MAX_WAKE_TOKEN
        && !job_id.chars().any(char::is_control)
}

#[derive(Clone)]
struct WakeReceipt {
    provider: String,
    completion_id: String,
    binding_generation: String,
    job_id: String,
    workspace: Option<String>,
    session: Option<String>,
    state: String,
    noticed: bool,
    notice_id: Option<String>,
}

#[derive(Clone)]
struct WakeNotice {
    notice_id: String,
    source_id: String,
    receipts: Vec<String>,
    closed: bool,
    retryable_no_spawn: bool,
    retry_attempted: bool,
}

struct SourceWake {
    source_id: String,
    receipts: Vec<WakeReceipt>,
    notices: Vec<WakeNotice>,
}

impl SourceWake {
    fn parse(value: &serde_json::Value, expected_source: &str) -> Result<Self, ()> {
        object_has_only_keys(
            value,
            &[
                "version",
                "source_id",
                "seq",
                "receipts",
                "notices",
                "terminal_tokens",
            ],
        )?;
        if value.get("version").and_then(serde_json::Value::as_u64) != Some(1)
            || value.get("source_id").and_then(serde_json::Value::as_str) != Some(expected_source)
            || value
                .get("seq")
                .and_then(serde_json::Value::as_u64)
                .is_none()
        {
            return Err(());
        }
        let raw_receipts = value
            .get("receipts")
            .and_then(serde_json::Value::as_array)
            .ok_or(())?;
        let raw_notices = value
            .get("notices")
            .and_then(serde_json::Value::as_array)
            .ok_or(())?;
        if raw_receipts.len() > MAX_SOURCE_WAKE_RECEIPTS
            || raw_notices.len() > MAX_SOURCE_WAKE_NOTICES
        {
            return Err(());
        }

        let mut receipts = Vec::with_capacity(raw_receipts.len());
        let mut identities = HashSet::new();
        for raw in raw_receipts {
            object_has_only_keys(
                raw,
                &[
                    "provider",
                    "completion_id",
                    "binding_generation",
                    "job_id",
                    "workspace",
                    "session",
                    "seq",
                    "state",
                    "notice_id",
                    "observed_in",
                    "noticed",
                    "archive",
                ],
            )?;
            let provider = required_text(raw, "provider", 16)?;
            if !matches!(provider, "opencode" | "codex") {
                return Err(());
            }
            let completion_id = required_text(raw, "completion_id", 75)?;
            if !completion_id
                .strip_prefix("completion:")
                .is_some_and(|hex| {
                    hex.len() == 64
                        && hex
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                })
            {
                return Err(());
            }
            let binding_generation = wake_token(raw.get("binding_generation").ok_or(())?)?;
            let job_id = wake_token(raw.get("job_id").ok_or(())?)?;
            let workspace = wake_optional_metadata(raw, "workspace")?;
            let session = wake_optional_metadata(raw, "session")?;
            if raw.get("seq").and_then(serde_json::Value::as_u64).is_none() {
                return Err(());
            }
            let state = required_text(raw, "state", 16)?;
            if !matches!(state, "pending" | "acknowledged" | "archived") {
                return Err(());
            }
            let noticed = raw
                .get("noticed")
                .and_then(serde_json::Value::as_bool)
                .ok_or(())?;
            let notice_id = wake_nullable_token(raw.get("notice_id"))?;
            let _observed_in = wake_nullable_token(raw.get("observed_in"))?;
            if noticed != notice_id.is_some() {
                return Err(());
            }
            if state == "archived" {
                validate_wake_archive(raw.get("archive").ok_or(())?)?;
            } else if raw.get("archive").is_some_and(|archive| !archive.is_null()) {
                return Err(());
            }
            let identity = format!("{provider}|{completion_id}|{binding_generation}|{job_id}");
            if !identities.insert(identity) {
                return Err(());
            }
            receipts.push(WakeReceipt {
                provider: provider.to_owned(),
                completion_id: completion_id.to_owned(),
                binding_generation: binding_generation.to_owned(),
                job_id: job_id.to_owned(),
                workspace,
                session,
                state: state.to_owned(),
                noticed,
                notice_id,
            });
        }

        let mut notices = Vec::with_capacity(raw_notices.len());
        let mut notice_ids = HashSet::new();
        let mut closed_count = 0usize;
        let mut open_count = 0usize;
        for raw in raw_notices {
            object_has_only_keys(
                raw,
                &[
                    "notice_id",
                    "source_id",
                    "seq",
                    "receipts",
                    "queue_state",
                    "queue_message_id",
                    "consumed",
                    "closed",
                    "delivery_observed",
                    "retryable_no_spawn",
                    "retry_attempted",
                ],
            )?;
            let notice_id = wake_token(raw.get("notice_id").ok_or(())?)?.to_owned();
            let source_id = required_text(raw, "source_id", 36)?.to_owned();
            if source_id != expected_source || !notice_ids.insert(notice_id.clone()) {
                return Err(());
            }
            if raw.get("seq").and_then(serde_json::Value::as_u64).is_none() {
                return Err(());
            }
            let receipt_ids = raw
                .get("receipts")
                .and_then(serde_json::Value::as_array)
                .ok_or(())?;
            if receipt_ids.len() > MAX_SOURCE_WAKE_RECEIPTS {
                return Err(());
            }
            let mut notice_receipts = Vec::with_capacity(receipt_ids.len());
            let mut unique_members = HashSet::new();
            for identity in receipt_ids {
                let identity = identity.as_str().ok_or(())?;
                if identity.is_empty()
                    || identity.len() > MAX_WAKE_TOKEN * 2 + 75 + 3 + 16
                    || identity.chars().any(char::is_control)
                    || !unique_members.insert(identity.to_owned())
                    || !valid_wake_identity(identity)
                {
                    return Err(());
                }
                notice_receipts.push(identity.to_owned());
            }
            let queue_state = required_text(raw, "queue_state", 32)?;
            if !matches!(
                queue_state,
                "prepared" | "queued" | "uncertain" | "retained_manual"
            ) {
                return Err(());
            }
            if raw
                .get("consumed")
                .and_then(serde_json::Value::as_bool)
                .is_none()
            {
                return Err(());
            }
            let closed = raw
                .get("closed")
                .and_then(serde_json::Value::as_bool)
                .ok_or(())?;
            if let Some(delivery_observed) = raw.get("delivery_observed") {
                if delivery_observed.as_bool().is_none() {
                    return Err(());
                }
            }
            match raw.get("queue_message_id") {
                Some(serde_json::Value::Null) => {}
                Some(serde_json::Value::String(id)) if canonical_uuid(id) => {}
                _ => return Err(()),
            }
            if raw
                .get("retryable_no_spawn")
                .and_then(serde_json::Value::as_bool)
                .is_none()
                || raw
                    .get("retry_attempted")
                    .and_then(serde_json::Value::as_bool)
                    .is_none()
            {
                return Err(());
            }
            let retryable_no_spawn = raw["retryable_no_spawn"].as_bool().ok_or(())?;
            let retry_attempted = raw["retry_attempted"].as_bool().ok_or(())?;
            if retry_attempted && !retryable_no_spawn {
                return Err(());
            }
            if closed {
                closed_count += 1;
            } else {
                open_count += 1;
            }
            notices.push(WakeNotice {
                notice_id,
                source_id,
                receipts: notice_receipts,
                closed,
                retryable_no_spawn,
                retry_attempted,
            });
        }
        if closed_count > MAX_SOURCE_WAKE_CLOSED_NOTICES || open_count > 1 {
            return Err(());
        }
        let tokens = value
            .get("terminal_tokens")
            .and_then(serde_json::Value::as_array)
            .ok_or(())?;
        if tokens.len() > 256 {
            return Err(());
        }
        let mut unique_tokens = HashSet::new();
        for token in tokens {
            if !unique_tokens.insert(wake_token(token)?.to_owned()) {
                return Err(());
            }
        }
        Ok(Self {
            source_id: expected_source.to_owned(),
            receipts,
            notices,
        })
    }

    fn match_record(
        &self,
        provider: &str,
        completion_id: &str,
        binding_generation: &str,
        job_id: &str,
        workspace: &str,
        session: Option<&str>,
    ) -> Option<WakeMatch> {
        let session = session?;
        let matched: Vec<_> = self
            .receipts
            .iter()
            .filter(|receipt| {
                receipt.provider == provider
                    && receipt.completion_id == completion_id
                    && receipt.binding_generation == binding_generation
                    && receipt.job_id == job_id
            })
            .collect();
        let [receipt] = matched.as_slice() else {
            return None;
        };
        if receipt
            .workspace
            .as_deref()
            .and_then(normalized_workspace)
            .as_deref()
            != normalized_workspace(workspace).as_deref()
            || receipt.session.as_deref() != Some(session)
            || !receipt.noticed
        {
            return None;
        }
        let notice_id = receipt.notice_id.as_deref()?;
        let identity = format!("{provider}|{completion_id}|{binding_generation}|{job_id}");
        let matching_notices: Vec<_> = self
            .notices
            .iter()
            .filter(|notice| {
                notice.source_id == self.source_id
                    && notice
                        .receipts
                        .iter()
                        .filter(|member| *member == &identity)
                        .count()
                        == 1
            })
            .collect();
        let [notice] = matching_notices.as_slice() else {
            return None;
        };
        if notice.notice_id != notice_id {
            return None;
        }
        if receipt.state == "archived" {
            return Some(WakeMatch {
                archived: true,
                retry: None,
            });
        }
        let retry = if notice.retryable_no_spawn && notice.retry_attempted {
            Some("retry_prepared")
        } else if notice.retryable_no_spawn && !notice.retry_attempted && !notice.closed {
            Some("awaiting_retry")
        } else {
            None
        };
        Some(WakeMatch {
            archived: false,
            retry,
        })
    }
}

struct WakeMatch {
    archived: bool,
    retry: Option<&'static str>,
}

fn wake_optional_metadata(value: &serde_json::Value, key: &str) -> Result<Option<String>, ()> {
    match value.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(text))
            if text.len() <= MAX_WAKE_METADATA && !text.chars().any(char::is_control) =>
        {
            Ok(Some(text.clone()))
        }
        _ => Err(()),
    }
}

fn wake_nullable_token(value: Option<&serde_json::Value>) -> Result<Option<String>, ()> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => Ok(Some(wake_token(value)?.to_owned())),
    }
}

fn validate_wake_archive(value: &serde_json::Value) -> Result<(), ()> {
    object_has_only_keys(
        value,
        &["reason", "evidence_sha256", "archived_at", "token_sha256"],
    )?;
    if !matches!(
        required_text(value, "reason", 32)?,
        "historical_failed" | "historical_empty"
    ) {
        return Err(());
    }
    for key in ["evidence_sha256", "token_sha256"] {
        let hash = required_text(value, key, 64)?;
        if hash.len() != 64
            || !hash
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            return Err(());
        }
    }
    let archived_at = required_text(value, "archived_at", 64)?;
    if !matches!(
        archived_at.get(0..4), Some(year) if year.bytes().all(|b| b.is_ascii_digit())
    ) || !archived_at.ends_with('Z')
    {
        return Err(());
    }
    chrono::DateTime::parse_from_rfc3339(archived_at).map_err(|_| ())?;
    Ok(())
}

fn required_text<'a>(value: &'a serde_json::Value, key: &str, max: usize) -> Result<&'a str, ()> {
    let text = value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .ok_or(())?;
    if text.is_empty() || text.len() > max || text.chars().any(char::is_control) {
        return Err(());
    }
    Ok(text)
}

fn optional_text<'a>(value: &'a serde_json::Value, key: &str) -> Result<Option<&'a str>, ()> {
    match value.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(text))
            if text.len() <= MAX_FIELD && !text.chars().any(char::is_control) =>
        {
            Ok((!text.is_empty()).then_some(text.as_str()))
        }
        _ => Err(()),
    }
}

#[derive(Clone)]
struct TransferCandidate {
    dto: CoordinatorTransfer,
    sequence: u64,
    completed_sort: chrono::DateTime<chrono::FixedOffset>,
}

fn parse_journal(
    bytes: &[u8],
    source_thread_id: &str,
    project_workspace: &str,
) -> Result<Vec<CoordinatorTransfer>, ()> {
    if bytes.len() as u64 > MAX_JOURNAL_BYTES {
        return Err(());
    }
    let root: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| ())?;
    let expected_key = sha256_hex(source_thread_id);
    if root
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
        != Some(2)
        || root.get("source_key").and_then(serde_json::Value::as_str) != Some(expected_key.as_str())
    {
        return Err(());
    }
    let source_wake = root
        .get("source_wake")
        .and_then(|value| SourceWake::parse(value, source_thread_id).ok());
    let records = root
        .get("records")
        .and_then(serde_json::Value::as_array)
        .ok_or(())?;
    if records.len() > MAX_JOURNAL_RECORDS {
        return Err(());
    }
    let project_workspace = normalized_workspace(project_workspace).ok_or(())?;
    let mut latest: HashMap<(String, String, String), TransferCandidate> = HashMap::new();
    for record in records {
        if !record.is_object() {
            return Err(());
        }
        let provider = required_text(record, "provider", 16)?;
        if !matches!(provider, "codex" | "opencode") {
            return Err(());
        }
        let record_source = required_text(record, "source_task_id", 36)?;
        let workspace = required_text(record, "workspace", MAX_FIELD)?;
        let completion_id = required_text(record, "completion_id", 75)?;
        let terminal_phase = required_text(record, "terminal_phase", 16)?;
        let lifecycle = required_text(record, "lifecycle", 16)?;
        let updated_at = required_text(record, "updated_at", 64)?;
        let completed_at = required_text(record, "completed_at", 64)?;
        let binding_generation = wake_token(record.get("binding_generation").ok_or(())?)?;
        let job_id = wake_token(record.get("job_id").ok_or(())?)?;
        let sequence = record
            .get("sequence")
            .and_then(serde_json::Value::as_u64)
            .ok_or(())?;
        let terminal_evidence = optional_text(record, "terminal_evidence")?;
        let agent_id = optional_text(record, "agent_id")?;
        let session_raw = optional_text(record, "session_id")?;
        if !completion_id
            .strip_prefix("completion:")
            .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
            || !matches!(terminal_phase, "completed" | "failed" | "cancelled")
            || !matches!(
                lifecycle,
                "received"
                    | "waiting"
                    | "launching"
                    | "running"
                    | "finished"
                    | "failed"
                    | "uncertain"
            )
        {
            return Err(());
        }
        chrono::DateTime::parse_from_rfc3339(updated_at).map_err(|_| ())?;
        let completed_sort = chrono::DateTime::parse_from_rfc3339(completed_at).map_err(|_| ())?;
        if record_source != source_thread_id
            || normalized_workspace(workspace).as_deref() != Some(project_workspace.as_str())
        {
            continue;
        }
        let state = match lifecycle {
            "finished" if terminal_evidence == Some("source_pickup_accepted") => "accepted",
            "finished" | "received" => "return_pending",
            "failed" | "uncertain" => "delivery_uncertain",
            "waiting" => "retry_waiting",
            "launching" | "running" => "working",
            _ => return Err(()),
        };
        if session_raw.is_some_and(|id| {
            !id.strip_prefix("session:").is_some_and(|hash| {
                hash.len() == 64
                    && hash
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
        }) {
            return Err(());
        }
        let session_id = session_raw.map(str::to_owned);
        let wake_match = source_wake.as_ref().and_then(|wake| {
            wake.match_record(
                provider,
                completion_id,
                binding_generation,
                job_id,
                workspace,
                session_raw,
            )
        });
        if wake_match.as_ref().is_some_and(|matched| matched.archived) {
            continue;
        }
        let dedup_key = (
            provider.to_owned(),
            session_id.clone().unwrap_or_default(),
            completion_id.to_owned(),
        );
        let candidate = TransferCandidate {
            dto: CoordinatorTransfer {
                provider: provider.to_owned(),
                source_thread_id: source_thread_id.to_owned(),
                agent_id: agent_id.map(str::to_owned),
                session_id,
                completion_id: completion_id.to_owned(),
                terminal_phase: terminal_phase.to_owned(),
                completed_at: completed_at.to_owned(),
                updated_at: updated_at.to_owned(),
                state: state.to_owned(),
                source_wake_retry: wake_match.and_then(|matched| matched.retry.map(str::to_owned)),
                terminal_recovery: None,
            },
            sequence,
            completed_sort,
        };
        let replace = latest.get(&dedup_key).is_none_or(|previous| {
            (candidate.sequence, candidate.updated_sort())
                > (previous.sequence, previous.updated_sort())
        });
        if replace {
            latest.insert(dedup_key, candidate);
        }
    }
    let mut candidates: Vec<_> = latest.into_values().collect();
    candidates.sort_by(|a, b| {
        b.completed_sort
            .cmp(&a.completed_sort)
            .then_with(|| b.sequence.cmp(&a.sequence))
    });
    let mut per_identity: HashMap<(String, String), usize> = HashMap::new();
    let mut result = Vec::new();
    for candidate in candidates {
        if result.len() == 3 {
            break;
        }
        let identity = (
            candidate.dto.provider.clone(),
            candidate.dto.session_id.clone().unwrap_or_default(),
        );
        let count = per_identity.entry(identity).or_default();
        if *count < MAX_TRANSFERS_PER_PROVIDER_SESSION {
            result.push(candidate.dto);
            *count += 1;
        }
    }
    Ok(result)
}

impl TransferCandidate {
    fn updated_sort(&self) -> chrono::DateTime<chrono::FixedOffset> {
        chrono::DateTime::parse_from_rfc3339(&self.dto.updated_at).expect("validated timestamp")
    }
}

fn project_transfers(
    project: &Project,
    local_app_data: Option<&Path>,
) -> Result<Vec<CoordinatorTransfer>, ()> {
    let Some(source_thread_id) = project.codex_thread_id.as_deref() else {
        return Ok(vec![]);
    };
    if !canonical_uuid(source_thread_id) || normalized_workspace(&project.workspace).is_none() {
        return Ok(vec![]);
    }
    let Some(path) = local_app_data.and_then(|root| journal_path(root, source_thread_id)) else {
        return Ok(vec![]);
    };
    let Some(bytes) = read_journal_bytes(&path)? else {
        return Ok(vec![]);
    };
    let mut transfers = parse_journal(&bytes, source_thread_id, &project.workspace)?;
    for transfer in &mut transfers {
        transfer.terminal_recovery =
            local_app_data.and_then(|root| read_terminal_recovery(root, transfer).ok().flatten());
    }
    Ok(transfers)
}

fn terminal_recovery_path(local_app_data: &Path, completion_id: &str) -> Option<PathBuf> {
    let digest = completion_id.strip_prefix("completion:")?;
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    Some(
        local_app_data
            .join(APP_DATA_FOLDER)
            .join("coordinator-recoveries")
            .join(format!("{digest}.json")),
    )
}

fn opaque_identity_matches(value: &str, prefix: &str) -> bool {
    value.strip_prefix(prefix).is_some_and(|digest| {
        digest.len() == 64
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

fn read_terminal_recovery(
    local_app_data: &Path,
    transfer: &CoordinatorTransfer,
) -> Result<Option<String>, ()> {
    if transfer.provider != "opencode" || transfer.terminal_phase != "completed" {
        return Ok(None);
    }
    let Some(session_id) = transfer.session_id.as_deref() else {
        return Ok(None);
    };
    let Some(agent_id) = transfer.agent_id.as_deref() else {
        return Ok(None);
    };
    if !opaque_identity_matches(session_id, "session:")
        || !opaque_identity_matches(agent_id, "root:")
        || agent_id.strip_prefix("root:") != session_id.strip_prefix("session:")
    {
        return Ok(None);
    }
    let Some(path) = terminal_recovery_path(local_app_data, &transfer.completion_id) else {
        return Ok(None);
    };
    let Some(bytes) = read_regular_bytes(&path, MAX_RECOVERY_BYTES)? else {
        return Ok(None);
    };
    let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| ())?;
    if object_has_only_keys(
        &value,
        &[
            "schema_version",
            "provider",
            "completion_id",
            "session_id",
            "agent_id",
            "completed_at",
            "observed_at",
            "kind",
        ],
    )
    .is_err()
        || value
            .get("schema_version")
            .and_then(serde_json::Value::as_u64)
            != Some(1)
    {
        return Ok(None);
    }
    let matches = required_text(&value, "provider", 16).ok() == Some("opencode")
        && required_text(&value, "completion_id", 75).ok() == Some(transfer.completion_id.as_str())
        && required_text(&value, "session_id", MAX_FIELD).ok() == Some(session_id)
        && required_text(&value, "agent_id", MAX_FIELD).ok() == Some(agent_id)
        && required_text(&value, "completed_at", 64).ok() == Some(transfer.completed_at.as_str())
        && required_text(&value, "kind", 64).ok() == Some("terminal_signal_recovered");
    let Some(observed_at) = value.get("observed_at").and_then(serde_json::Value::as_str) else {
        return Ok(None);
    };
    if observed_at.is_empty() || observed_at.len() > 64 || observed_at.chars().any(char::is_control)
    {
        return Ok(None);
    }
    let Ok(observed_at) = chrono::DateTime::parse_from_rfc3339(observed_at) else {
        return Ok(None);
    };
    let Ok(completed_at) = chrono::DateTime::parse_from_rfc3339(&transfer.completed_at) else {
        return Ok(None);
    };
    if observed_at < completed_at {
        return Ok(None);
    }
    if !matches {
        return Ok(None);
    }
    Ok(Some("terminal_signal_recovered".to_owned()))
}

pub(crate) fn root_has_no_reparse_components(root: &Path) -> bool {
    let mut current = PathBuf::new();
    for component in root.components() {
        current.push(component.as_os_str());
        let Ok(metadata) = fs::symlink_metadata(&current) else {
            return true;
        };
        if metadata.file_type().is_symlink() || reparse(&metadata) || !metadata.is_dir() {
            return false;
        }
    }
    true
}

fn read_cards(root: &Path, counts: &mut Counts) -> (Vec<Project>, Vec<(String, Task)>) {
    let mut projects = Vec::new();
    let mut seen = HashSet::new();
    for path in files(&root.join("projects"), MAX_PROJECTS, counts) {
        let Ok(raw) = read_bounded(&path) else {
            counts.malformed += 1;
            continue;
        };
        let Ok(m) = parse_frontmatter(&raw) else {
            counts.malformed += 1;
            continue;
        };
        let id = get(&m, "id");
        let key = get(&m, "project");
        if id.is_empty() || key.is_empty() || !seen.insert(id.clone()) {
            counts.duplicate += 1;
            continue;
        }
        projects.push(Project {
            id,
            project: key,
            title: get(&m, "title"),
            workspace: get(&m, "workspace"),
            stage: get(&m, "stage"),
            last_change: get(&m, "last_change"),
            next_action: get(&m, "next_action"),
            owner: get(&m, "owner"),
            attention: get(&m, "attention"),
            blocker: get(&m, "blocker"),
            updated: get(&m, "updated"),
            source_path: path.to_string_lossy().into_owned(),
            codex_thread_id: optional(&m, "codex_thread_id"),
            opencode_session_id: optional(&m, "opencode_session_id"),
            coordinator_transfers: vec![],
            tasks: vec![],
        });
    }
    let mut tasks = Vec::new();
    let mut task_ids = HashSet::new();
    for path in files(&root.join("tasks"), MAX_TASKS, counts) {
        let Ok(raw) = read_bounded(&path) else {
            counts.malformed += 1;
            continue;
        };
        let Ok(m) = parse_frontmatter(&raw) else {
            counts.malformed += 1;
            continue;
        };
        let id = get(&m, "id");
        let project = get(&m, "project");
        if id.is_empty() || !task_ids.insert(id.clone()) {
            counts.duplicate += 1;
            continue;
        }
        let stage = get(&m, "stage");
        if stage.eq_ignore_ascii_case("done") {
            continue;
        }
        tasks.push((
            project,
            Task {
                id,
                title: get(&m, "title"),
                stage,
                owner: get(&m, "owner"),
                attention: get(&m, "attention"),
                next_action: get(&m, "next_action"),
                blocker: get(&m, "blocker"),
                updated: get(&m, "updated"),
                source_path: path.to_string_lossy().into_owned(),
                codex_thread_id: optional(&m, "codex_thread_id"),
                opencode_session_id: optional(&m, "opencode_session_id"),
            },
        ));
    }
    (projects, tasks)
}

fn diagnostic(code: &str, count: usize, out: &mut Vec<Diagnostic>) {
    if count > 0 {
        out.push(Diagnostic {
            code: code.into(),
            count,
        });
    }
}

fn read_overview(root: PathBuf) -> ProjectOverview {
    let mut counts = Counts::default();
    let (mut projects, tasks) = if root_has_no_reparse_components(&root) {
        read_cards(&root, &mut counts)
    } else {
        counts.unsafe_path += 1;
        (vec![], vec![])
    };
    let local_app_data = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    for project in &mut projects {
        match project_transfers(project, local_app_data.as_deref()) {
            Ok(transfers) => project.coordinator_transfers = transfers,
            Err(()) => counts.journal_invalid += 1,
        }
    }
    let mut project_keys: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, project) in projects.iter().enumerate() {
        project_keys
            .entry(project.project.clone())
            .or_default()
            .push(index);
    }
    for (key, task) in tasks {
        if let Some(indices) = project_keys.get(&key) {
            for index in indices {
                projects[*index].tasks.push(task.clone());
            }
        }
    }
    let read_at = chrono::Utc::now().to_rfc3339();
    let mut diagnostics = Vec::new();
    diagnostic("malformed_card", counts.malformed, &mut diagnostics);
    diagnostic(
        "duplicate_or_missing_id",
        counts.duplicate,
        &mut diagnostics,
    );
    diagnostic(
        "file_limit_or_too_large",
        counts.too_large,
        &mut diagnostics,
    );
    diagnostic("unsafe_path", counts.unsafe_path, &mut diagnostics);
    diagnostic(
        "coordinator_transfer_journal_invalid",
        counts.journal_invalid,
        &mut diagnostics,
    );
    diagnostic(
        "source_directory_unavailable",
        counts.missing_dir,
        &mut diagnostics,
    );
    ProjectOverview {
        schema_version: 1,
        read_at,
        projects,
        diagnostics,
    }
}

pub(crate) fn source_root() -> Result<PathBuf, String> {
    let profile =
        std::env::var_os("USERPROFILE").ok_or_else(|| "user_profile_unavailable".to_string())?;
    let root = PathBuf::from(profile)
        .join("Documents")
        .join("Obsidian")
        .join("_control");
    if !safe_relative(Path::new("Documents/Obsidian/_control")) {
        return Err("invalid_source_path".into());
    }
    Ok(root)
}

pub(crate) fn watch_paths() -> Result<Vec<PathBuf>, String> {
    let root = source_root()?;
    if !root_has_no_reparse_components(&root) {
        return Err("unsafe_source_path".into());
    }
    let local_app_data = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    Ok(overview_watch_paths(&root, local_app_data.as_deref()))
}

fn overview_watch_paths(root: &Path, local_app_data: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = vec![root.join("projects"), root.join("tasks")];
    if let Some(local_app_data) = local_app_data {
        paths.push(
            local_app_data
                .join("opencode-bridge")
                .join("relay")
                .join("return-journal"),
        );
        paths.push(
            local_app_data
                .join(APP_DATA_FOLDER)
                .join("coordinator-recoveries"),
        );
    }
    paths
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn get_project_overview() -> Result<ProjectOverview, String> {
    let root = source_root()?;
    tokio::task::spawn_blocking(move || read_overview(root))
        .await
        .map_err(|_| "project_overview_worker_failed".to_string())
}

pub fn run_project_overview_check_only() -> i32 {
    let Ok(root) = source_root() else {
        return 2;
    };
    if serde_json::to_writer(std::io::stdout(), &read_overview(root)).is_err() {
        return 3;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const TRANSFER_THREAD: &str = "01a00000-0000-7000-8000-000000000001";

    fn transfer_record(
        completion: &str,
        sequence: u64,
        lifecycle: &str,
        evidence: Option<&str>,
        completed_at: &str,
    ) -> Value {
        json!({
            "provider": "opencode",
            "source_task_id": TRANSFER_THREAD,
            "completion_id": format!("completion:{}", "a".repeat(64)),
            "binding_generation": completion,
            "job_id": format!("job-{completion}"),
            "terminal_phase": "completed",
            "workspace": "C:/Demo/Project",
            "session_id": format!("session:{}", "b".repeat(64)),
            "agent_id": format!("root:{}", "b".repeat(64)),
            "lifecycle": lifecycle,
            "terminal_evidence": evidence,
            "completed_at": completed_at,
            "updated_at": "2026-11-07T08:12:00Z",
            "sequence": sequence,
            "prompt": "private prompt",
            "command": "private command"
        })
    }

    fn transfer_journal(records: Vec<Value>) -> Value {
        json!({
            "schema_version": 2,
            "source_key": sha256_hex(TRANSFER_THREAD),
            "next_sequence": 99,
            "records": records,
            "pending_drain": [],
            "status_outbox": [],
            "source_wake": { "prompt": "must not be serialized" }
        })
    }

    fn transfer_bytes(records: Vec<Value>) -> Vec<u8> {
        serde_json::to_vec(&transfer_journal(records)).unwrap()
    }

    fn wake_for_record(
        record: &Value,
        receipt_state: &str,
        retryable_no_spawn: bool,
        retry_attempted: bool,
        closed: bool,
    ) -> Value {
        let identity = format!(
            "{}|{}|{}|{}",
            record["provider"].as_str().unwrap(),
            record["completion_id"].as_str().unwrap(),
            record["binding_generation"].as_str().unwrap(),
            record["job_id"].as_str().unwrap(),
        );
        let notice_id = "notice-test";
        let mut receipt = json!({
            "provider": record["provider"],
            "completion_id": record["completion_id"],
            "binding_generation": record["binding_generation"],
            "job_id": record["job_id"],
            "workspace": record["workspace"],
            "session": record["session_id"],
            "seq": 1,
            "state": receipt_state,
            "notice_id": notice_id,
            "observed_in": if closed { json!(notice_id) } else { Value::Null },
            "noticed": true
        });
        if receipt_state == "archived" {
            receipt["archive"] = json!({
                "reason": "historical_failed",
                "evidence_sha256": "c".repeat(64),
                "archived_at": "2026-11-07T08:12:00Z",
                "token_sha256": "d".repeat(64)
            });
        }
        json!({
            "version": 1,
            "source_id": record["source_task_id"],
            "seq": 1,
            "receipts": [receipt],
            "notices": [{
                "notice_id": notice_id,
                "source_id": record["source_task_id"],
                "seq": 1,
                "receipts": [identity],
                "queue_state": if closed { "queued" } else { "retained_manual" },
                "queue_message_id": null,
                "consumed": closed,
                "closed": closed,
                "delivery_observed": closed,
                "retryable_no_spawn": retryable_no_spawn,
                "retry_attempted": retry_attempted
            }],
            "terminal_tokens": []
        })
    }

    fn transfer_bytes_with_wake(record: Value, wake: Value) -> Vec<u8> {
        let mut journal = transfer_journal(vec![record]);
        journal["source_wake"] = wake;
        serde_json::to_vec(&journal).unwrap()
    }

    fn terminal_recovery_value(transfer: &CoordinatorTransfer) -> Value {
        json!({
            "schema_version": 1,
            "provider": "opencode",
            "completion_id": transfer.completion_id,
            "session_id": transfer.session_id,
            "agent_id": transfer.agent_id,
            "completed_at": transfer.completed_at,
            "observed_at": "2026-11-07T08:11:14.163Z",
            "kind": "terminal_signal_recovered"
        })
    }

    fn project_for_transfers() -> Project {
        Project {
            id: "project-test".into(),
            project: "test".into(),
            title: "Test".into(),
            workspace: "C:\\Demo\\Project".into(),
            stage: String::new(),
            last_change: String::new(),
            next_action: String::new(),
            owner: String::new(),
            attention: String::new(),
            blocker: String::new(),
            updated: String::new(),
            source_path: String::new(),
            codex_thread_id: Some(TRANSFER_THREAD.into()),
            opencode_session_id: None,
            coordinator_transfers: vec![],
            tasks: vec![],
        }
    }

    fn temp_data_root(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "petcrew-{label}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ))
    }

    fn write_transfer_journal(root: &Path, record: Value) {
        let path = journal_path(root, TRANSFER_THREAD).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, transfer_bytes(vec![record])).unwrap();
    }

    fn write_recovery_file(root: &Path, transfer: &CoordinatorTransfer, value: &Value) -> PathBuf {
        let path = terminal_recovery_path(root, &transfer.completion_id).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, serde_json::to_vec(value).unwrap()).unwrap();
        path
    }

    #[test]
    fn parses_bom_crlf_quoted_scalars_and_ignores_body_unknowns() {
        let raw = b"\xef\xbb\xbf---\r\nid: p1\r\nproject: demo\r\ntitle: \"A \\\"quote\\\"\"\r\nunknown: secret\r\n---\r\nbody: prompt\r\n";
        let m = parse_frontmatter(raw).unwrap();
        assert_eq!(m["title"], "A \"quote\"");
        assert!(!m.contains_key("unknown"));
        assert!(!m.contains_key("body"));
    }
    #[test]
    fn rejects_malformed_and_duplicate_fields() {
        assert!(parse_frontmatter(b"---\nid: x\nid: y\n---\n").is_err());
        assert!(parse_frontmatter(b"---\nid:\nid: y\n---\n").is_err());
        assert!(parse_frontmatter(b"---\nbroken\n---\n").is_err());
    }
    #[test]
    fn enforces_header_and_field_bounds() {
        assert!(parse_frontmatter(
            format!("---\ntitle: {}\n---\n", "x".repeat(MAX_FIELD + 1)).as_bytes()
        )
        .is_err());
        assert!(
            parse_frontmatter(format!("---\n{}\n---\n", "#".repeat(MAX_HEADER)).as_bytes())
                .is_err()
        );
        assert!(!safe_relative(Path::new("../escape")));
        assert!(safe_relative(Path::new("projects/card.md")));
    }
    #[test]
    fn excludes_done_tasks_and_attaches_explicit_project_key() {
        let base =
            std::env::temp_dir().join(format!("petcrew-project-overview-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("projects")).unwrap();
        fs::create_dir_all(base.join("tasks")).unwrap();
        fs::write(
            base.join("projects/p.md"),
            "---\nid: p\nproject: alpha\ntitle: A\n---\nsecret body\n",
        )
        .unwrap();
        fs::write(
            base.join("tasks/t.md"),
            "---\nid: t\nproject: alpha\ntitle: T\nstage: active\n---\nsecret\n",
        )
        .unwrap();
        fs::write(
            base.join("tasks/d.md"),
            "---\nid: d\nproject: alpha\nstage: done\n---\n",
        )
        .unwrap();
        let (projects, tasks) = read_cards(&base, &mut Counts::default());
        assert_eq!(projects.len(), 1);
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].0, "alpha");
        assert!(!projects[0].title.contains("secret"));
        let serialized = serde_json::to_string(&read_overview(base.clone())).unwrap();
        assert!(!serialized.contains("secret body"));
        assert!(!serialized.contains("prompt"));
        let _ = fs::remove_dir_all(base);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_source_directory() {
        use std::os::unix::fs::symlink;
        let base =
            std::env::temp_dir().join(format!("petcrew-overview-link-{}", std::process::id()));
        let outside =
            std::env::temp_dir().join(format!("petcrew-overview-outside-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&outside);
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(outside.join("projects")).unwrap();
        fs::create_dir_all(outside.join("tasks")).unwrap();
        fs::write(
            outside.join("projects/x.md"),
            "---\nid: x\nproject: x\n---\n",
        )
        .unwrap();
        symlink(outside.join("projects"), base.join("projects")).unwrap();
        fs::create_dir_all(base.join("tasks")).unwrap();
        let mut counts = Counts::default();
        let (projects, _) = read_cards(&base, &mut counts);
        assert!(projects.is_empty());
        assert_eq!(counts.unsafe_path, 1);
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn projects_exact_matches_and_deduplicates_generations_by_sequence() {
        let mut accepted = transfer_record(
            "generation-1",
            10,
            "finished",
            Some("source_pickup_accepted"),
            "2026-11-07T08:10:00Z",
        );
        accepted["completion_id"] = json!(format!("completion:{}", "c".repeat(64)));
        let mut failed_new_generation = accepted.clone();
        failed_new_generation["binding_generation"] = json!("generation-2");
        failed_new_generation["sequence"] = json!(11);
        failed_new_generation["lifecycle"] = json!("failed");
        failed_new_generation["terminal_phase"] = json!("failed");
        failed_new_generation["completed_at"] = json!("2026-11-07T08:11:00Z");
        let mut other_source =
            transfer_record("other-source", 12, "finished", None, "2026-11-07T09:00:00Z");
        other_source["source_task_id"] = json!("01a00000-0000-7000-8000-000000000099");
        let mut other_workspace = transfer_record(
            "other-workspace",
            13,
            "finished",
            None,
            "2026-11-07T09:01:00Z",
        );
        other_workspace["workspace"] = json!("C:/Demo/Elsewhere");
        let pending = transfer_record("pending", 14, "waiting", None, "2026-11-07T08:09:00Z");
        let result = parse_journal(
            &transfer_bytes(vec![
                accepted,
                failed_new_generation,
                other_source,
                other_workspace,
                pending,
            ]),
            TRANSFER_THREAD,
            "c:\\Demo\\project\\",
        )
        .unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].state, "delivery_uncertain");
        assert_eq!(result[0].terminal_phase, "failed");
        assert_eq!(result[0].completed_at, "2026-11-07T08:11:00Z");
        assert_eq!(result[1].state, "retry_waiting");
        assert_eq!(
            result[0].session_id.as_deref(),
            Some(format!("session:{}", "b".repeat(64)).as_str())
        );
    }

    #[test]
    fn source_wake_retry_requires_unique_full_identity_and_notice_membership() {
        let mut record = transfer_record(
            "generation-a",
            1,
            "finished",
            Some("source_pickup_accepted"),
            "2026-11-07T08:10:00Z",
        );
        record["completion_id"] = json!(format!("completion:{}", "e".repeat(64)));

        let prepared = parse_journal(
            &transfer_bytes_with_wake(
                record.clone(),
                wake_for_record(&record, "acknowledged", true, true, true),
            ),
            TRANSFER_THREAD,
            "C:\\Demo\\Project",
        )
        .unwrap();
        assert_eq!(prepared.len(), 1);
        assert_eq!(
            prepared[0].source_wake_retry.as_deref(),
            Some("retry_prepared")
        );
        assert_eq!(prepared[0].state, "accepted");

        let awaiting = parse_journal(
            &transfer_bytes_with_wake(
                record.clone(),
                wake_for_record(&record, "pending", true, false, false),
            ),
            TRANSFER_THREAD,
            "C:\\Demo\\Project",
        )
        .unwrap();
        assert_eq!(
            awaiting[0].source_wake_retry.as_deref(),
            Some("awaiting_retry")
        );

        let closed_unattempted = parse_journal(
            &transfer_bytes_with_wake(
                record.clone(),
                wake_for_record(&record, "acknowledged", true, false, true),
            ),
            TRANSFER_THREAD,
            "C:\\Demo\\Project",
        )
        .unwrap();
        assert_eq!(closed_unattempted[0].source_wake_retry, None);

        let ordinary = parse_journal(
            &transfer_bytes_with_wake(
                record.clone(),
                wake_for_record(&record, "acknowledged", false, false, true),
            ),
            TRANSFER_THREAD,
            "C:\\Demo\\Project",
        )
        .unwrap();
        assert_eq!(ordinary[0].source_wake_retry, None);
        let mut legacy_journal = transfer_journal(vec![record.clone()]);
        legacy_journal
            .as_object_mut()
            .unwrap()
            .remove("source_wake");
        let legacy = parse_journal(
            &serde_json::to_vec(&legacy_journal).unwrap(),
            TRANSFER_THREAD,
            "C:\\Demo\\Project",
        )
        .unwrap();
        assert_eq!(legacy.len(), 1);
        assert_eq!(legacy[0].state, "accepted");
        assert_eq!(legacy[0].source_wake_retry, None);

        for (path, value) in [
            ("receipts[0].provider", json!("codex")),
            (
                "receipts[0].completion_id",
                json!(format!("completion:{}", "f".repeat(64))),
            ),
            (
                "receipts[0].binding_generation",
                json!("foreign-generation"),
            ),
            ("receipts[0].job_id", json!("foreign-job")),
            ("receipts[0].workspace", json!("C:/Demo/Elsewhere")),
            (
                "receipts[0].session",
                json!(format!("session:{}", "c".repeat(64))),
            ),
        ] {
            let mut wake = wake_for_record(&record, "acknowledged", true, true, true);
            wake["receipts"][0][path.split('.').nth(1).unwrap()] = value;
            let result = parse_journal(
                &transfer_bytes_with_wake(record.clone(), wake),
                TRANSFER_THREAD,
                "C:\\Demo\\Project",
            )
            .unwrap();
            assert_eq!(result.len(), 1, "{path}");
            assert_eq!(result[0].source_wake_retry, None, "{path}");
            assert_eq!(result[0].state, "accepted", "{path}");
        }

        let mut wrong_member = wake_for_record(&record, "acknowledged", true, true, true);
        wrong_member["notices"][0]["receipts"] = json!(["opencode|foreign"]);
        let result = parse_journal(
            &transfer_bytes_with_wake(record.clone(), wrong_member),
            TRANSFER_THREAD,
            "C:\\Demo\\Project",
        )
        .unwrap();
        assert_eq!(result[0].source_wake_retry, None);

        let mut foreign_source = wake_for_record(&record, "acknowledged", true, true, true);
        foreign_source["source_id"] = json!("01a00000-0000-7000-8000-000000000099");
        let result = parse_journal(
            &transfer_bytes_with_wake(record.clone(), foreign_source),
            TRANSFER_THREAD,
            "C:\\Demo\\Project",
        )
        .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].state, "accepted");
        assert_eq!(result[0].source_wake_retry, None);

        let mut wrong_notice_source = wake_for_record(&record, "acknowledged", true, true, true);
        wrong_notice_source["notices"][0]["source_id"] =
            json!("01a00000-0000-7000-8000-000000000099");
        let result = parse_journal(
            &transfer_bytes_with_wake(record.clone(), wrong_notice_source),
            TRANSFER_THREAD,
            "C:\\Demo\\Project",
        )
        .unwrap();
        assert_eq!(result[0].source_wake_retry, None);

        let mut ambiguous_notice = wake_for_record(&record, "acknowledged", true, true, true);
        let mut duplicate_notice = ambiguous_notice["notices"][0].clone();
        duplicate_notice["notice_id"] = json!("notice-ambiguous");
        ambiguous_notice["notices"]
            .as_array_mut()
            .unwrap()
            .push(duplicate_notice);
        let result = parse_journal(
            &transfer_bytes_with_wake(record.clone(), ambiguous_notice),
            TRANSFER_THREAD,
            "C:\\Demo\\Project",
        )
        .unwrap();
        assert_eq!(result[0].source_wake_retry, None);

        let mut malformed_flags = wake_for_record(&record, "acknowledged", true, true, true);
        malformed_flags["notices"][0]["retry_attempted"] = json!("yes");
        let result = parse_journal(
            &transfer_bytes_with_wake(record, malformed_flags),
            TRANSFER_THREAD,
            "C:\\Demo\\Project",
        )
        .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].state, "accepted");
        assert_eq!(result[0].source_wake_retry, None);
    }

    #[test]
    fn exact_archived_source_wake_receipt_suppresses_only_its_joined_transfer() {
        let mut record = transfer_record(
            "generation-archive",
            1,
            "finished",
            Some("source_pickup_accepted"),
            "2026-11-07T08:10:00Z",
        );
        record["completion_id"] = json!(format!("completion:{}", "d".repeat(64)));
        let archived = parse_journal(
            &transfer_bytes_with_wake(
                record.clone(),
                wake_for_record(&record, "archived", false, false, true),
            ),
            TRANSFER_THREAD,
            "C:\\Demo\\Project",
        )
        .unwrap();
        assert!(archived.is_empty());

        let mut mismatched = wake_for_record(&record, "archived", false, false, true);
        mismatched["receipts"][0]["session"] = json!(format!("session:{}", "c".repeat(64)));
        let preserved = parse_journal(
            &transfer_bytes_with_wake(record, mismatched),
            TRANSFER_THREAD,
            "C:\\Demo\\Project",
        )
        .unwrap();
        assert_eq!(preserved.len(), 1);
        assert_eq!(preserved[0].state, "accepted");
    }

    #[test]
    fn terminal_recovery_requires_exact_receipt_and_keeps_transfer_outcome() {
        let root = temp_data_root("terminal-recovery");
        let mut accepted_record = transfer_record(
            "generation-recovery",
            1,
            "finished",
            Some("source_pickup_accepted"),
            "2026-11-07T08:11:13.183Z",
        );
        accepted_record["completion_id"] = json!(format!("completion:{}", "a".repeat(64)));
        write_transfer_journal(&root, accepted_record.clone());
        let project = project_for_transfers();
        let canonical = project_transfers(&project, Some(&root)).unwrap();
        assert_eq!(canonical.len(), 1);
        assert_eq!(canonical[0].state, "accepted");
        let valid = terminal_recovery_value(&canonical[0]);
        let recovery_path = write_recovery_file(&root, &canonical[0], &valid);
        let recovered = project_transfers(&project, Some(&root)).unwrap();
        assert_eq!(recovered[0].state, "accepted");
        assert_eq!(
            recovered[0].terminal_recovery.as_deref(),
            Some("terminal_signal_recovered")
        );
        let serialized = serde_json::to_string(&recovered).unwrap();
        assert!(!serialized.contains("observed_at"));
        assert!(!serialized.contains("private payload"));

        for (field, replacement) in [
            ("schema_version", json!(2)),
            ("provider", json!("codex")),
            (
                "completion_id",
                json!(format!("completion:{}", "b".repeat(64))),
            ),
            ("session_id", json!(format!("session:{}", "c".repeat(64)))),
            ("agent_id", json!(format!("root:{}", "c".repeat(64)))),
            ("completed_at", json!("2026-11-07T08:11:14.163Z")),
            ("observed_at", json!("not-rfc3339")),
            ("observed_at", json!("2026-11-07T08:11:12.000Z")),
            ("kind", json!("ordinary_completion")),
        ] {
            let mut value = valid.clone();
            value[field] = replacement;
            fs::write(&recovery_path, serde_json::to_vec(&value).unwrap()).unwrap();
            let result = project_transfers(&project, Some(&root)).unwrap();
            assert_eq!(result[0].state, "accepted", "{field}");
            assert_eq!(result[0].terminal_recovery, None, "{field}");
        }

        let mut with_raw_payload = valid.clone();
        with_raw_payload["prompt"] = json!("private payload");
        fs::write(
            &recovery_path,
            serde_json::to_vec(&with_raw_payload).unwrap(),
        )
        .unwrap();
        let result = project_transfers(&project, Some(&root)).unwrap();
        assert_eq!(result[0].terminal_recovery, None);
        assert!(!serde_json::to_string(&result)
            .unwrap()
            .contains("private payload"));

        for (field, value) in [
            ("provider", json!("codex")),
            ("terminal_phase", json!("failed")),
        ] {
            let mut altered_record = accepted_record.clone();
            altered_record[field] = value;
            write_transfer_journal(&root, altered_record);
            let canonical = project_transfers(&project, Some(&root)).unwrap();
            assert_eq!(canonical.len(), 1, "{field}");
            let receipt = terminal_recovery_value(&canonical[0]);
            write_recovery_file(&root, &canonical[0], &receipt);
            let result = project_transfers(&project, Some(&root)).unwrap();
            assert_eq!(result[0].state, "accepted", "{field}");
            assert_eq!(result[0].terminal_recovery, None, "{field}");
        }

        fs::remove_file(&recovery_path).unwrap();
        let absent = project_transfers(&project, Some(&root)).unwrap();
        assert_eq!(absent[0].state, "accepted");
        assert_eq!(absent[0].terminal_recovery, None);

        let mut pending_record = transfer_record(
            "generation-pending",
            2,
            "waiting",
            None,
            "2026-11-07T08:11:13.183Z",
        );
        pending_record["completion_id"] = json!(format!("completion:{}", "b".repeat(64)));
        write_transfer_journal(&root, pending_record);
        let pending = project_transfers(&project, Some(&root)).unwrap();
        assert_eq!(pending[0].state, "retry_waiting");
        let pending_value = terminal_recovery_value(&pending[0]);
        write_recovery_file(&root, &pending[0], &pending_value);
        let pending_recovered = project_transfers(&project, Some(&root)).unwrap();
        assert_eq!(pending_recovered[0].state, "retry_waiting");
        assert_eq!(
            pending_recovered[0].terminal_recovery.as_deref(),
            Some("terminal_signal_recovered")
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn reads_synthetic_adapter_writer_fixture_from_exact_digest_path() {
        const WRITER_RECEIPT: &[u8] = br#"{
  "schema_version": 1,
  "provider": "opencode",
  "completion_id": "completion:6b767fa121ae1169df13c704d4954014c84de137284b0d4e4dc39331c1ad4077",
  "session_id": "session:e71f97be18255da65b2df2d3f9fa58213e7b735c27f5dd95443c5c126699e4fe",
  "agent_id": "root:e71f97be18255da65b2df2d3f9fa58213e7b735c27f5dd95443c5c126699e4fe",
  "completed_at": "2026-11-08T21:00:00.000Z",
  "observed_at": "2026-11-08T21:00:05.000Z",
  "kind": "terminal_signal_recovered"
}"#;
        let root = temp_data_root("adapter-writer-fixture");
        let mut record = transfer_record(
            "generation-fixture",
            1,
            "finished",
            Some("source_pickup_accepted"),
            "2026-11-08T21:00:00.000Z",
        );
        record["completion_id"] =
            json!("completion:6b767fa121ae1169df13c704d4954014c84de137284b0d4e4dc39331c1ad4077");
        record["session_id"] =
            json!("session:e71f97be18255da65b2df2d3f9fa58213e7b735c27f5dd95443c5c126699e4fe");
        record["agent_id"] =
            json!("root:e71f97be18255da65b2df2d3f9fa58213e7b735c27f5dd95443c5c126699e4fe");
        write_transfer_journal(&root, record);
        let recovery_path = terminal_recovery_path(
            &root,
            "completion:6b767fa121ae1169df13c704d4954014c84de137284b0d4e4dc39331c1ad4077",
        )
        .unwrap();
        fs::create_dir_all(recovery_path.parent().unwrap()).unwrap();
        fs::write(recovery_path, WRITER_RECEIPT).unwrap();

        let result = project_transfers(&project_for_transfers(), Some(&root)).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].state, "accepted");
        assert_eq!(
            result[0].terminal_recovery.as_deref(),
            Some("terminal_signal_recovered")
        );
        let serialized = serde_json::to_string(&result).unwrap();
        assert!(!serialized.contains("observed_at"));
        assert!(!serialized.contains("ordinary_event_sha256"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn terminal_recovery_rejects_oversize_and_reparse_receipts() {
        let root = temp_data_root("terminal-recovery-safety");
        let mut record = transfer_record(
            "generation-recovery",
            1,
            "finished",
            Some("source_pickup_accepted"),
            "2026-11-07T08:11:13.183Z",
        );
        record["completion_id"] = json!(format!("completion:{}", "a".repeat(64)));
        write_transfer_journal(&root, record);
        let transfer = project_transfers(&project_for_transfers(), Some(&root))
            .unwrap()
            .remove(0);
        let path = terminal_recovery_path(&root, &transfer.completion_id).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, vec![b'x'; MAX_RECOVERY_BYTES as usize + 1]).unwrap();
        assert_eq!(
            read_terminal_recovery(&root, &transfer).ok().flatten(),
            None
        );
        fs::remove_file(&path).unwrap();

        let outside = temp_data_root("terminal-recovery-outside");
        fs::create_dir_all(&outside).unwrap();
        let target = outside.join("receipt.json");
        fs::write(
            &target,
            serde_json::to_vec(&terminal_recovery_value(&transfer)).unwrap(),
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &path).unwrap();
        #[cfg(windows)]
        if std::os::windows::fs::symlink_file(&target, &path).is_err() {
            let _ = fs::remove_dir_all(root);
            let _ = fs::remove_dir_all(outside);
            return;
        }
        assert_eq!(
            read_terminal_recovery(&root, &transfer).ok().flatten(),
            None
        );
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(outside);
    }

    #[test]
    fn overview_watches_terminal_recovery_directory() {
        let root = Path::new("C:\\Demo\\Studio");
        let local = Path::new("C:\\Profiles\\Owner\\AppData\\Local");
        let paths = overview_watch_paths(root, Some(local));
        assert_eq!(paths.len(), 4);
        assert_eq!(
            paths[3],
            local.join(APP_DATA_FOLDER).join("coordinator-recoveries")
        );
    }

    #[test]
    fn accepts_only_exact_pickup_proof_and_limits_three_latest_per_session() {
        let mut records = Vec::new();
        for (index, hour) in ["10", "11", "12", "13"].iter().enumerate() {
            let mut record = transfer_record(
                &format!("generation-{index}"),
                (index + 1) as u64,
                "finished",
                Some("source_pickup_accepted"),
                &format!("2026-11-07T{hour}:00:00Z"),
            );
            record["completion_id"] = json!(format!(
                "completion:{}",
                char::from(b'c' + index as u8).to_string().repeat(64)
            ));
            if index == 3 {
                record["terminal_evidence"] = json!("monitor_pickup_ready");
            }
            records.push(record);
        }
        let result = parse_journal(
            &transfer_bytes(records),
            TRANSFER_THREAD,
            "C:\\Demo\\Project",
        )
        .unwrap();
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].completed_at, "2026-11-07T13:00:00Z");
        assert_eq!(result[0].state, "return_pending");
        assert_eq!(result[1].state, "accepted");
        let serialized = serde_json::to_string(&result).unwrap();
        assert!(!serialized.contains("private prompt"));
        assert!(!serialized.contains("private command"));
        assert!(!serialized.contains("source_wake"));
        assert!(!serialized.contains("source_wake_retry"));
        assert!(!serialized.contains("terminal_recovery"));
    }

    #[test]
    fn rejects_schema_identity_malformed_and_oversized_journals() {
        let valid = transfer_bytes(vec![transfer_record(
            "g",
            1,
            "finished",
            Some("source_pickup_accepted"),
            "2026-11-07T08:10:00Z",
        )]);
        let mut value: Value = serde_json::from_slice(&valid).unwrap();
        value["schema_version"] = json!(1);
        assert!(parse_journal(
            &serde_json::to_vec(&value).unwrap(),
            TRANSFER_THREAD,
            "C:\\Demo\\Project"
        )
        .is_err());
        value["schema_version"] = json!(2);
        value["source_key"] = json!("0".repeat(64));
        assert!(parse_journal(
            &serde_json::to_vec(&value).unwrap(),
            TRANSFER_THREAD,
            "C:\\Demo\\Project"
        )
        .is_err());
        value["source_key"] = json!(sha256_hex(TRANSFER_THREAD));
        value["records"][0]["updated_at"] = json!("not-rfc3339");
        assert!(parse_journal(
            &serde_json::to_vec(&value).unwrap(),
            TRANSFER_THREAD,
            "C:\\Demo\\Project"
        )
        .is_err());
        assert!(parse_journal(
            &vec![b'x'; MAX_JOURNAL_BYTES as usize + 1],
            TRANSFER_THREAD,
            "C:\\Demo\\Project"
        )
        .is_err());
        value["records"] = json!(vec![
            transfer_record(
                "g",
                1,
                "running",
                None,
                "2026-11-07T08:10:00Z"
            );
            MAX_JOURNAL_RECORDS + 1
        ]);
        assert!(parse_journal(
            &serde_json::to_vec(&value).unwrap(),
            TRANSFER_THREAD,
            "C:\\Demo\\Project"
        )
        .is_err());
    }

    #[test]
    fn missing_invalid_project_and_reparse_journal_fail_closed() {
        let root = std::env::temp_dir().join(format!(
            "petcrew-transfer-safety-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let outside = std::env::temp_dir().join(format!(
            "petcrew-transfer-outside-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let mut project = Project {
            id: "p".into(),
            project: "p".into(),
            title: String::new(),
            workspace: "C:\\Demo\\Project".into(),
            stage: String::new(),
            last_change: String::new(),
            next_action: String::new(),
            owner: String::new(),
            attention: String::new(),
            blocker: String::new(),
            updated: String::new(),
            source_path: String::new(),
            codex_thread_id: Some(TRANSFER_THREAD.into()),
            opencode_session_id: None,
            coordinator_transfers: vec![],
            tasks: vec![],
        };
        assert!(project_transfers(&project, Some(&root)).unwrap().is_empty());
        project.codex_thread_id = Some("invalid-uuid".into());
        assert!(project_transfers(&project, Some(&root)).unwrap().is_empty());
        project.codex_thread_id = Some(TRANSFER_THREAD.into());
        project.workspace.clear();
        assert!(project_transfers(&project, Some(&root)).unwrap().is_empty());
        project.workspace = "C:\\Demo\\Project".into();
        let outside_file = outside.join("journal.json");
        fs::write(&outside_file, transfer_bytes(vec![])).unwrap();
        let target = journal_path(&root, TRANSFER_THREAD).unwrap();
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_file, &target).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&outside_file, &target).unwrap();
        assert!(project_transfers(&project, Some(&root)).is_err());
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(outside);
    }
}
