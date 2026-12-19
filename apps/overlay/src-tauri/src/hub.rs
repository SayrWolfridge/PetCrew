use axum::{
    extract::{rejection::JsonRejection, DefaultBodyLimit, Query, State},
    http::{
        header::{AUTHORIZATION, CONTENT_TYPE},
        HeaderMap, HeaderValue, Method, StatusCode,
    },
    response::{
        sse::{Event as SseEvent, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{get, post},
    Json, Router,
};
use chrono::{DateTime, Utc};
use futures_util::stream::{self, Stream};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    convert::Infallible,
    fs::{self, File, Metadata},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tower_http::{cors::CorsLayer, timeout::TimeoutLayer};

use crate::codex_black_box::BlackBoxHandle;
use crate::core_ownership::{acquire_core_ownership, CoreOwnership};
use crate::startup_core::{probe_http_health, StartupError};
#[cfg(feature = "desktop")]
use crate::{
    startup_core::{choose_core, wait_for_owner, CoreStart},
    startup_diag::{self, CorePhase},
};
use std::io;
#[cfg(feature = "desktop")]
use std::sync::atomic::{AtomicBool, Ordering};

#[path = "async_input_attention.rs"]
mod async_input_attention;
use self::async_input_attention::AsyncInputAttention;

#[path = "input_attention_archive.rs"]
mod input_attention_archive;

#[path = "core_poll_settings.rs"]
mod core_poll_settings;
use core_poll_settings::CorePollSettings;

#[path = "native_return_protocol.rs"]
mod native_return_protocol;

#[cfg(feature = "desktop")]
use tauri::{AppHandle, Emitter, Manager, State as TauriState};

use rand::RngCore;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener as StdTcpListener};

const PROTOCOL_VERSION: &str = "1.0";
const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_SEEN_EVENT_IDS: usize = 2048;
const MAX_RETAINED_AGENTS: usize = 100;
const MAX_COMPLETION_RECORDS: usize = 512;
const REGISTRY_FOLDER: &str = "agent-registry";
const MAX_REGISTRY_FILES: usize = 500;
const MAX_REGISTRY_EVENT_BYTES: u64 = 64 * 1024;
const ACTIVE_REGISTRY_TTL_HOURS: i64 = 24;
const TERMINAL_REGISTRY_TTL_HOURS: i64 = 24 * 7;
const CODEX_DISCOVERY_TTL_MINUTES: i64 = 15;
const CODEX_DISCOVERY_RECOVERY_HOURS: i64 = 24;
const CODEX_DISCOVERY_MISSING_GRACE_SECONDS: i64 = 60;
const CODEX_POLL_INTERVAL_SECONDS: u64 = 5;
const MAX_ROLLOUT_TAIL_BYTES: u64 = 1024 * 1024;
const MAX_ROLLOUT_EXTRA_BYTES_PER_PASS: u64 = 32 * 1024 * 1024;
const MAX_ROLLOUT_EXTRA_CHUNK_BYTES: u64 = 32 * 1024 * 1024;
const MAX_ASYNC_QUESTION_REPLY_BYTES: usize = 16 * 1024;
#[cfg(feature = "desktop")]
const SNAPSHOT_EVENT: &str = "petcrew://snapshot";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Codex,
    Opencode,
    Simulator,
}

impl Provider {
    fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Opencode => "opencode",
            Self::Simulator => "simulator",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentPhase {
    Queued,
    Planning,
    Working,
    Idle,
    WaitingInput,
    WaitingApproval,
    Blocked,
    Completed,
    Failed,
    Cancelled,
}

impl AgentPhase {
    fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Planning => "planning",
            Self::Working => "working",
            Self::Idle => "idle",
            Self::WaitingInput => "waiting_input",
            Self::WaitingApproval => "waiting_approval",
            Self::Blocked => "blocked",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum EventType {
    #[serde(rename = "agent.discovered")]
    Discovered,
    #[serde(rename = "agent.started")]
    Started,
    #[serde(rename = "agent.progress")]
    Progress,
    #[serde(rename = "agent.activity")]
    Activity,
    #[serde(rename = "agent.attention_requested")]
    AttentionRequested,
    #[serde(rename = "agent.attention_resolved")]
    AttentionResolved,
    #[serde(rename = "agent.completed")]
    Completed,
    #[serde(rename = "agent.failed")]
    Failed,
    #[serde(rename = "agent.cancelled")]
    Cancelled,
    #[serde(rename = "agent.acknowledged")]
    Acknowledged,
}

impl EventType {
    fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressKind {
    Steps,
    Activity,
    Indeterminate,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressSource {
    Explicit,
    Inferred,
    Unavailable,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EventProgress {
    kind: ProgressKind,
    current: Option<u64>,
    total: Option<u64>,
    label: String,
    source: ProgressSource,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeSummaryPayload {
    files: u64,
    additions: u64,
    deletions: u64,
    source: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectPayload {
    id: String,
    name: String,
    path: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TaskPayload {
    title: String,
    detail: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionKind {
    Input,
    Approval,
    Blocked,
    Failure,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AttentionPayload {
    kind: AttentionKind,
    summary: String,
    requested_at: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultOutcome {
    Success,
    Failure,
    Cancelled,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResultPayload {
    summary: String,
    outcome: ResultOutcome,
    completed_at: String,
    unread: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NavigationPayload {
    kind: String,
    label: String,
    target: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReturnReceiptPayload {
    session_id: String,
    completion_id: String,
    phase: String,
    workspace: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum CoordinationState {
    Working,
    ReturnPending,
    ManualPickup,
    DeliveryUncertain,
    RetryWaiting,
    Accepted,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum CoordinationTransport {
    Headless,
    DesktopQueue,
    Manual,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct CoordinationPayload {
    state: CoordinationState,
    transport: CoordinationTransport,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EventPayload {
    project: Option<ProjectPayload>,
    task: Option<TaskPayload>,
    phase: Option<AgentPhase>,
    progress: Option<EventProgress>,
    change_summary: Option<ChangeSummaryPayload>,
    current_action: Option<String>,
    started_at: Option<String>,
    raw_tool_name: Option<String>,
    attention: Option<AttentionPayload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input_attention: Option<InputAttentionPayload>,
    result: Option<ResultPayload>,
    navigation: Option<NavigationPayload>,
    #[serde(default)]
    coordination: Option<CoordinationPayload>,
    return_receipt: Option<ReturnReceiptPayload>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InputAttentionPayload {
    pending_count: usize,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AgentEvent {
    protocol_version: String,
    event_id: String,
    sequence: u64,
    occurred_at: String,
    provider: Provider,
    session_id: String,
    agent_id: String,
    parent_agent_id: Option<String>,
    event_type: EventType,
    payload: EventPayload,
}

impl AgentEvent {
    fn key(&self) -> String {
        format!(
            "{}:{}:{}",
            self.provider.as_str(),
            self.session_id,
            self.agent_id
        )
    }

    fn validate(&self) -> Result<(), ApplyError> {
        if self.protocol_version != PROTOCOL_VERSION {
            return Err(ApplyError::Invalid("unsupported_protocol"));
        }
        validate_required_text(&self.event_id, 200, "invalid_event_id")?;
        validate_required_text(&self.session_id, 300, "invalid_session_id")?;
        validate_required_text(&self.agent_id, 300, "invalid_agent_id")?;
        if let Some(parent) = &self.parent_agent_id {
            validate_optional_text(parent, 300, "invalid_parent_agent_id")?;
        }
        validate_timestamp(&self.occurred_at, "invalid_occurred_at")?;

        if let Some(project) = &self.payload.project {
            validate_required_text(&project.id, 200, "invalid_project")?;
            validate_required_text(&project.name, 120, "invalid_project")?;
            if let Some(path) = &project.path {
                validate_optional_text(path, 500, "invalid_project")?;
            }
        }
        if let Some(task) = &self.payload.task {
            validate_required_text(&task.title, 120, "invalid_task")?;
            if let Some(detail) = &task.detail {
                validate_optional_text(detail, 1000, "invalid_task")?;
            }
        }
        if let Some(action) = &self.payload.current_action {
            validate_optional_text(action, 160, "invalid_current_action")?;
        }
        if let Some(started_at) = &self.payload.started_at {
            validate_timestamp(started_at, "invalid_started_at")?;
        }
        if let Some(tool) = &self.payload.raw_tool_name {
            validate_optional_text(tool, 160, "invalid_tool_name")?;
        }
        if let Some(progress) = &self.payload.progress {
            validate_optional_text(&progress.label, 160, "invalid_progress")?;
            match progress.kind {
                ProgressKind::Steps => {
                    let (Some(current), Some(total)) = (progress.current, progress.total) else {
                        return Err(ApplyError::Invalid("invalid_progress"));
                    };
                    if progress.source != ProgressSource::Explicit || total == 0 || current > total
                    {
                        return Err(ApplyError::Invalid("invalid_progress"));
                    }
                }
                ProgressKind::Activity | ProgressKind::Indeterminate => {
                    if progress.current.is_some() || progress.total.is_some() {
                        return Err(ApplyError::Invalid("invalid_progress"));
                    }
                }
            }
        }
        if let Some(summary) = &self.payload.change_summary {
            if summary.source != "provider" {
                return Err(ApplyError::Invalid("invalid_change_summary"));
            }
        }
        if let Some(attention) = &self.payload.attention {
            validate_required_text(&attention.summary, 500, "invalid_attention")?;
            validate_timestamp(&attention.requested_at, "invalid_attention")?;
        }
        if let Some(input_attention) = &self.payload.input_attention {
            if !(1..=64).contains(&input_attention.pending_count) {
                return Err(ApplyError::Invalid("invalid_input_attention"));
            }
        }
        if let Some(result) = &self.payload.result {
            validate_required_text(&result.summary, 500, "invalid_result")?;
            validate_timestamp(&result.completed_at, "invalid_result")?;
        }
        if let Some(navigation) = &self.payload.navigation {
            if !matches!(
                navigation.kind.as_str(),
                "task" | "terminal" | "folder" | "provider"
            ) {
                return Err(ApplyError::Invalid("invalid_navigation"));
            }
            validate_required_text(&navigation.label, 100, "invalid_navigation")?;
            validate_required_text(&navigation.target, 1000, "invalid_navigation")?;
        }
        if let Some(receipt) = &self.payload.return_receipt {
            let valid_route = self.provider == Provider::Codex
                && self
                    .payload
                    .project
                    .as_ref()
                    .is_some_and(|project| project.name == "Relay Return")
                && self.payload.phase == Some(AgentPhase::Completed)
                && self
                    .payload
                    .navigation
                    .as_ref()
                    .is_some_and(|navigation| navigation.kind == "task");
            if !valid_route
                || !receipt.session_id.starts_with("ses_")
                || receipt.session_id.len() > 300
                || !valid_prefixed_digest(&receipt.completion_id, "completion:")
                || receipt.phase != "completed"
                || receipt.workspace.is_empty()
                || receipt.workspace.len() > 1000
                || !std::path::Path::new(&receipt.workspace).is_absolute()
            {
                return Err(ApplyError::Invalid("invalid_return_receipt"));
            }
        }
        if self.payload.coordination.is_some() && !is_codex_relay_return_identity(self) {
            return Err(ApplyError::Invalid("invalid_coordination_identity"));
        }

        match self.event_type {
            EventType::Progress if self.payload.progress.is_none() => {
                Err(ApplyError::Invalid("missing_progress"))
            }
            EventType::AttentionRequested if self.payload.attention.is_none() => {
                Err(ApplyError::Invalid("missing_attention"))
            }
            EventType::Completed if self.payload.result.is_none() => {
                Err(ApplyError::Invalid("missing_result"))
            }
            EventType::Failed => match &self.payload.result {
                Some(result) if result.outcome == ResultOutcome::Failure => Ok(()),
                _ => Err(ApplyError::Invalid("missing_failure_result")),
            },
            _ => Ok(()),
        }
    }
}

fn canonical_opencode_root_agent_id(session_id: &str) -> Option<String> {
    let digest = session_id.strip_prefix("session:")?;
    (digest.len() == 64
        && digest
            .chars()
            .all(|character| character.is_ascii_hexdigit()))
    .then(|| format!("root:{}", digest.to_ascii_lowercase()))
}

fn valid_prefixed_digest(value: &str, prefix: &str) -> bool {
    value
        .strip_prefix(prefix)
        .map(|digest| {
            digest.len() == 64
                && digest
                    .chars()
                    .all(|character| character.is_ascii_hexdigit())
        })
        .unwrap_or(false)
}

fn valid_opencode_agent_identity(value: &str) -> bool {
    valid_prefixed_digest(value, "root:") || valid_prefixed_digest(value, "turn:")
}

fn valid_codex_completion_identity(value: &str) -> bool {
    valid_prefixed_digest(value, "turn:")
}

fn is_codex_relay_return_identity(event: &AgentEvent) -> bool {
    let Some(agent_digest) = event.agent_id.strip_prefix("relay:") else {
        return false;
    };
    event.provider == Provider::Codex
        && event.parent_agent_id.is_none()
        && agent_digest.len() == 64
        && agent_digest.chars().all(|c| c.is_ascii_hexdigit())
        && event.session_id == format!("session:{agent_digest}")
        && event
            .payload
            .project
            .as_ref()
            .is_some_and(|project| project.name == "Relay Return")
        && event
            .payload
            .navigation
            .as_ref()
            .is_some_and(|navigation| navigation.kind == "task")
}

// The automatic hook sends one opaque event per conversation turn. Those events
// still carry completion receipts for Relay, but their generic text is not a
// user-owned task and must never create a separate Monitor card.
fn is_generic_codex_hook_action(action: &str) -> bool {
    matches!(
        action,
        "Начал задачу"
            | "Выполняет план"
            | "Ждёт выбора"
            | "Ждёт ответа"
            | "Продолжает работу"
            | "Ждёт подтверждения"
            | "Сессия приостановлена в OpenCode"
            | "Задача завершена"
            | "Ход прерван"
            | "Ход прерван — проверьте задачу"
            | "Ход сменился"
            | "Нет новых событий Codex — откройте задачу"
    )
}

fn is_generic_codex_hook_turn(event: &AgentEvent) -> bool {
    event.provider == Provider::Codex
        && valid_prefixed_digest(&event.agent_id, "turn:")
        && event.parent_agent_id.is_none()
        && event
            .payload
            .task
            .as_ref()
            .is_some_and(|task| task.title == "Задача Codex")
        && event.payload.change_summary.is_none()
        && event.payload.return_receipt.is_none()
        && event
            .payload
            .current_action
            .as_deref()
            .is_some_and(is_generic_codex_hook_action)
        && event
            .payload
            .result
            .as_ref()
            .is_none_or(|result| result.summary == "Задача завершена")
}

fn is_cached_generic_codex_hook_turn(agent: &AgentSnapshot) -> bool {
    agent.provider == Provider::Codex
        && valid_prefixed_digest(&agent.agent_id, "turn:")
        && agent.parent_agent_id.is_none()
        && agent.task == "Задача Codex"
        && agent.input_attention.is_none()
        && agent.change_summary.is_none()
        && agent.return_receipt.is_none()
        && is_generic_codex_hook_action(&agent.current_action)
        && agent
            .result
            .as_deref()
            .is_none_or(|result| result == "Задача завершена")
}

fn is_codex_child_event(event: &AgentEvent) -> bool {
    event.provider == Provider::Codex
        && !event.agent_id.starts_with("relay:")
        && (event.parent_agent_id.is_some() || event.agent_id.starts_with("bootstrap-child:"))
}

fn is_cached_codex_child(agent: &AgentSnapshot) -> bool {
    agent.provider == Provider::Codex
        && (agent.parent_agent_id.is_some() || agent.agent_id.starts_with("bootstrap-child:"))
}

fn normalize_opencode_root_event(event: &mut AgentEvent) {
    if event.provider == Provider::Opencode && event.parent_agent_id.is_none() {
        if let Some(agent_id) = canonical_opencode_root_agent_id(&event.session_id) {
            event.agent_id = agent_id;
        }
    }
}

fn normalize_opencode_root_snapshot(agent: &mut AgentSnapshot) {
    if agent.provider == Provider::Opencode && agent.parent_agent_id.is_none() {
        if let Some(agent_id) = canonical_opencode_root_agent_id(&agent.session_id) {
            agent.agent_id = agent_id;
            agent.key = format!("opencode:{}:{}", agent.session_id, agent.agent_id);
        }
    }
}

fn snapshot_is_newer(candidate: &AgentSnapshot, current: &AgentSnapshot) -> bool {
    let candidate_time = DateTime::parse_from_rfc3339(&candidate.updated_at)
        .map(|timestamp| timestamp.timestamp_millis())
        .unwrap_or(i64::MIN);
    let current_time = DateTime::parse_from_rfc3339(&current.updated_at)
        .map(|timestamp| timestamp.timestamp_millis())
        .unwrap_or(i64::MIN);
    (candidate_time, candidate.last_sequence) > (current_time, current.last_sequence)
}

fn proves_new_opencode_root_turn(event: &AgentEvent, current: &AgentSnapshot) -> bool {
    if event.provider != Provider::Opencode || event.parent_agent_id.is_some() {
        return false;
    }
    let Some(started_at) = event.payload.started_at.as_deref() else {
        return false;
    };
    let Ok(started_at) = DateTime::parse_from_rfc3339(started_at) else {
        return false;
    };
    let Ok(completed_at) = DateTime::parse_from_rfc3339(&current.updated_at) else {
        return false;
    };
    started_at > completed_at
}

fn proves_new_relay_return(event: &AgentEvent, current: &AgentSnapshot) -> bool {
    if event.provider != Provider::Codex {
        return false;
    }
    if event.parent_agent_id.is_some() {
        return false;
    }
    if event.event_type != EventType::Discovered {
        return false;
    }
    let agent_id = &event.agent_id;
    let Some(hex_part) = agent_id.strip_prefix("relay:") else {
        return false;
    };
    if hex_part.len() != 64 || !hex_part.chars().all(|c| c.is_ascii_hexdigit()) {
        return false;
    }
    let session_hex = event.session_id.strip_prefix("session:").unwrap_or("");
    if session_hex.len() != 64 || !session_hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return false;
    }
    if hex_part != session_hex {
        return false;
    }
    if !current.phase.is_terminal() {
        return false;
    }
    let Some(started_at) = event.payload.started_at.as_deref() else {
        return false;
    };
    let Ok(started_at) = DateTime::parse_from_rfc3339(started_at) else {
        return false;
    };
    let Ok(completed_at) = DateTime::parse_from_rfc3339(&current.updated_at) else {
        return false;
    };
    started_at > completed_at
}

fn recovered_codex_start_is_newer(event: &AgentEvent, current: &AgentSnapshot) -> bool {
    if event.provider != Provider::Codex
        || !event.agent_id.starts_with("bootstrap-")
        || !current.phase.is_terminal()
    {
        return false;
    }
    let Some(started_at) = event.payload.started_at.as_deref() else {
        return false;
    };
    let Ok(started_at) = DateTime::parse_from_rfc3339(started_at) else {
        return false;
    };
    let Ok(completed_at) = DateTime::parse_from_rfc3339(&current.updated_at) else {
        return false;
    };
    started_at > completed_at
}

fn proves_new_recovered_codex_turn(event: &AgentEvent, current: &AgentSnapshot) -> bool {
    recovered_codex_start_is_newer(event, current)
        || (event.provider == Provider::Codex
            && event.agent_id.starts_with("bootstrap-")
            && current.phase.is_terminal()
            && event.sequence > current.last_sequence)
}

fn validate_required_text(
    value: &str,
    max_chars: usize,
    code: &'static str,
) -> Result<(), ApplyError> {
    let length = value.chars().count();
    if length == 0 || length > max_chars {
        return Err(ApplyError::Invalid(code));
    }
    Ok(())
}

fn validate_optional_text(
    value: &str,
    max_chars: usize,
    code: &'static str,
) -> Result<(), ApplyError> {
    if value.chars().count() > max_chars {
        return Err(ApplyError::Invalid(code));
    }
    Ok(())
}

fn validate_timestamp(value: &str, code: &'static str) -> Result<(), ApplyError> {
    DateTime::parse_from_rfc3339(value)
        .map(|_| ())
        .map_err(|_| ApplyError::Invalid(code))
}

fn contains_sensitive_marker(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    [
        "bearer ",
        "password=",
        "password:",
        "api_key=",
        "apikey=",
        "access_token=",
        "secret=",
        "sk-",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn redact(value: &str, fallback: &str) -> String {
    if contains_sensitive_marker(value) {
        fallback.to_string()
    } else {
        value.to_string()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AgentProgress {
    kind: ProgressKind,
    current: Option<u64>,
    total: Option<u64>,
    source: ProgressSource,
}

impl AgentProgress {
    fn unavailable() -> Self {
        Self {
            kind: ProgressKind::Indeterminate,
            current: None,
            total: None,
            source: ProgressSource::Unavailable,
        }
    }
}

impl From<&EventProgress> for AgentProgress {
    fn from(progress: &EventProgress) -> Self {
        Self {
            kind: progress.kind,
            current: progress.current,
            total: progress.total,
            source: progress.source,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AgentSnapshot {
    key: String,
    provider: Provider,
    session_id: String,
    agent_id: String,
    parent_agent_id: Option<String>,
    project: String,
    task: String,
    phase: AgentPhase,
    progress: AgentProgress,
    #[serde(default)]
    change_summary: Option<ChangeSummaryPayload>,
    current_action: String,
    #[serde(default)]
    started_at: Option<String>,
    result: Option<String>,
    unread: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input_attention: Option<InputAttentionPayload>,
    #[serde(default)]
    navigation: Option<NavigationPayload>,
    #[serde(default)]
    return_receipt: Option<ReturnReceiptPayload>,
    #[serde(default)]
    coordination: Option<CoordinationPayload>,
    last_sequence: u64,
    updated_at: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct HubSnapshot {
    revision: u64,
    agents: Vec<AgentSnapshot>,
    overflow: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct CompletionRecord {
    cursor: u64,
    completion_id: String,
    provider: Provider,
    session_id: String,
    agent_id: String,
    parent_agent_id: Option<String>,
    phase: AgentPhase,
    completed_at: String,
}

impl CompletionRecord {
    fn is_valid(&self) -> bool {
        let valid_identity = match self.provider {
            Provider::Opencode => {
                valid_opencode_agent_identity(&self.agent_id)
                    && self
                        .parent_agent_id
                        .as_deref()
                        .map(valid_opencode_agent_identity)
                        .unwrap_or(true)
            }
            Provider::Codex => {
                valid_codex_completion_identity(&self.agent_id) && self.parent_agent_id.is_none()
            }
            Provider::Simulator => false,
        };
        self.cursor > 0
            && valid_prefixed_digest(&self.completion_id, "completion:")
            && valid_prefixed_digest(&self.session_id, "session:")
            && valid_identity
            && self.phase.is_terminal()
            && DateTime::parse_from_rfc3339(&self.completed_at).is_ok()
    }
}

#[derive(Clone, Debug)]
struct CodexCompletionCandidate {
    session_id: String,
    agent_id: String,
    phase: AgentPhase,
    completed_at: String,
}

#[derive(Clone, Debug, Serialize)]
struct CompletionInbox {
    protocol_version: &'static str,
    oldest_cursor: u64,
    latest_cursor: u64,
    truncated: bool,
    completions: Vec<CompletionRecord>,
}

#[derive(Debug)]
enum ApplyError {
    Invalid(&'static str),
    Replay,
    StaleSequence,
    TerminalState,
    MissingAgent,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct RolloutAttentionCheckpoint {
    generation: String,
    observed_length: u64,
    safe_cursor: u64,
    attention: AsyncInputAttention,
    catchup_cursor: u64,
    catchup_attention: AsyncInputAttention,
    #[serde(default)]
    catchup_skip_line: bool,
    #[serde(default)]
    catchup_skipped_unknown: bool,
    #[serde(default)]
    catchup_stalled_length: Option<u64>,
    #[serde(default)]
    recent_seed_complete: bool,
    #[serde(default)]
    resolved_attention_items: Vec<ResolvedAttentionItem>,
    recovery_complete: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct ResolvedAttentionItem {
    call_id: String,
    index: usize,
}

const MAX_RESOLVED_ATTENTION_ITEMS: usize = 128;

impl RolloutAttentionCheckpoint {
    fn is_valid(&self, length: u64) -> bool {
        self.generation.len() == 64
            && self.observed_length <= length
            && self.safe_cursor <= self.observed_length
            && self.catchup_cursor <= self.observed_length
            && self
                .catchup_stalled_length
                .map_or(true, |length| length <= self.observed_length)
            && self.resolved_attention_items.len() <= MAX_RESOLVED_ATTENTION_ITEMS
            && self.resolved_attention_items.iter().all(|item| {
                !item.call_id.is_empty()
                    && item.call_id.trim() == item.call_id
                    && item.call_id.len() <= 256
                    && item.index < 32
            })
            && self.attention.is_valid_checkpoint()
            && self.catchup_attention.is_valid_checkpoint()
    }
}

fn record_resolved_attention_items(
    checkpoint: &mut RolloutAttentionCheckpoint,
    resolved: &HashSet<(String, usize)>,
) -> HashSet<(String, usize)> {
    let mut newly_resolved = HashSet::new();
    if checkpoint.recovery_complete {
        return newly_resolved;
    }
    for (call_id, index) in resolved {
        // Apply a reply found by the independent historical cursor to a matching
        // item already visible in the recent seed, even before the audit completes.
        checkpoint.attention.resolve(call_id, *index);
        if checkpoint
            .resolved_attention_items
            .iter()
            .any(|item| item.call_id.as_str() == call_id.as_str() && item.index == *index)
        {
            continue;
        }
        if checkpoint.resolved_attention_items.len() >= MAX_RESOLVED_ATTENTION_ITEMS {
            // Keep the original bounded dedupe window stable until the full audit
            // completes; an unrecorded identity must not decrement legacy hints.
            continue;
        }
        checkpoint
            .resolved_attention_items
            .push(ResolvedAttentionItem {
                call_id: call_id.clone(),
                index: *index,
            });
        newly_resolved.insert((call_id.clone(), *index));
    }
    newly_resolved
}

static CODEX_ROLLOUT_CHECKPOINTS: OnceLock<Mutex<HashMap<String, RolloutAttentionCheckpoint>>> =
    OnceLock::new();
static INPUT_ATTENTION_ARCHIVE_PATH: OnceLock<PathBuf> = OnceLock::new();
static CODEX_ROLLOUT_SCAN_ROTATION: OnceLock<Mutex<Option<String>>> = OnceLock::new();
static CODEX_ROLLOUT_SEED_ROTATION: OnceLock<Mutex<Option<String>>> = OnceLock::new();
#[cfg(test)]
thread_local! {
    static ROLLOUT_SCAN_BYTES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_rollout_scan_bytes() {
    ROLLOUT_SCAN_BYTES.with(|value| value.set(0));
}

#[cfg(test)]
fn rollout_scan_bytes() -> u64 {
    ROLLOUT_SCAN_BYTES.with(|value| value.get())
}

struct RolloutPassBudget {
    grants: HashMap<String, u64>,
    seed_grants: HashSet<String>,
    claimed: HashSet<String>,
    last_catchup_key: Option<String>,
    last_seed_key: Option<String>,
    unrestricted: bool,
}

impl RolloutPassBudget {
    fn local() -> Self {
        Self {
            grants: HashMap::new(),
            seed_grants: HashSet::new(),
            claimed: HashSet::new(),
            last_catchup_key: None,
            last_seed_key: None,
            unrestricted: true,
        }
    }

    fn for_paths(paths: &[(PathBuf, i64)], sessions_root: &Path) -> Self {
        let checkpoints = CODEX_ROLLOUT_CHECKPOINTS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .map(|checkpoints| checkpoints.clone())
            .unwrap_or_default();
        let mut seed_requests = HashMap::<String, (u64, i64)>::new();
        let mut catchup_requests = HashMap::<String, u64>::new();
        for (path, updated_at_ms) in paths {
            let Ok(canonical) = fs::canonicalize(path) else {
                continue;
            };
            let Ok(root) = fs::canonicalize(sessions_root) else {
                continue;
            };
            if !canonical.starts_with(&root) {
                continue;
            }
            let Ok(mut file) = fs::File::open(&canonical) else {
                continue;
            };
            let Ok(length) = file.metadata().map(|metadata| metadata.len()) else {
                continue;
            };
            let Some(generation) = rollout_generation(&canonical, &mut file, length) else {
                continue;
            };
            let key = rollout_checkpoint_key(&canonical);
            // A replacement generation must bootstrap from its own bytes instead of inheriting
            // the old file's completed cursor. Same-identity, same-length rewrites that preserve
            // the 128-byte generation sample remain outside this fingerprint's detection scope.
            let checkpoint = checkpoints.get(&key).filter(|checkpoint| {
                checkpoint.generation == generation && checkpoint.is_valid(length)
            });
            match checkpoint {
                Some(checkpoint)
                    if checkpoint.recovery_complete && checkpoint.observed_length >= length => {}
                Some(checkpoint) if checkpoint.recovery_complete => {
                    let need = length
                        .saturating_sub(checkpoint.catchup_cursor)
                        .min(MAX_ROLLOUT_EXTRA_CHUNK_BYTES);
                    if need > 0 {
                        catchup_requests
                            .entry(key)
                            .and_modify(|value| *value = (*value).max(need))
                            .or_insert(need);
                    }
                }
                Some(checkpoint) if !checkpoint.recent_seed_complete => {
                    let need = length
                        .saturating_sub(MAX_ROLLOUT_TAIL_BYTES)
                        .min(MAX_ROLLOUT_EXTRA_CHUNK_BYTES);
                    if need > 0 {
                        seed_requests
                            .entry(key)
                            .and_modify(|request| {
                                request.0 = request.0.max(need);
                                request.1 = request.1.max(*updated_at_ms);
                            })
                            .or_insert((need, *updated_at_ms));
                    }
                }
                Some(checkpoint) if checkpoint.catchup_stalled_length == Some(length) => {}
                Some(checkpoint) => {
                    let need = length
                        .saturating_sub(checkpoint.catchup_cursor)
                        .min(MAX_ROLLOUT_EXTRA_CHUNK_BYTES);
                    if need > 0 {
                        catchup_requests
                            .entry(key)
                            .and_modify(|value| *value = (*value).max(need))
                            .or_insert(need);
                    }
                }
                None => {
                    let need = length
                        .saturating_sub(MAX_ROLLOUT_TAIL_BYTES)
                        .min(MAX_ROLLOUT_EXTRA_CHUNK_BYTES);
                    if need > 0 {
                        seed_requests
                            .entry(key)
                            .and_modify(|request| {
                                request.0 = request.0.max(need);
                                request.1 = request.1.max(*updated_at_ms);
                            })
                            .or_insert((need, *updated_at_ms));
                    }
                }
            }
        }
        let seed_rotation = CODEX_ROLLOUT_SEED_ROTATION
            .get_or_init(|| Mutex::new(None))
            .lock()
            .ok()
            .and_then(|cursor| cursor.clone());
        let catchup_rotation = CODEX_ROLLOUT_SCAN_ROTATION
            .get_or_init(|| Mutex::new(None))
            .lock()
            .ok()
            .and_then(|cursor| cursor.clone());
        Self::allocate(
            seed_requests,
            catchup_requests,
            seed_rotation.as_deref(),
            catchup_rotation.as_deref(),
        )
    }

    fn rotate_after<T>(ordered: &mut Vec<(String, T)>, rotation: Option<&str>) {
        if let Some(rotation) = rotation {
            let start = ordered
                .iter()
                .position(|(key, _)| key.as_str() == rotation)
                .map(|index| (index + 1) % ordered.len().max(1))
                .or_else(|| ordered.iter().position(|(key, _)| key.as_str() > rotation))
                .unwrap_or(0);
            ordered.rotate_left(start);
        }
    }

    fn allocate(
        seed_requests: HashMap<String, (u64, i64)>,
        catchup_requests: HashMap<String, u64>,
        seed_rotation: Option<&str>,
        catchup_rotation: Option<&str>,
    ) -> Self {
        let mut seeds = seed_requests.into_iter().collect::<Vec<_>>();
        seeds.sort_by(|left, right| {
            right
                .1
                 .1
                .cmp(&left.1 .1)
                .then_with(|| left.0.cmp(&right.0))
        });
        Self::rotate_after(&mut seeds, seed_rotation);
        let mut catchups = catchup_requests.into_iter().collect::<Vec<_>>();
        catchups.sort_by(|left, right| left.0.cmp(&right.0));
        Self::rotate_after(&mut catchups, catchup_rotation);
        let mut remaining = MAX_ROLLOUT_EXTRA_BYTES_PER_PASS;
        let mut grants = HashMap::new();
        let mut seed_grants = HashSet::new();
        let mut last_seed_key = None;
        let mut last_catchup_key = None;
        for (key, (need, _)) in seeds {
            if remaining == 0 {
                break;
            }
            // Seed a complete bounded suffix in one pass; partial suffixes would be
            // reread from EOF and could not safely advance the independent history cursor.
            if need > remaining {
                continue;
            }
            let granted = need.min(remaining);
            if granted > 0 {
                remaining -= granted;
                last_seed_key = Some(key.clone());
                seed_grants.insert(key.clone());
                grants.insert(key, granted);
            }
        }
        for (key, need) in catchups {
            if remaining == 0 {
                break;
            }
            if grants.contains_key(&key) {
                continue;
            }
            let granted = need.min(remaining);
            if granted > 0 {
                remaining -= granted;
                last_catchup_key = Some(key.clone());
                grants.insert(key, granted);
            }
        }
        Self {
            grants,
            seed_grants,
            claimed: HashSet::new(),
            last_catchup_key,
            last_seed_key,
            unrestricted: false,
        }
    }

    fn grant(&mut self, key: &str, requested: u64) -> u64 {
        if self.unrestricted {
            requested.min(MAX_ROLLOUT_EXTRA_CHUNK_BYTES)
        } else if self.claimed.insert(key.to_string()) {
            self.grants.get(key).copied().unwrap_or(0).min(requested)
        } else {
            0
        }
    }

    fn is_seed_grant(&self, key: &str) -> bool {
        self.unrestricted || self.seed_grants.contains(key)
    }

    fn finish(&self) {
        if let Some(key) = &self.last_catchup_key {
            if let Ok(mut cursor) = CODEX_ROLLOUT_SCAN_ROTATION
                .get_or_init(|| Mutex::new(None))
                .lock()
            {
                *cursor = Some(key.clone());
            }
        }
        if let Some(key) = &self.last_seed_key {
            if let Ok(mut cursor) = CODEX_ROLLOUT_SEED_ROTATION
                .get_or_init(|| Mutex::new(None))
                .lock()
            {
                *cursor = Some(key.clone());
            }
        }
    }
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct CacheFile {
    revision: u64,
    agents: Vec<AgentSnapshot>,
    seen_event_ids: Vec<String>,
    #[serde(default)]
    completion_cursor: u64,
    #[serde(default)]
    completions: Vec<CompletionRecord>,
    #[serde(default)]
    rollout_checkpoints: HashMap<String, serde_json::Value>,
}

#[derive(Debug)]
struct EventStore {
    revision: u64,
    agents: HashMap<String, AgentSnapshot>,
    seen_event_ids: HashSet<String>,
    seen_order: VecDeque<String>,
    completion_cursor: u64,
    completions: VecDeque<CompletionRecord>,
    recovered_missing_since: HashMap<String, DateTime<Utc>>,
    cache_path: Option<PathBuf>,
    native: native_return_protocol::NativeState,
    persistence_batch_depth: usize,
    persistence_pending: bool,
    #[cfg(test)]
    persist_write_count: usize,
}

impl EventStore {
    fn load(cache_path: Option<PathBuf>) -> Self {
        let native = native_return_protocol::NativeState::load(
            cache_path
                .as_ref()
                .and_then(|p| p.parent())
                .map(|p| p.join("native-return")),
        );
        let cached = cache_path
            .as_ref()
            .and_then(|path| fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice::<CacheFile>(&bytes).ok());

        if let Some(cache) = cached {
            if let Ok(mut checkpoints) = CODEX_ROLLOUT_CHECKPOINTS
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
            {
                for (key, value) in cache.rollout_checkpoints {
                    match serde_json::from_value::<RolloutAttentionCheckpoint>(value) {
                        Ok(checkpoint)
                            if checkpoint.generation.len() == 64
                                && checkpoint.attention.is_valid_checkpoint()
                                && checkpoint.catchup_attention.is_valid_checkpoint() =>
                        {
                            checkpoints.insert(key, checkpoint);
                        }
                        _ => {
                            checkpoints.remove(&key);
                        }
                    }
                }
            }
            let mut migrated = false;
            let mut agents: HashMap<String, AgentSnapshot> = HashMap::new();
            for mut agent in cache.agents {
                if is_cached_generic_codex_hook_turn(&agent) || is_cached_codex_child(&agent) {
                    migrated = true;
                    continue;
                }
                let original_key = agent.key.clone();
                normalize_opencode_root_snapshot(&mut agent);
                migrated |= agent.key != original_key;
                let key = agent.key.clone();
                if let Some(current) = agents.get(&key) {
                    migrated = true;
                    if !snapshot_is_newer(&agent, current) {
                        continue;
                    }
                }
                agents.insert(key, agent);
            }
            let seen_order: VecDeque<String> = cache
                .seen_event_ids
                .into_iter()
                .take(MAX_SEEN_EVENT_IDS)
                .collect();
            let seen_event_ids = seen_order.iter().cloned().collect();
            let mut completion_records = cache.completions;
            completion_records.retain(CompletionRecord::is_valid);
            completion_records.sort_by_key(|record| record.cursor);
            completion_records.dedup_by(|left, right| {
                left.cursor == right.cursor || left.completion_id == right.completion_id
            });
            let completion_cursor = cache.completion_cursor.max(
                completion_records
                    .last()
                    .map(|record| record.cursor)
                    .unwrap_or_default(),
            );
            let mut store = Self {
                revision: cache.revision,
                agents,
                seen_event_ids,
                seen_order,
                completion_cursor,
                completions: completion_records.into(),
                recovered_missing_since: HashMap::new(),
                cache_path,
                native,
                persistence_batch_depth: 0,
                persistence_pending: false,
                #[cfg(test)]
                persist_write_count: 0,
            };
            store.prune_acknowledged_history();
            store.prune_completions(Utc::now());
            if migrated {
                store.revision = store.revision.saturating_add(1);
                store.persist();
            }
            store
        } else {
            Self {
                revision: 0,
                agents: HashMap::new(),
                seen_event_ids: HashSet::new(),
                seen_order: VecDeque::new(),
                completion_cursor: 0,
                completions: VecDeque::new(),
                recovered_missing_since: HashMap::new(),
                cache_path,
                native,
                persistence_batch_depth: 0,
                persistence_pending: false,
                #[cfg(test)]
                persist_write_count: 0,
            }
        }
    }

    fn snapshot(&self) -> HubSnapshot {
        let mut agents: Vec<_> = self.agents.values().cloned().collect();
        agents.sort_by(|left, right| left.key.cmp(&right.key));
        HubSnapshot {
            revision: self.revision,
            overflow: agents.len().saturating_sub(MAX_RETAINED_AGENTS),
            agents,
        }
    }

    fn prune_acknowledged_history(&mut self) {
        while self.agents.len() > MAX_RETAINED_AGENTS {
            let oldest_key = self
                .agents
                .iter()
                .filter(|(_, agent)| agent.phase.is_terminal() && !agent.unread)
                .filter(|(_, agent)| agent.input_attention.is_none())
                .min_by(|(left_key, left), (right_key, right)| {
                    let left_time = DateTime::parse_from_rfc3339(&left.updated_at)
                        .map(|timestamp| timestamp.timestamp_millis())
                        .unwrap_or(i64::MIN);
                    let right_time = DateTime::parse_from_rfc3339(&right.updated_at)
                        .map(|timestamp| timestamp.timestamp_millis())
                        .unwrap_or(i64::MIN);
                    left_time
                        .cmp(&right_time)
                        .then_with(|| left_key.cmp(right_key))
                })
                .map(|(key, _)| key.clone());

            let Some(oldest_key) = oldest_key else {
                break;
            };
            self.agents.remove(&oldest_key);
        }
    }

    fn persist(&mut self) {
        if self.persistence_batch_depth > 0 {
            self.persistence_pending = true;
            return;
        }
        self.persist_now();
    }

    fn persist_now(&mut self) {
        let Some(path) = &self.cache_path else {
            return;
        };
        let mut agents = self.snapshot().agents;
        for agent in &mut agents {
            agent.navigation = None;
        }
        let cache = CacheFile {
            revision: self.revision,
            agents,
            seen_event_ids: self.seen_order.iter().cloned().collect(),
            completion_cursor: self.completion_cursor,
            completions: self.completions.iter().cloned().collect(),
            rollout_checkpoints: CODEX_ROLLOUT_CHECKPOINTS
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .map(|checkpoints| {
                    checkpoints
                        .iter()
                        .filter_map(|(key, checkpoint)| {
                            serde_json::to_value(checkpoint)
                                .ok()
                                .map(|value| (key.clone(), value))
                        })
                        .collect()
                })
                .unwrap_or_default(),
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(&cache) {
            if fs::write(path, bytes).is_ok() {
                #[cfg(test)]
                {
                    self.persist_write_count = self.persist_write_count.saturating_add(1);
                }
            }
        }
    }

    fn with_persistence_batch<T>(&mut self, update: impl FnOnce(&mut Self) -> T) -> T {
        self.persistence_batch_depth = self.persistence_batch_depth.saturating_add(1);
        let result = update(self);
        self.persistence_batch_depth -= 1;
        if self.persistence_batch_depth == 0 && self.persistence_pending {
            self.persistence_pending = false;
            self.persist_now();
        }
        result
    }

    fn remember_event(&mut self, event_id: String) {
        if self.seen_order.len() >= MAX_SEEN_EVENT_IDS {
            if let Some(expired) = self.seen_order.pop_front() {
                self.seen_event_ids.remove(&expired);
            }
        }
        self.seen_event_ids.insert(event_id.clone());
        self.seen_order.push_back(event_id);
    }

    fn append_completion(
        &mut self,
        provider: Provider,
        session_id: String,
        agent_id: String,
        parent_agent_id: Option<String>,
        phase: AgentPhase,
        completed_at: String,
        completion_id: String,
    ) -> bool {
        let record = CompletionRecord {
            cursor: self.completion_cursor.saturating_add(1),
            completion_id,
            provider,
            session_id,
            agent_id,
            parent_agent_id,
            phase,
            completed_at,
        };
        if !record.is_valid()
            || self
                .completions
                .iter()
                .any(|current| current.completion_id == record.completion_id)
        {
            return false;
        }
        self.completion_cursor = record.cursor;
        self.completions.push_back(record);
        self.prune_completions(Utc::now());
        true
    }

    fn codex_completion_id(session_id: &str, agent_id: &str, phase: AgentPhase) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"codex\0");
        hasher.update(session_id.as_bytes());
        hasher.update(b"\0");
        hasher.update(agent_id.as_bytes());
        hasher.update(b"\0");
        hasher.update(phase.as_str().as_bytes());
        format!("completion:{:x}", hasher.finalize())
    }

    fn record_codex_candidate(&mut self, candidate: CodexCompletionCandidate) -> bool {
        let completion_id =
            Self::codex_completion_id(&candidate.session_id, &candidate.agent_id, candidate.phase);
        self.append_completion(
            Provider::Codex,
            candidate.session_id,
            candidate.agent_id,
            None,
            candidate.phase,
            candidate.completed_at,
            completion_id,
        )
    }

    fn record_completion(&mut self, event: &AgentEvent) {
        if !event.event_type.is_terminal() {
            return;
        }
        let phase = match event.event_type {
            EventType::Completed => AgentPhase::Completed,
            EventType::Failed => AgentPhase::Failed,
            EventType::Cancelled => AgentPhase::Cancelled,
            _ => return,
        };
        let completed_at = event
            .payload
            .result
            .as_ref()
            .map(|result| result.completed_at.clone())
            .unwrap_or_else(|| event.occurred_at.clone());
        let completion_id = match event.provider {
            Provider::Opencode => {
                let mut hasher = Sha256::new();
                hasher.update(event.event_id.as_bytes());
                format!("completion:{:x}", hasher.finalize())
            }
            Provider::Codex => Self::codex_completion_id(&event.session_id, &event.agent_id, phase),
            Provider::Simulator => return,
        };
        let _ = self.append_completion(
            event.provider,
            event.session_id.clone(),
            event.agent_id.clone(),
            event.parent_agent_id.clone(),
            phase,
            completed_at,
            completion_id,
        );
    }

    fn prune_completions(&mut self, now: DateTime<Utc>) {
        while self.completions.len() > MAX_COMPLETION_RECORDS {
            self.completions.pop_front();
        }
        while let Some(record) = self.completions.front() {
            let expired = DateTime::parse_from_rfc3339(&record.completed_at)
                .map(|completed_at| {
                    now.signed_duration_since(completed_at.with_timezone(&Utc))
                        > chrono::Duration::hours(TERMINAL_REGISTRY_TTL_HOURS)
                })
                .unwrap_or(true);
            if !expired {
                break;
            }
            self.completions.pop_front();
        }
    }

    fn completion_inbox(&self, after: u64) -> CompletionInbox {
        let oldest_cursor = self
            .completions
            .front()
            .map(|record| record.cursor)
            .unwrap_or(self.completion_cursor);
        CompletionInbox {
            protocol_version: PROTOCOL_VERSION,
            oldest_cursor,
            latest_cursor: self.completion_cursor,
            truncated: !self.completions.is_empty() && after.saturating_add(1) < oldest_cursor,
            completions: self
                .completions
                .iter()
                .filter(|record| record.cursor > after)
                .cloned()
                .collect(),
        }
    }

    fn apply(&mut self, mut event: AgentEvent) -> Result<HubSnapshot, ApplyError> {
        event.validate()?;
        normalize_opencode_root_event(&mut event);
        if self.seen_event_ids.contains(&event.event_id) {
            return Err(ApplyError::Replay);
        }

        if is_generic_codex_hook_turn(&event) || is_codex_child_event(&event) {
            let removed = self.agents.remove(&event.key()).is_some();
            let previous_cursor = self.completion_cursor;
            self.record_completion(&event);
            self.remember_event(event.event_id);
            if removed || self.completion_cursor != previous_cursor {
                self.revision = self.revision.saturating_add(1);
            }
            self.persist();
            return Ok(self.snapshot());
        }

        let key = event.key();
        self.recovered_missing_since.remove(&key);
        let recovered_event = event.agent_id.starts_with("bootstrap-");
        let opencode_root_new_turn = self
            .agents
            .get(&key)
            .map(|current| proves_new_opencode_root_turn(&event, current))
            .unwrap_or(false);
        let relay_return_new_turn = self
            .agents
            .get(&key)
            .map(|current| proves_new_relay_return(&event, current))
            .unwrap_or(false);
        let recovered_codex_new_turn = self
            .agents
            .get(&key)
            .map(|current| proves_new_recovered_codex_turn(&event, current))
            .unwrap_or(false);
        let recovered_codex_newer_start = self
            .agents
            .get(&key)
            .map(|current| recovered_codex_start_is_newer(&event, current))
            .unwrap_or(false);
        let existing_terminal = self
            .agents
            .get(&key)
            .map(|agent| agent.phase.is_terminal())
            .unwrap_or(false);
        if let Some(existing) = self.agents.get(&key) {
            let recovered_refresh = recovered_event && event.sequence == existing.last_sequence;
            if event.sequence < existing.last_sequence
                || (event.sequence == existing.last_sequence && !recovered_refresh)
            {
                return Err(ApplyError::StaleSequence);
            }
            if existing.phase.is_terminal()
                && event.event_type != EventType::Acknowledged
                && !recovered_event
                && !opencode_root_new_turn
                && !relay_return_new_turn
            {
                return Err(ApplyError::TerminalState);
            }
        } else if event.event_type == EventType::Acknowledged {
            return Err(ApplyError::MissingAgent);
        }

        if event.provider == Provider::Codex {
            let recovered_agent_id = if event.agent_id.starts_with("turn:") {
                event
                    .session_id
                    .strip_prefix("session:")
                    .map(|digest| format!("bootstrap-root:{digest}"))
            } else {
                event
                    .agent_id
                    .strip_prefix("agent:")
                    .map(|digest| format!("bootstrap-child:{digest}"))
            };
            if let Some(recovered_agent_id) = recovered_agent_id {
                let recovered_key = format!(
                    "{}:{}:{}",
                    event.provider.as_str(),
                    event.session_id,
                    recovered_agent_id
                );
                self.agents.remove(&recovered_key);
            }
        }

        let default_phase = match event.event_type {
            EventType::Started | EventType::Progress | EventType::Activity => AgentPhase::Working,
            EventType::AttentionRequested => AgentPhase::WaitingInput,
            EventType::Completed => AgentPhase::Completed,
            EventType::Failed => AgentPhase::Failed,
            EventType::Cancelled => AgentPhase::Cancelled,
            _ => AgentPhase::Queued,
        };
        let default_progress = event
            .payload
            .progress
            .as_ref()
            .map(AgentProgress::from)
            .unwrap_or_else(AgentProgress::unavailable);
        let default_action = event
            .payload
            .current_action
            .as_deref()
            .map(|value| redact(value, "Выполняет действие (детали скрыты)"))
            .unwrap_or_else(|| "Ожидает обновления".to_string());
        let initial_phase = event.payload.phase.unwrap_or(default_phase);
        let initial_started_at = event.payload.started_at.clone().or_else(|| {
            matches!(initial_phase, AgentPhase::Working | AgentPhase::Planning)
                .then(|| event.occurred_at.clone())
        });

        let agent = self
            .agents
            .entry(key.clone())
            .or_insert_with(|| AgentSnapshot {
                key,
                provider: event.provider,
                session_id: event.session_id.clone(),
                agent_id: event.agent_id.clone(),
                parent_agent_id: event.parent_agent_id.clone(),
                project: event
                    .payload
                    .project
                    .as_ref()
                    .map(|project| redact(&project.name, "Проект (название скрыто)"))
                    .unwrap_or_else(|| "Без проекта".to_string()),
                task: event
                    .payload
                    .task
                    .as_ref()
                    .map(|task| redact(&task.title, "Задача (детали скрыты)"))
                    .unwrap_or_else(|| "Новая задача".to_string()),
                phase: initial_phase,
                progress: default_progress,
                change_summary: event.payload.change_summary.clone(),
                current_action: default_action,
                started_at: initial_started_at,
                result: None,
                unread: false,
                input_attention: event.payload.input_attention,
                navigation: event.payload.navigation.clone(),
                return_receipt: event.payload.return_receipt.clone(),
                coordination: event.payload.coordination,
                last_sequence: 0,
                updated_at: event.occurred_at.clone(),
            });

        agent.parent_agent_id = event.parent_agent_id.clone();
        if let Some(project) = &event.payload.project {
            agent.project = redact(&project.name, "Проект (название скрыто)");
        }
        if let Some(task) = &event.payload.task {
            agent.task = redact(&task.title, "Задача (детали скрыты)");
        }
        if let Some(progress) = &event.payload.progress {
            agent.progress = AgentProgress::from(progress);
            if event.payload.current_action.is_none() && !progress.label.is_empty() {
                agent.current_action = redact(&progress.label, "Выполняет шаг (детали скрыты)");
            }
        }
        if let Some(summary) = &event.payload.change_summary {
            agent.change_summary = Some(summary.clone());
        }
        if let Some(action) = &event.payload.current_action {
            agent.current_action = redact(action, "Выполняет действие (детали скрыты)");
        }
        if let Some(started_at) = &event.payload.started_at {
            if !recovered_event || agent.started_at.is_none() || recovered_codex_new_turn {
                agent.started_at = Some(started_at.clone());
            }
        }
        if let Some(navigation) = &event.payload.navigation {
            agent.navigation = Some(navigation.clone());
        }
        // The latest Relay status is authoritative: a later waiting/failed state
        // must not retain a pickup action from an older completion.
        agent.return_receipt = event.payload.return_receipt.clone();
        agent.coordination = event.payload.coordination;
        if let Some(phase) = event.payload.phase {
            agent.phase = phase;
        }
        // Discovery is authoritative for the latest exact-question scan: None
        // means all confirmed items were answered. Other event types preserve
        // the additive state unless they explicitly carry an updated count.
        if event.event_type == EventType::Discovered || event.payload.input_attention.is_some() {
            agent.input_attention = event.payload.input_attention;
        }
        if existing_terminal && opencode_root_new_turn {
            agent.result = None;
            agent.unread = false;
            agent.progress = event
                .payload
                .progress
                .as_ref()
                .map(AgentProgress::from)
                .unwrap_or_else(AgentProgress::unavailable);
            agent.change_summary = event.payload.change_summary.clone();
        }
        if existing_terminal && relay_return_new_turn {
            agent.result = None;
            agent.unread = false;
        }

        match event.event_type {
            EventType::Discovered => {
                if event.payload.phase.is_none() {
                    agent.phase = AgentPhase::Queued;
                }
                if matches!(agent.phase, AgentPhase::Working | AgentPhase::Planning) {
                    if existing_terminal {
                        agent.result = None;
                        agent.unread = false;
                        agent.started_at = if recovered_codex_newer_start {
                            event.payload.started_at.clone()
                        } else {
                            Some(event.occurred_at.clone())
                        };
                    } else if agent.started_at.is_none() {
                        agent.started_at = Some(event.occurred_at.clone());
                    }
                }
                if agent.phase.is_terminal() && (!existing_terminal || recovered_codex_new_turn) {
                    if recovered_codex_new_turn && !recovered_codex_newer_start {
                        agent.started_at = Some(event.occurred_at.clone());
                    }
                    if let Some(result) = &event.payload.result {
                        agent.result =
                            Some(redact(&result.summary, "Результат получен (детали скрыты)"));
                        agent.unread = result.unread;
                    }
                }
            }
            EventType::Started => {
                if event.payload.phase.is_none() {
                    agent.phase = AgentPhase::Working;
                }
                agent.started_at = event
                    .payload
                    .started_at
                    .clone()
                    .or_else(|| Some(event.occurred_at.clone()));
                agent.result = None;
                agent.unread = false;
                agent.progress = event
                    .payload
                    .progress
                    .as_ref()
                    .map(AgentProgress::from)
                    .unwrap_or_else(AgentProgress::unavailable);
                agent.change_summary = event.payload.change_summary.clone();
            }
            EventType::Progress | EventType::Activity => {
                if event.payload.phase.is_none() {
                    agent.phase = AgentPhase::Working;
                }
                if matches!(agent.phase, AgentPhase::Working | AgentPhase::Planning)
                    && agent.started_at.is_none()
                {
                    agent.started_at = Some(event.occurred_at.clone());
                }
            }
            EventType::AttentionRequested => {
                if let Some(attention) = &event.payload.attention {
                    if event.payload.current_action.is_none() {
                        agent.current_action =
                            redact(&attention.summary, "Требуется внимание (детали скрыты)");
                    }
                    if event.payload.phase.is_none() {
                        agent.phase = match attention.kind {
                            AttentionKind::Input => AgentPhase::WaitingInput,
                            AttentionKind::Approval => AgentPhase::WaitingApproval,
                            AttentionKind::Blocked => AgentPhase::Blocked,
                            AttentionKind::Failure => AgentPhase::Failed,
                        };
                    }
                }
            }
            EventType::AttentionResolved => {
                if event.payload.phase.is_none() {
                    agent.phase = AgentPhase::Working;
                }
                if event.payload.current_action.is_none() {
                    agent.current_action = "Продолжает работу".to_string();
                }
                if agent.started_at.is_none() {
                    agent.started_at = Some(event.occurred_at.clone());
                }
            }
            EventType::Completed | EventType::Failed | EventType::Cancelled => {
                agent.phase = match event.event_type {
                    EventType::Completed => AgentPhase::Completed,
                    EventType::Failed => AgentPhase::Failed,
                    _ => AgentPhase::Cancelled,
                };
                if let Some(result) = &event.payload.result {
                    agent.result =
                        Some(redact(&result.summary, "Результат получен (детали скрыты)"));
                    agent.unread = result.unread;
                }
            }
            EventType::Acknowledged => {
                agent.unread = false;
            }
        }

        agent.last_sequence = event.sequence;
        agent.updated_at = event.occurred_at.clone();
        self.record_completion(&event);
        self.revision = self.revision.saturating_add(1);
        self.remember_event(event.event_id);
        self.prune_acknowledged_history();
        self.persist();
        Ok(self.snapshot())
    }

    fn acknowledge(&mut self, key: &str) -> Result<HubSnapshot, ApplyError> {
        let Some(agent) = self.agents.get_mut(key) else {
            return Err(ApplyError::MissingAgent);
        };
        agent.unread = false;
        self.revision = self.revision.saturating_add(1);
        self.prune_acknowledged_history();
        self.persist();
        Ok(self.snapshot())
    }

    fn remove_keys(&mut self, keys: &HashSet<String>) -> bool {
        let original_len = self.agents.len();
        self.agents.retain(|key, _| !keys.contains(key));
        self.recovered_missing_since
            .retain(|key, _| !keys.contains(key));
        if self.agents.len() == original_len {
            return false;
        }
        self.revision = self.revision.saturating_add(1);
        self.persist();
        true
    }

    #[cfg_attr(not(feature = "desktop"), allow(dead_code))]
    fn retain_recovered(&mut self, active_keys: &HashSet<String>, now: DateTime<Utc>) -> bool {
        let mut remove_keys = Vec::new();
        for (key, agent) in &self.agents {
            if !agent.agent_id.starts_with("bootstrap-") {
                self.recovered_missing_since.remove(key);
                continue;
            }
            if active_keys.contains(key) {
                self.recovered_missing_since.remove(key);
                continue;
            }
            if agent.phase.is_terminal() {
                if agent.input_attention.is_some() {
                    self.recovered_missing_since.remove(key);
                    continue;
                }
                self.recovered_missing_since.remove(key);
                let keep = DateTime::parse_from_rfc3339(&agent.updated_at)
                    .map(|updated_at| {
                        now.signed_duration_since(updated_at.with_timezone(&Utc))
                            <= chrono::Duration::hours(TERMINAL_REGISTRY_TTL_HOURS)
                    })
                    .unwrap_or(false);
                if !keep {
                    remove_keys.push(key.clone());
                }
                continue;
            }
            let missing_since = self
                .recovered_missing_since
                .entry(key.clone())
                .or_insert(now);
            if now.signed_duration_since(*missing_since)
                > chrono::Duration::seconds(CODEX_DISCOVERY_MISSING_GRACE_SECONDS)
            {
                remove_keys.push(key.clone());
            }
        }
        if remove_keys.is_empty() {
            return false;
        }
        for key in remove_keys {
            self.agents.remove(&key);
            self.recovered_missing_since.remove(&key);
        }
        self.revision = self.revision.saturating_add(1);
        self.persist();
        true
    }

    fn merge_recovered_navigation(&mut self, event: &AgentEvent) -> Option<bool> {
        if event.provider != Provider::Codex || !event.agent_id.starts_with("bootstrap-") {
            return None;
        }
        let navigation = event.payload.navigation.as_ref()?;
        let child_digest = event.agent_id.strip_prefix("bootstrap-child:");
        let mut matched = false;
        let mut changed = false;
        for agent in self.agents.values_mut() {
            let same_agent = if let Some(child_digest) = child_digest {
                agent.agent_id == format!("agent:{child_digest}")
            } else {
                agent.agent_id.starts_with("turn:")
            };
            if agent.provider == Provider::Codex
                && agent.session_id == event.session_id
                && same_agent
            {
                matched = true;
                if agent.navigation.as_ref() != Some(navigation) {
                    agent.navigation = Some(navigation.clone());
                    changed = true;
                }
            }
        }
        if !matched {
            return None;
        }
        changed |= self.agents.remove(&event.key()).is_some();
        if changed {
            self.revision = self.revision.saturating_add(1);
            self.persist();
        }
        Some(changed)
    }

    fn restore_recovered_placeholder_navigation(&mut self, event: &AgentEvent) -> bool {
        if event.provider != Provider::Codex || !event.agent_id.starts_with("bootstrap-") {
            return false;
        }
        let Some(navigation) = event.payload.navigation.as_ref() else {
            return false;
        };
        let Some(agent) = self.agents.get_mut(&event.key()) else {
            return false;
        };
        if agent.navigation.as_ref() == Some(navigation) {
            return false;
        }
        agent.navigation = Some(navigation.clone());
        self.revision = self.revision.saturating_add(1);
        self.persist();
        true
    }

    fn restore_registry_opencode_navigation(&mut self, event: &AgentEvent) -> bool {
        if event.provider != Provider::Opencode || event.parent_agent_id.is_some() {
            return false;
        }
        let Some(navigation) = event.payload.navigation.as_ref() else {
            return false;
        };
        if navigation.kind != "provider" {
            return false;
        }
        let Some(phase) = event.payload.phase else {
            return false;
        };
        let Some(started_at) = event.payload.started_at.as_ref() else {
            return false;
        };
        if canonical_opencode_root_agent_id(&event.session_id).as_deref()
            != Some(event.agent_id.as_str())
        {
            return false;
        }
        let Some(agent) = self.agents.get_mut(&event.key()) else {
            return false;
        };
        if agent.provider != Provider::Opencode
            || agent.parent_agent_id.is_some()
            || canonical_opencode_root_agent_id(&agent.session_id).as_deref()
                != Some(agent.agent_id.as_str())
            || agent.phase != phase
            || agent.started_at.as_ref() != Some(started_at)
            || agent.updated_at != event.occurred_at
            || agent.navigation.is_some()
        {
            return false;
        }
        agent.navigation = Some(navigation.clone());
        self.revision = self.revision.saturating_add(1);
        self.persist();
        true
    }

    fn rehydrate_codex_root_navigation(&mut self, database_path: &Path) -> bool {
        let mut identities = Vec::new();
        for agent in self.agents.values() {
            if agent.provider != Provider::Codex
                || agent.navigation.is_some()
                || agent.parent_agent_id.is_some()
                || !(valid_prefixed_digest(&agent.agent_id, "bootstrap-root:")
                    || valid_prefixed_digest(&agent.agent_id, "turn:"))
                || is_cached_generic_codex_hook_turn(agent)
                || is_cached_codex_child(agent)
                || !valid_prefixed_digest(&agent.session_id, "session:")
            {
                continue;
            }
            let Some(digest) = agent.session_id.strip_prefix("session:") else {
                continue;
            };
            identities.push((agent.key.clone(), digest.to_ascii_lowercase()));
        }
        if identities.is_empty() {
            return false;
        }
        let Ok(connection) = Connection::open_with_flags(
            database_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) else {
            return false;
        };
        if connection.busy_timeout(Duration::from_millis(100)).is_err() {
            return false;
        }
        let Ok(mut statement) = connection.prepare(
            "SELECT t.id, t.archived, t.thread_source, t.source, \
                    EXISTS(SELECT 1 FROM thread_spawn_edges e WHERE e.child_thread_id = t.id) \
             FROM threads t",
        ) else {
            return false;
        };
        let Ok(rows) = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, bool>(4)?,
            ))
        }) else {
            return false;
        };
        let mut targets: HashMap<String, Option<String>> = HashMap::new();
        let mut scanned = 0_usize;
        for row in rows {
            let Ok((thread_id, archived, thread_source, source, has_parent)) = row else {
                return false;
            };
            scanned += 1;
            if scanned > MAX_CODEX_NAVIGATION_IDENTITIES {
                return false;
            }
            let digest = opaque_digest(&thread_id);
            let eligible = archived == 0
                && !has_parent
                && valid_codex_thread_id(&thread_id)
                && !is_guardian_thread(thread_source.as_deref(), source.as_deref());
            if targets.contains_key(&digest) {
                targets.insert(digest, None);
            } else {
                targets.insert(digest, eligible.then_some(thread_id));
            }
        }
        self.apply_codex_root_navigation_targets(&targets)
    }

    fn rehydrate_codex_root_navigation_from_discovery(
        &mut self,
        database_path: &Path,
        connection: &Connection,
        targets: Option<HashMap<String, Option<String>>>,
        initial_data_version: Option<i64>,
        initial_signature: Option<&RegistryFileSignature>,
    ) -> bool {
        let current_signature = registry_path_signature(database_path).ok();
        let current_data_version = codex_database_data_version(connection);
        if codex_navigation_reuse_is_safe(
            targets.is_some(),
            initial_data_version,
            current_data_version,
            initial_signature,
            current_signature.as_ref(),
        ) == CodexNavigationSource::ReusedDiscoveryMetadata
        {
            if let Some(targets) = targets {
                return self.apply_codex_root_navigation_targets(&targets);
            }
        }
        self.rehydrate_codex_root_navigation(database_path)
    }

    fn apply_codex_root_navigation_targets(
        &mut self,
        targets: &HashMap<String, Option<String>>,
    ) -> bool {
        let mut identities = Vec::new();
        for agent in self.agents.values() {
            if agent.provider != Provider::Codex
                || agent.navigation.is_some()
                || agent.parent_agent_id.is_some()
                || !(valid_prefixed_digest(&agent.agent_id, "bootstrap-root:")
                    || valid_prefixed_digest(&agent.agent_id, "turn:"))
                || is_cached_generic_codex_hook_turn(agent)
                || is_cached_codex_child(agent)
                || !valid_prefixed_digest(&agent.session_id, "session:")
            {
                continue;
            }
            let Some(digest) = agent.session_id.strip_prefix("session:") else {
                continue;
            };
            identities.push((agent.key.clone(), digest.to_ascii_lowercase()));
        }
        if identities.is_empty() {
            return false;
        }
        let mut changed = false;
        for (key, digest) in identities {
            let Some(Some(target)) = targets.get(&digest) else {
                continue;
            };
            let Some(agent) = self.agents.get_mut(&key) else {
                continue;
            };
            let navigation = NavigationPayload {
                kind: "task".to_string(),
                label: "Открыть в Codex".to_string(),
                target: target.clone(),
            };
            if agent.navigation.as_ref() != Some(&navigation) {
                agent.navigation = Some(navigation);
                changed = true;
            }
        }
        if changed {
            self.revision = self.revision.saturating_add(1);
            self.persist();
        }
        changed
    }

    fn reset_monitor(&mut self) -> HubSnapshot {
        self.agents.clear();
        self.recovered_missing_since.clear();
        self.revision = self.revision.saturating_add(1);
        self.persist();
        self.snapshot()
    }
}

#[derive(Clone)]
struct SharedStore(Arc<Mutex<EventStore>>);

#[derive(Default)]
struct RegistryScan {
    events: Vec<AgentEvent>,
    expired_active_keys: HashSet<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RegistryFileIdentity {
    volume: u64,
    index: [u8; 16],
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RegistryFileSignature {
    length: u64,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    identity: Option<RegistryFileIdentity>,
}

#[derive(Clone)]
struct CachedRegistryEvent {
    signature: RegistryFileSignature,
    event: AgentEvent,
}

#[derive(Default)]
struct RegistryScanCache {
    entries: HashMap<PathBuf, CachedRegistryEvent>,
    reads: usize,
    parses: usize,
}

type SharedRegistryScanCache = Arc<Mutex<RegistryScanCache>>;

fn registry_file_identity(
    metadata: &Metadata,
    file: Option<&File>,
) -> Option<RegistryFileIdentity> {
    #[cfg(windows)]
    {
        let _ = metadata;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO,
        };
        let file = file?;
        let mut info = std::mem::MaybeUninit::<FILE_ID_INFO>::zeroed();
        let result = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle() as _,
                FileIdInfo,
                info.as_mut_ptr().cast(),
                std::mem::size_of::<FILE_ID_INFO>() as u32,
            )
        };
        if result == 0 {
            return None;
        }
        let info = unsafe { info.assume_init() };
        return Some(RegistryFileIdentity {
            volume: info.VolumeSerialNumber,
            index: info.FileId.Identifier,
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mut index = [0; 16];
        index[..8].copy_from_slice(&metadata.ino().to_le_bytes());
        return Some(RegistryFileIdentity {
            volume: metadata.dev(),
            index,
        });
    }
    #[allow(unreachable_code)]
    None
}

fn registry_file_signature(metadata: &Metadata, file: Option<&File>) -> RegistryFileSignature {
    RegistryFileSignature {
        length: metadata.len(),
        modified: metadata.modified().ok(),
        created: metadata.created().ok(),
        identity: registry_file_identity(metadata, file),
    }
}

fn registry_path_signature(path: &Path) -> std::io::Result<RegistryFileSignature> {
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    Ok(registry_file_signature(&metadata, Some(&file)))
}

fn codex_database_data_version(connection: &Connection) -> Option<i64> {
    connection
        .query_row("PRAGMA data_version", [], |row| row.get(0))
        .ok()
}

fn codex_navigation_reuse_is_safe(
    navigation_metadata_available: bool,
    initial_data_version: Option<i64>,
    current_data_version: Option<i64>,
    initial_signature: Option<&RegistryFileSignature>,
    current_signature: Option<&RegistryFileSignature>,
) -> CodexNavigationSource {
    let Some(initial_signature) = initial_signature else {
        return CodexNavigationSource::LegacyFallback;
    };
    let Some(current_signature) = current_signature else {
        return CodexNavigationSource::LegacyFallback;
    };
    if navigation_metadata_available
        && initial_data_version.is_some()
        && initial_data_version == current_data_version
        && initial_signature.identity.is_some()
        && current_signature.identity.is_some()
        && initial_signature == current_signature
    {
        CodexNavigationSource::ReusedDiscoveryMetadata
    } else {
        CodexNavigationSource::LegacyFallback
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CodexNavigationSource {
    ReusedDiscoveryMetadata,
    LegacyFallback,
}

fn open_codex_discovery_connection(
    database_path: &Path,
) -> Result<(Connection, Option<RegistryFileSignature>, Option<i64>), rusqlite::Error> {
    let before_open = registry_path_signature(database_path).ok();
    let connection = Connection::open_with_flags(
        database_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(Duration::from_millis(100))?;
    let after_open = registry_path_signature(database_path).ok();
    let stable_signature = before_open
        .as_ref()
        .zip(after_open.as_ref())
        .filter(|(before, after)| {
            before.identity.is_some() && after.identity.is_some() && before == after
        })
        .map(|(signature, _)| signature.clone());
    let data_version = codex_database_data_version(&connection);
    Ok((connection, stable_signature, data_version))
}

fn registry_read_is_stable(
    expected: &RegistryFileSignature,
    opened_after: &RegistryFileSignature,
    path_after: &RegistryFileSignature,
    bytes_read: usize,
) -> bool {
    expected == opened_after && expected == path_after && bytes_read as u64 == expected.length
}

enum RegistryReadError {
    Io,
    Unstable,
    TooLarge,
    Invalid,
}

fn read_registry_event(
    path: &Path,
    expected: &RegistryFileSignature,
) -> Result<(RegistryFileSignature, AgentEvent), RegistryReadError> {
    let mut file = File::open(path).map_err(|_| RegistryReadError::Io)?;
    let opened_before = file
        .metadata()
        .map_err(|_| RegistryReadError::Io)
        .map(|m| registry_file_signature(&m, Some(&file)))?;
    if &opened_before != expected {
        return Err(RegistryReadError::Unstable);
    }
    if expected.length > MAX_REGISTRY_EVENT_BYTES {
        return Err(RegistryReadError::TooLarge);
    }
    let mut bytes = Vec::with_capacity(expected.length.min(MAX_REGISTRY_EVENT_BYTES) as usize);
    let mut bounded = Read::take(&mut file, MAX_REGISTRY_EVENT_BYTES + 1);
    bounded
        .read_to_end(&mut bytes)
        .map_err(|_| RegistryReadError::Io)?;
    if bytes.len() as u64 > MAX_REGISTRY_EVENT_BYTES {
        return Err(RegistryReadError::TooLarge);
    }
    let opened_after = file
        .metadata()
        .map_err(|_| RegistryReadError::Io)
        .map(|m| registry_file_signature(&m, Some(&file)))?;
    let path_after = registry_path_signature(path).map_err(|_| RegistryReadError::Io)?;
    if !registry_read_is_stable(expected, &opened_after, &path_after, bytes.len()) {
        return Err(RegistryReadError::Unstable);
    }
    let event =
        serde_json::from_slice::<AgentEvent>(&bytes).map_err(|_| RegistryReadError::Invalid)?;
    event.validate().map_err(|_| RegistryReadError::Invalid)?;
    Ok((opened_after, event))
}

fn registry_json_files(path: &Path) -> Vec<(PathBuf, std::time::SystemTime)> {
    let Ok(entries) = fs::read_dir(path) else {
        return Vec::new();
    };
    let mut files: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let metadata = entry.metadata().ok()?;
            if !metadata.is_file()
                || path.extension().and_then(|value| value.to_str()) != Some("json")
            {
                return None;
            }
            Some((
                path,
                metadata
                    .modified()
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH),
            ))
        })
        .collect();
    files.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    files
}

fn scan_registry_cached(
    path: &Path,
    now: DateTime<Utc>,
    cache: &mut RegistryScanCache,
) -> RegistryScan {
    let mut scan = RegistryScan::default();
    let files = registry_json_files(path);
    let retained: HashSet<PathBuf> = files
        .iter()
        .take(MAX_REGISTRY_FILES)
        .map(|(file, _)| file.clone())
        .collect();
    cache.entries.retain(|file, _| retained.contains(file));
    for (index, (file, _)) in files.into_iter().enumerate() {
        if index >= MAX_REGISTRY_FILES {
            cache.entries.remove(&file);
            let _ = fs::remove_file(file);
            continue;
        }
        let Ok(signature) = registry_path_signature(&file) else {
            cache.entries.remove(&file);
            continue;
        };
        if signature.length > MAX_REGISTRY_EVENT_BYTES {
            cache.entries.remove(&file);
            let _ = fs::remove_file(file);
            continue;
        }
        let event = if signature.identity.is_some()
            && cache
                .entries
                .get(&file)
                .is_some_and(|entry| entry.signature == signature)
        {
            cache
                .entries
                .get(&file)
                .expect("registry cache entry retained")
                .event
                .clone()
        } else {
            cache.entries.remove(&file);
            cache.reads += 1;
            match read_registry_event(&file, &signature) {
                Ok((signature, event)) => {
                    cache.parses += 1;
                    if signature.identity.is_some() {
                        cache.entries.insert(
                            file.clone(),
                            CachedRegistryEvent {
                                signature,
                                event: event.clone(),
                            },
                        );
                    }
                    event
                }
                Err(RegistryReadError::Invalid) => {
                    cache.parses += 1;
                    let _ = fs::remove_file(&file);
                    continue;
                }
                Err(RegistryReadError::TooLarge) => {
                    let _ = fs::remove_file(&file);
                    continue;
                }
                Err(RegistryReadError::Io | RegistryReadError::Unstable) => continue,
            }
        };
        let Ok(occurred_at) = DateTime::parse_from_rfc3339(&event.occurred_at) else {
            cache.entries.remove(&file);
            let _ = fs::remove_file(file);
            continue;
        };
        let ttl_hours = if event.event_type.is_terminal() {
            TERMINAL_REGISTRY_TTL_HOURS
        } else {
            ACTIVE_REGISTRY_TTL_HOURS
        };
        if now.signed_duration_since(occurred_at.with_timezone(&Utc))
            > chrono::Duration::hours(ttl_hours)
        {
            cache.entries.remove(&file);
            if !event.event_type.is_terminal() {
                scan.expired_active_keys.insert(event.key());
            }
            let _ = fs::remove_file(file);
            continue;
        }
        scan.events.push(event);
    }
    scan.events.sort_by(|left, right| {
        left.sequence
            .cmp(&right.sequence)
            .then_with(|| left.event_id.cmp(&right.event_id))
    });
    scan
}

fn scan_registry(path: &Path, now: DateTime<Utc>) -> RegistryScan {
    scan_registry_cached(path, now, &mut RegistryScanCache::default())
}

fn import_registry(path: &Path, store: &SharedStore, now: DateTime<Utc>) -> Option<HubSnapshot> {
    let scan = scan_registry(path, now);
    apply_registry_scan(scan, store)
}

fn import_registry_cached(
    path: &Path,
    store: &SharedStore,
    now: DateTime<Utc>,
    cache: &SharedRegistryScanCache,
) -> Option<HubSnapshot> {
    let scan = {
        let mut cache = cache.lock().ok()?;
        scan_registry_cached(path, now, &mut cache)
    };
    apply_registry_scan(scan, store)
}

fn apply_registry_scan(scan: RegistryScan, store: &SharedStore) -> Option<HubSnapshot> {
    let mut store = store.0.lock().ok()?;
    store.with_persistence_batch(|store| {
        let mut changed = store.remove_keys(&scan.expired_active_keys);
        for event in scan.events {
            if (is_generic_codex_hook_turn(&event) || is_codex_child_event(&event))
                && !event.event_type.is_terminal()
            {
                continue;
            }
            if let Some(merged) = store.merge_recovered_navigation(&event) {
                changed |= merged;
                continue;
            }
            match store.apply(event.clone()) {
                Ok(_) => changed = true,
                Err(ApplyError::Replay | ApplyError::StaleSequence | ApplyError::TerminalState) => {
                    changed |= store.restore_registry_opencode_navigation(&event);
                }
                Err(_) => {}
            }
        }
        changed.then(|| store.snapshot())
    })
}

#[derive(Debug, Deserialize)]
struct SessionIndexRow {
    id: String,
    thread_name: String,
}

#[derive(Default)]
struct CodexDiscoveryScan {
    events: Vec<AgentEvent>,
    active_keys: HashSet<String>,
    completions: Vec<CodexCompletionCandidate>,
    native_completions: Vec<CodexCompletionCandidate>,
    excluded_keys: HashSet<String>,
    navigation_targets: Option<HashMap<String, Option<String>>>,
    recovery_incomplete_keys: HashSet<String>,
    resolved_attention_items: HashMap<String, usize>,
}

const MAX_HISTORICAL_WAITING_CARDS: usize = 500;
const MAX_CODEX_THREAD_IDENTITIES: usize = 10_000;
const MAX_CODEX_NAVIGATION_IDENTITIES: usize = 50_000;
const MAX_CODEX_THREAD_DESCENDANTS: usize = 256;
const MAX_CODEX_HISTORY_TURNS_PER_THREAD: usize = 4_096;
const MAX_CODEX_HISTORY_TOTAL_ROWS: usize = 50_000;
const CODEX_HISTORY_PAGE_SIZE: usize = 256;
const MAX_CODEX_SESSION_META_BYTES: usize = 64 * 1024;

#[derive(Clone)]
struct CodexThreadMetadata {
    id: String,
    rollout_path: String,
}

#[derive(Clone)]
struct HistoricalCodexTurn {
    turn_digest: String,
    status: String,
    completed_at: Option<i64>,
}

#[derive(Clone)]
struct HistoricalCodexResolution {
    agent_key: String,
    expected_session_id: String,
    expected_agent_id: String,
    requested_at: String,
    phase: AgentPhase,
    completed_at: String,
}

#[derive(Clone)]
struct WaitingCodexCardMetadata {
    agent_key: String,
    session_id: String,
    agent_id: String,
    updated_at: String,
}

#[derive(Deserialize)]
struct SessionMetaEnvelope {
    #[serde(rename = "type")]
    record_type: String,
    payload: SessionMetaPayload,
}

#[derive(Deserialize)]
struct SessionMetaPayload {
    id: String,
    rollout_id: Option<String>,
}

fn read_projected_history_thread_id(
    thread: &CodexThreadMetadata,
    sessions_root: &Path,
) -> Option<String> {
    let rollout_path = Path::new(&thread.rollout_path);
    if thread.rollout_path.is_empty() {
        return Some(thread.id.clone());
    }
    let canonical_root = fs::canonicalize(sessions_root).ok()?;
    let canonical_rollout = match fs::canonicalize(rollout_path) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Some(thread.id.clone())
        }
        Err(_) => return None,
    };
    if !canonical_rollout.starts_with(&canonical_root) {
        return None;
    }
    let file = fs::File::open(canonical_rollout).ok()?;
    let mut reader = std::io::BufReader::new(file).take(MAX_CODEX_SESSION_META_BYTES as u64);
    let mut first_line = Vec::new();
    reader.read_until(b'\n', &mut first_line).ok()?;
    if first_line.len() >= MAX_CODEX_SESSION_META_BYTES {
        return None;
    }
    let metadata = serde_json::from_slice::<SessionMetaEnvelope>(&first_line).ok()?;
    if metadata.record_type != "session_meta" || metadata.payload.id != thread.id {
        return None;
    }
    match metadata.payload.rollout_id {
        None => Some(thread.id.clone()),
        Some(value) if !value.is_empty() && value.len() <= 300 && !value.trim().is_empty() => {
            Some(value)
        }
        _ => None,
    }
}

fn codex_thread_descendants(
    connection: &Connection,
    owner_id: &str,
) -> Option<Vec<CodexThreadMetadata>> {
    let mut statement = connection
        .prepare(
            "WITH RECURSIVE descendants(id, depth, seen) AS (
                 SELECT ?1, 0, char(31) || ?1 || char(31)
                 UNION ALL
                 SELECT e.child_thread_id, d.depth + 1,
                        d.seen || e.child_thread_id || char(31)
                 FROM thread_spawn_edges e
                 JOIN descendants d ON e.parent_thread_id = d.id
                 WHERE d.depth < 32
                   AND instr(d.seen, char(31) || e.child_thread_id || char(31)) = 0
                 LIMIT ?2
             )
             SELECT t.id, t.rollout_path
             FROM descendants d
             JOIN threads t ON t.id = d.id",
        )
        .ok()?;
    let rows = statement
        .query_map(
            rusqlite::params![owner_id, (MAX_CODEX_THREAD_DESCENDANTS + 1) as i64],
            |row| {
                Ok(CodexThreadMetadata {
                    id: row.get(0)?,
                    rollout_path: row.get(1)?,
                })
            },
        )
        .ok()?;
    let mut threads = Vec::new();
    for row in rows {
        threads.push(row.ok()?);
        if threads.len() > MAX_CODEX_THREAD_DESCENDANTS {
            return None;
        }
    }
    Some(threads)
}

fn historical_codex_waiting_resolutions(
    database_path: &Path,
    session_index_path: &Path,
    waiting_cards: Vec<WaitingCodexCardMetadata>,
) -> Vec<HistoricalCodexResolution> {
    let mut wanted_by_session: HashMap<String, Vec<(String, String, String)>> = HashMap::new();
    if waiting_cards.len() > MAX_HISTORICAL_WAITING_CARDS {
        return Vec::new();
    }
    for agent in waiting_cards {
        if !valid_prefixed_digest(&agent.session_id, "session:")
            || !valid_prefixed_digest(&agent.agent_id, "turn:")
        {
            continue;
        }
        if wanted_by_session.values().map(Vec::len).sum::<usize>() >= MAX_HISTORICAL_WAITING_CARDS {
            return Vec::new();
        }
        let Some(session_digest) = agent.session_id.strip_prefix("session:") else {
            continue;
        };
        let Some(turn_digest) = agent.agent_id.strip_prefix("turn:") else {
            continue;
        };
        wanted_by_session
            .entry(session_digest.to_string())
            .or_default()
            .push((
                agent.agent_key,
                turn_digest.to_string(),
                agent.updated_at.clone(),
            ));
    }
    if wanted_by_session.is_empty() {
        return Vec::new();
    }

    let Ok(state) = Connection::open_with_flags(
        database_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return Vec::new();
    };
    if state.busy_timeout(Duration::from_millis(100)).is_err() {
        return Vec::new();
    }
    let mut identities = match state.prepare("SELECT id FROM threads LIMIT ?1") {
        Ok(statement) => statement,
        Err(_) => return Vec::new(),
    };
    let identity_rows = match identities.query_map(
        rusqlite::params![(MAX_CODEX_THREAD_IDENTITIES + 1) as i64],
        |row| row.get::<_, String>(0),
    ) {
        Ok(rows) => rows,
        Err(_) => return Vec::new(),
    };
    let mut all_identities = Vec::new();
    for row in identity_rows {
        let Ok(identity) = row else {
            return Vec::new();
        };
        all_identities.push(identity);
        if all_identities.len() > MAX_CODEX_THREAD_IDENTITIES {
            return Vec::new();
        }
    }
    drop(identities);

    let mut owners = HashMap::new();
    for (session_digest, _) in &wanted_by_session {
        let matches = all_identities
            .iter()
            .filter(|thread_id| opaque_digest(thread_id) == *session_digest)
            .cloned()
            .collect::<Vec<_>>();
        if matches.len() == 1 {
            owners.insert(session_digest.clone(), matches[0].clone());
        }
    }
    if owners.is_empty() {
        return Vec::new();
    }

    let history_path = session_index_path
        .parent()
        .map(|parent| parent.join("thread_history_1.sqlite"));
    let Some(history_path) = history_path else {
        return Vec::new();
    };
    let Ok(history) = Connection::open_with_flags(
        history_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return Vec::new();
    };
    if history.busy_timeout(Duration::from_millis(100)).is_err() {
        return Vec::new();
    }
    let mut turn_query = match history.prepare(
        "SELECT turn_id, status, completed_at
         FROM thread_turns WHERE thread_id = ?1
         ORDER BY rollout_ordinal ASC, turn_id ASC LIMIT ?2 OFFSET ?3",
    ) {
        Ok(statement) => statement,
        Err(_) => return Vec::new(),
    };
    let mut resolutions = Vec::new();

    let sessions_root = session_index_path
        .parent()
        .map(|path| path.join("sessions"));
    let Some(sessions_root) = sessions_root else {
        return Vec::new();
    };
    let mut total_history_rows = 0_usize;
    for (session_digest, waiting_cards) in wanted_by_session {
        let wanted_turns = waiting_cards
            .iter()
            .map(|(_, turn_digest, _)| turn_digest.clone())
            .collect::<HashSet<_>>();
        let Some(owner) = owners.get(&session_digest) else {
            continue;
        };
        let Some(descendants) = codex_thread_descendants(&state, owner) else {
            continue;
        };
        let mut exact_turns: HashMap<String, Vec<HistoricalCodexTurn>> = HashMap::new();
        let mut thread_failed = false;
        for thread in descendants {
            let Some(projected_id) = read_projected_history_thread_id(&thread, &sessions_root)
            else {
                thread_failed = true;
                break;
            };
            let mut offset = 0_usize;
            loop {
                let page_limit = CODEX_HISTORY_PAGE_SIZE
                    .min(MAX_CODEX_HISTORY_TURNS_PER_THREAD.saturating_sub(offset));
                if page_limit == 0 {
                    let extra = turn_query.query_row(
                        rusqlite::params![projected_id, 1_i64, offset as i64],
                        |_| Ok(()),
                    );
                    match extra {
                        Err(rusqlite::Error::QueryReturnedNoRows) => {}
                        _ => thread_failed = true,
                    }
                    break;
                }
                let rows = match turn_query.query_map(
                    rusqlite::params![projected_id, page_limit as i64, offset as i64],
                    |row| {
                        let turn_id: String = row.get(0)?;
                        Ok(HistoricalCodexTurn {
                            turn_digest: opaque_digest(&turn_id),
                            status: row.get(1)?,
                            completed_at: row.get(2)?,
                        })
                    },
                ) {
                    Ok(rows) => rows,
                    Err(_) => {
                        thread_failed = true;
                        break;
                    }
                };
                let mut page = Vec::new();
                for row in rows {
                    match row {
                        Ok(turn) => page.push(turn),
                        Err(_) => {
                            thread_failed = true;
                            break;
                        }
                    }
                }
                if thread_failed {
                    break;
                }
                let page_len = page.len();
                for turn in page {
                    total_history_rows += 1;
                    if total_history_rows > MAX_CODEX_HISTORY_TOTAL_ROWS {
                        thread_failed = true;
                        break;
                    }
                    if wanted_turns.contains(&turn.turn_digest) {
                        exact_turns
                            .entry(turn.turn_digest.clone())
                            .or_default()
                            .push(turn);
                    }
                }
                if thread_failed || page_len < page_limit {
                    break;
                }
                offset += page_len;
            }
            if thread_failed {
                break;
            }
        }
        if thread_failed {
            continue;
        }
        for (agent_key, turn_digest, updated_at) in waiting_cards {
            let Some(matches) = exact_turns.get(&turn_digest) else {
                continue;
            };
            if matches.len() != 1 {
                continue;
            }
            let turn = &matches[0];
            let phase = match turn.status.as_str() {
                "completed" => AgentPhase::Completed,
                "failed" => AgentPhase::Failed,
                "interrupted" => AgentPhase::Cancelled,
                _ => continue,
            };
            let Some(seconds) = turn.completed_at else {
                continue;
            };
            let Some(terminal_at) = DateTime::<Utc>::from_timestamp(seconds, 0) else {
                continue;
            };
            let Ok(requested_at) = DateTime::parse_from_rfc3339(&updated_at) else {
                continue;
            };
            if terminal_at < requested_at.with_timezone(&Utc) {
                continue;
            }
            resolutions.push(HistoricalCodexResolution {
                agent_key,
                expected_session_id: format!("session:{session_digest}"),
                expected_agent_id: format!("turn:{turn_digest}"),
                requested_at: updated_at,
                phase,
                completed_at: terminal_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            });
        }
    }
    resolutions
}

fn reconcile_historical_codex_waiting(
    store: &mut EventStore,
    resolutions: Vec<HistoricalCodexResolution>,
) -> bool {
    let mut changed = false;
    for resolution in resolutions {
        let Some(agent) = store.agents.get_mut(&resolution.agent_key) else {
            continue;
        };
        if agent.provider != Provider::Codex
            || agent.session_id != resolution.expected_session_id
            || agent.agent_id != resolution.expected_agent_id
            || agent.updated_at != resolution.requested_at
            || agent.input_attention.is_some()
            || !matches!(
                agent.phase,
                AgentPhase::WaitingInput | AgentPhase::WaitingApproval
            )
        {
            continue;
        }
        let Ok(requested_at) = DateTime::parse_from_rfc3339(&agent.updated_at) else {
            continue;
        };
        let Ok(completed_at) = DateTime::parse_from_rfc3339(&resolution.completed_at) else {
            continue;
        };
        if completed_at < requested_at {
            continue;
        }
        agent.phase = resolution.phase;
        agent.progress = AgentProgress::unavailable();
        agent.current_action = match resolution.phase {
            AgentPhase::Failed => "Ход в Codex завершился с ошибкой".to_string(),
            AgentPhase::Cancelled => "Ход в Codex остановлен".to_string(),
            _ => "Завершил ход в Codex".to_string(),
        };
        agent.updated_at = resolution.completed_at.clone();
        agent.result = Some(match resolution.phase {
            AgentPhase::Failed => "Ход Codex завершился с ошибкой".to_string(),
            AgentPhase::Cancelled => "Ход Codex остановлен".to_string(),
            _ => "Ход Codex завершён".to_string(),
        });
        agent.unread = true;
        changed = true;
    }
    if changed {
        store.revision = store.revision.saturating_add(1);
        store.persist();
    }
    changed
}

fn opaque_digest(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

fn safe_discovery_label(value: Option<&str>, fallback: &str, max_chars: usize) -> String {
    let Some(value) = value else {
        return fallback.to_string();
    };
    let cleaned = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() || contains_sensitive_marker(&cleaned) {
        return fallback.to_string();
    }
    cleaned.chars().take(max_chars).collect()
}

fn safe_assistant_status(value: &str) -> Option<String> {
    let cleaned = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty()
        || contains_sensitive_marker(&cleaned)
        || serde_json::from_str::<serde_json::Value>(&cleaned).is_ok()
    {
        return None;
    }
    Some(cleaned.chars().take(160).collect())
}

fn session_names(path: &Path) -> HashMap<String, String> {
    let Ok(contents) = fs::read_to_string(path) else {
        return HashMap::new();
    };
    contents
        .lines()
        .filter_map(|line| serde_json::from_str::<SessionIndexRow>(line).ok())
        .map(|row| {
            let label = safe_discovery_label(Some(&row.thread_name), "Задача Codex", 120);
            (row.id, label)
        })
        .collect()
}

#[derive(Debug, Deserialize)]
struct RolloutEnvelope {
    timestamp: Option<String>,
    #[serde(rename = "type")]
    record_type: String,
    payload: RolloutPayload,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum RolloutPayload {
    TaskStarted {
        turn_id: String,
    },
    AgentMessage {
        message: String,
    },
    TaskComplete {
        turn_id: String,
    },
    TurnAborted {
        turn_id: String,
    },
    FunctionCall {
        name: String,
        call_id: String,
        #[serde(default)]
        arguments: Option<serde_json::Value>,
    },
    FunctionCallOutput {
        call_id: String,
        #[serde(default)]
        output: Option<serde_json::Value>,
    },
    Message {
        role: String,
        content: serde_json::Value,
    },
    #[serde(other)]
    Other,
}

#[derive(Clone, Default)]
struct RolloutState {
    generation: Option<String>,
    source_cursor: u64,
    active_turn: Option<String>,
    started_at: Option<String>,
    completed_turn: Option<String>,
    completed_at: Option<String>,
    interrupted_turn: Option<String>,
    interrupted_at: Option<String>,
    last_message: Option<String>,
    pending_input_call: Option<String>,
    pending_async_input: AsyncInputAttention,
    resolved_async_items: HashSet<(String, usize)>,
}

impl RolloutState {
    fn is_working(&self) -> Option<bool> {
        self.active_turn.as_ref().map(|turn_id| !turn_id.is_empty())
    }

    fn is_waiting_input(&self) -> bool {
        self.is_working() == Some(true) && self.pending_input_call.is_some()
    }

    fn input_attention(&self) -> Option<InputAttentionPayload> {
        let pending_count = self.pending_async_input.confirmed_count();
        (pending_count > 0).then_some(InputAttentionPayload { pending_count })
    }
}

fn async_question_count(arguments: Option<serde_json::Value>) -> Option<usize> {
    let arguments = match arguments? {
        serde_json::Value::String(encoded) => {
            serde_json::from_str::<serde_json::Value>(&encoded).ok()?
        }
        value => value,
    };
    arguments.get("questions")?.as_array().map(Vec::len)
}

fn async_submission_was_accepted(output: Option<&serde_json::Value>) -> bool {
    let Some(serde_json::Value::String(encoded)) = output else {
        return false;
    };
    let Ok(result) = serde_json::from_str::<serde_json::Value>(encoded) else {
        return false;
    };
    result.get("accepted").and_then(serde_json::Value::as_bool) == Some(true)
}

fn apply_human_question_reply_envelope(
    state: &mut RolloutState,
    envelope: &serde_json::Value,
) -> bool {
    let Some(entries) = envelope.as_array() else {
        return false;
    };
    let mut resolved = false;
    for entry in entries {
        if entry.get("question").is_none() || entry.get("answer").is_none() {
            continue;
        }
        let Some(encoded_id) = entry
            .get("questionItemId")
            .and_then(serde_json::Value::as_str)
        else {
            continue;
        };
        if encoded_id.len() > 1024 {
            continue;
        }
        let Ok(item_id) = serde_json::from_str::<serde_json::Value>(encoded_id) else {
            continue;
        };
        let Some(item_id) = item_id.as_array() else {
            continue;
        };
        if item_id.len() != 3 || item_id[0].as_str() != Some("request_user_input_async") {
            continue;
        }
        let Some(call_id) = item_id[1]
            .as_str()
            .filter(|value| !value.is_empty() && value.trim() == *value && value.len() <= 256)
        else {
            continue;
        };
        let Some(index) = item_id[2]
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .filter(|index| *index < 32)
        else {
            continue;
        };
        let item_resolved = state.pending_async_input.resolve(call_id, index);
        if item_resolved {
            state
                .resolved_async_items
                .insert((call_id.to_string(), index));
        }
        resolved |= item_resolved;
    }
    resolved
}

fn apply_human_question_reply_content(
    state: &mut RolloutState,
    content: &serde_json::Value,
) -> bool {
    let texts = match content {
        serde_json::Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(serde_json::Value::as_str))
            .collect::<Vec<_>>(),
        serde_json::Value::String(text) => vec![text.as_str()],
        _ => Vec::new(),
    };
    let mut resolved = false;
    for text in texts {
        if text.len() > MAX_ASYNC_QUESTION_REPLY_BYTES {
            continue;
        }
        let Some(inner) = text
            .trim()
            .strip_prefix("<send_user_message_question_reply>")
            .and_then(|inner| inner.strip_suffix("</send_user_message_question_reply>"))
        else {
            continue;
        };
        let Ok(envelope) = serde_json::from_str::<serde_json::Value>(inner.trim()) else {
            continue;
        };
        resolved |= apply_human_question_reply_envelope(state, &envelope);
    }
    resolved
}

#[derive(Clone)]
struct CachedRolloutState {
    length: u64,
    generation: String,
    state: RolloutState,
}

static CODEX_ROLLOUT_STATES: OnceLock<Mutex<HashMap<PathBuf, CachedRolloutState>>> =
    OnceLock::new();

fn apply_rollout_record(line: &str, state: &mut RolloutState) -> bool {
    let Ok(envelope) = serde_json::from_str::<RolloutEnvelope>(line) else {
        return false;
    };
    let timestamp = envelope
        .timestamp
        .filter(|value| DateTime::parse_from_rfc3339(value).is_ok());
    match (envelope.record_type.as_str(), envelope.payload) {
        ("event_msg", RolloutPayload::TaskStarted { turn_id }) => {
            if turn_id.trim().is_empty() {
                return false;
            }
            state.active_turn = Some(turn_id);
            state.started_at = timestamp;
            state.completed_turn = None;
            state.completed_at = None;
            state.interrupted_turn = None;
            state.interrupted_at = None;
            state.last_message = None;
            state.pending_input_call = None;
            state.pending_async_input.discard_unconfirmed();
            true
        }
        ("event_msg", RolloutPayload::AgentMessage { message }) => {
            if let Some(message) = safe_assistant_status(&message) {
                state.last_message = Some(message);
            }
            false
        }
        ("event_msg", RolloutPayload::TaskComplete { turn_id }) => {
            if !turn_id.trim().is_empty() {
                state.completed_turn = Some(turn_id);
            }
            state.interrupted_turn = None;
            state.interrupted_at = None;
            state.completed_at = timestamp;
            state.active_turn = Some(String::new());
            state.pending_input_call = None;
            state.pending_async_input.discard_unconfirmed();
            true
        }
        ("event_msg", RolloutPayload::TurnAborted { turn_id }) => {
            // Keep interrupted evidence outside the successful-completion lanes.
            // A tail-only abort is valid, while a late abort cannot stop another turn.
            if turn_id.trim().is_empty()
                || timestamp.is_none()
                || state.completed_turn.is_some()
                || state
                    .active_turn
                    .as_deref()
                    .is_some_and(|active| !active.is_empty() && active != turn_id)
                || state
                    .interrupted_turn
                    .as_deref()
                    .is_some_and(|done| done != turn_id)
            {
                return false;
            }
            if state.interrupted_turn.is_none() {
                state.interrupted_turn = Some(turn_id);
                state.interrupted_at = timestamp;
                state.active_turn = Some(String::new());
                state.pending_input_call = None;
                state.pending_async_input.discard_unconfirmed();
                state.last_message = None;
            }
            true
        }
        (
            "response_item",
            RolloutPayload::FunctionCall {
                name,
                call_id,
                arguments: _,
            },
        ) if matches!(
            name.as_str(),
            "request_user_input" | "functions.request_user_input"
        ) && !call_id.trim().is_empty() =>
        {
            state.pending_input_call = Some(call_id);
            true
        }
        (
            "response_item",
            RolloutPayload::FunctionCall {
                name,
                call_id,
                arguments,
            },
        ) if matches!(
            name.as_str(),
            "request_user_input_async" | "functions.request_user_input_async"
        ) =>
        {
            let Some(question_count) = async_question_count(arguments) else {
                return false;
            };
            state
                .pending_async_input
                .register_call(&call_id, question_count)
        }
        ("response_item", RolloutPayload::FunctionCallOutput { call_id, output: _ })
            if state.pending_input_call.as_deref() == Some(call_id.as_str()) =>
        {
            state.pending_input_call = None;
            true
        }
        ("response_item", RolloutPayload::FunctionCallOutput { call_id, output })
            if state.pending_async_input.has_call(&call_id) =>
        {
            if async_submission_was_accepted(output.as_ref()) {
                state.pending_async_input.confirm_call(&call_id);
            } else {
                state.pending_async_input.reject_unconfirmed_call(&call_id);
            }
            true
        }
        ("response_item", RolloutPayload::Message { role, content }) if role == "user" => {
            apply_human_question_reply_content(state, &content)
        }
        _ => false,
    }
}

fn scan_rollout_range(
    file: &mut fs::File,
    start: u64,
    end: u64,
    skip_partial_first_line: bool,
    state: &mut RolloutState,
) -> Option<(bool, u64, u64)> {
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut reader = BufReader::new(file.take(end.saturating_sub(start)));
    let mut consumed = start;
    if skip_partial_first_line {
        let mut partial = Vec::new();
        reader.read_until(b'\n', &mut partial).ok()?;
        if !partial.is_empty() && partial.last() != Some(&b'\n') {
            let consumed_end = start.saturating_add(partial.len() as u64);
            #[cfg(test)]
            ROLLOUT_SCAN_BYTES.with(|value| {
                value.set(
                    value
                        .get()
                        .saturating_add(consumed_end.saturating_sub(start)),
                )
            });
            return Some((false, start, consumed_end));
        }
        consumed += partial.len() as u64;
    }
    let mut line = Vec::new();
    let mut saw_lifecycle = false;
    let mut safe_pos = consumed;
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).ok()? == 0 {
            break;
        }
        let line_len = line.len() as u64;
        consumed += line_len;
        if line.last() == Some(&b'\n') {
            safe_pos = consumed;
            if let Ok(line) = std::str::from_utf8(&line) {
                saw_lifecycle |= apply_rollout_record(line, state);
            }
        } else {
            // Keep incomplete UTF-8 and partial JSON outside the safe cursor;
            // the next incremental pass rereads them from the prior newline.
            break;
        }
    }
    #[cfg(test)]
    ROLLOUT_SCAN_BYTES
        .with(|value| value.set(value.get().saturating_add(consumed.saturating_sub(start))));
    Some((saw_lifecycle, safe_pos, consumed))
}

fn scan_recent_attention_seed(
    file: &mut fs::File,
    length: u64,
    extra_bytes: u64,
    attention: &AsyncInputAttention,
) -> Option<(AsyncInputAttention, HashSet<(String, usize)>)> {
    let scan_len = MAX_ROLLOUT_TAIL_BYTES.saturating_add(extra_bytes);
    let start = length.saturating_sub(scan_len);
    let mut seed = RolloutState {
        pending_async_input: attention.clone(),
        ..RolloutState::default()
    };
    scan_rollout_range(file, start, length, start > 0, &mut seed)?;
    Some((seed.pending_async_input, seed.resolved_async_items))
}

fn rollout_generation(path: &Path, file: &mut fs::File, length: u64) -> Option<String> {
    let metadata = file.metadata().ok()?;
    let mut hasher = Sha256::new();
    hasher.update(path.to_string_lossy().as_bytes());
    if let Some(identity) = registry_file_identity(&metadata, Some(file)) {
        hasher.update(identity.volume.to_le_bytes());
        hasher.update(identity.index);
    } else {
        let created = metadata
            .created()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .unwrap_or_default();
        hasher.update(created.as_nanos().to_le_bytes());
    }
    let mut sample = vec![0u8; usize::try_from(length.min(128)).ok()?];
    file.seek(SeekFrom::Start(0)).ok()?;
    file.read_exact(&mut sample).ok()?;
    hasher.update(&sample);
    Some(format!("{:x}", hasher.finalize()))
}

fn apply_archived_attention_filter(
    thread_id: &str,
    state: &mut RolloutState,
    history: &input_attention_archive::ArchiveHistory,
) {
    let Some(generation) = state.generation.as_deref() else {
        return;
    };
    let archived = history
        .records()
        .iter()
        .filter(|record| record.thread_id == thread_id && record.generation == generation)
        .map(|record| (record.item.call_id.clone(), record.item.index))
        .collect::<HashSet<_>>();
    if archived.is_empty() {
        return;
    }
    if let Ok(mut value) = serde_json::to_value(&state.pending_async_input) {
        if let Some(pending) = value
            .get_mut("pending")
            .and_then(serde_json::Value::as_array_mut)
        {
            pending.retain(|item| {
                let id = item.get("call_id").and_then(serde_json::Value::as_str);
                let index = item
                    .get("index")
                    .and_then(serde_json::Value::as_u64)
                    .map(|n| n as usize);
                let confirmed = item
                    .get("confirmed")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                !(confirmed
                    && id
                        .zip(index)
                        .is_some_and(|(id, index)| archived.contains(&(id.to_owned(), index))))
            });
        }
        if let Ok(filtered) = serde_json::from_value(value) {
            state.pending_async_input = filtered;
        }
    }
}

fn rollout_checkpoint_key(canonical_path: &Path) -> String {
    opaque_digest(&canonical_path.to_string_lossy())
}

fn rollout_recovery_complete(path: &Path, sessions_root: &Path) -> bool {
    let Ok(canonical_path) = fs::canonicalize(path) else {
        return false;
    };
    let Ok(canonical_root) = fs::canonicalize(sessions_root) else {
        return false;
    };
    if !canonical_path.starts_with(&canonical_root) {
        return false;
    }
    CODEX_ROLLOUT_CHECKPOINTS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .ok()
        .and_then(|checkpoints| {
            checkpoints
                .get(&rollout_checkpoint_key(&canonical_path))
                .map(|item| item.recovery_complete)
        })
        .unwrap_or(false)
}

fn advance_attention_catchup(
    file: &mut fs::File,
    checkpoint: &mut RolloutAttentionCheckpoint,
    length: u64,
    budget_bytes: u64,
) -> HashSet<(String, usize)> {
    if budget_bytes == 0 {
        checkpoint.recovery_complete = checkpoint.catchup_cursor >= length
            && !checkpoint.catchup_skipped_unknown
            && !checkpoint.catchup_skip_line;
        return HashSet::new();
    }
    if checkpoint.catchup_stalled_length == Some(length) {
        checkpoint.recovery_complete = false;
        return HashSet::new();
    }
    if checkpoint.catchup_cursor >= length {
        checkpoint.recovery_complete =
            !checkpoint.catchup_skipped_unknown && !checkpoint.catchup_skip_line;
        return HashSet::new();
    }
    let end = length.min(checkpoint.catchup_cursor.saturating_add(budget_bytes));
    let mut catchup = RolloutState {
        pending_async_input: checkpoint.catchup_attention.clone(),
        ..RolloutState::default()
    };
    if let Some((_, safe_pos, consumed_end)) = scan_rollout_range(
        file,
        checkpoint.catchup_cursor,
        end,
        checkpoint.catchup_skip_line,
        &mut catchup,
    ) {
        if consumed_end > safe_pos && (end < length || checkpoint.catchup_skip_line) {
            let partial_line_bytes = consumed_end.saturating_sub(safe_pos);
            if checkpoint.catchup_skip_line || partial_line_bytes >= MAX_ROLLOUT_EXTRA_CHUNK_BYTES {
                if safe_pos > checkpoint.catchup_cursor {
                    checkpoint.catchup_attention = catchup.pending_async_input;
                }
                checkpoint.catchup_cursor = consumed_end;
                checkpoint.catchup_skip_line = true;
                checkpoint.catchup_skipped_unknown = true;
            } else {
                // This is an ordinary record crossing the chunk edge. Re-read it from
                // its start next pass so JSON and UTF-8 are parsed as one complete line.
                if safe_pos > checkpoint.catchup_cursor {
                    checkpoint.catchup_cursor = safe_pos;
                    checkpoint.catchup_attention = catchup.pending_async_input;
                }
                checkpoint.catchup_skip_line = false;
            }
            checkpoint.catchup_stalled_length = None;
        } else if consumed_end > safe_pos {
            if safe_pos > checkpoint.catchup_cursor {
                checkpoint.catchup_cursor = safe_pos;
                checkpoint.catchup_attention = catchup.pending_async_input;
            }
            checkpoint.catchup_stalled_length = Some(length);
        } else if safe_pos > checkpoint.catchup_cursor {
            checkpoint.catchup_cursor = safe_pos;
            checkpoint.catchup_attention = catchup.pending_async_input;
            checkpoint.catchup_skip_line = false;
            checkpoint.catchup_stalled_length = None;
        }
    }
    checkpoint.recovery_complete = checkpoint.catchup_cursor >= length
        && !checkpoint.catchup_skip_line
        && !checkpoint.catchup_skipped_unknown;
    if checkpoint.recovery_complete {
        checkpoint.attention = checkpoint.catchup_attention.clone();
        checkpoint.recent_seed_complete = true;
        checkpoint.resolved_attention_items.clear();
    }
    catchup.resolved_async_items
}

fn rollout_state(path: &Path, sessions_root: &Path) -> Option<RolloutState> {
    rollout_state_with_budget(path, sessions_root, &mut RolloutPassBudget::local())
}

fn rollout_state_with_budget(
    path: &Path,
    sessions_root: &Path,
    budget: &mut RolloutPassBudget,
) -> Option<RolloutState> {
    let canonical_root = fs::canonicalize(sessions_root).ok()?;
    let canonical_path = fs::canonicalize(path).ok()?;
    if !canonical_path.starts_with(&canonical_root) {
        return None;
    }
    let mut file = fs::File::open(&canonical_path).ok()?;
    let length = file.metadata().ok()?.len();
    let generation = rollout_generation(&canonical_path, &mut file, length)?;
    let checkpoint_key = rollout_checkpoint_key(&canonical_path);

    let states = CODEX_ROLLOUT_STATES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut states = states.lock().ok()?;
    if let Some(cached) = states.get_mut(&canonical_path) {
        if cached.generation == generation && cached.length == length {
            cached.state.resolved_async_items.clear();
            if let Ok(mut checkpoints) = CODEX_ROLLOUT_CHECKPOINTS
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
            {
                if let Some(checkpoint) = checkpoints.get_mut(&checkpoint_key) {
                    checkpoint.observed_length = length;
                    let needs_seed =
                        !checkpoint.recent_seed_complete && !checkpoint.recovery_complete;
                    let needed = if needs_seed {
                        length
                            .saturating_sub(MAX_ROLLOUT_TAIL_BYTES)
                            .min(MAX_ROLLOUT_EXTRA_CHUNK_BYTES)
                    } else {
                        length
                            .saturating_sub(checkpoint.catchup_cursor)
                            .min(MAX_ROLLOUT_EXTRA_CHUNK_BYTES)
                    };
                    let extra = if !needs_seed && checkpoint.catchup_stalled_length == Some(length)
                    {
                        0
                    } else {
                        budget.grant(&checkpoint_key, needed)
                    };
                    if checkpoint.recovery_complete {
                        checkpoint.recent_seed_complete = true;
                    } else if needs_seed && budget.is_seed_grant(&checkpoint_key) && extra > 0 {
                        if let Some((seeded, resolved)) = scan_recent_attention_seed(
                            &mut file,
                            length,
                            extra,
                            &checkpoint.attention,
                        ) {
                            checkpoint.attention = seeded;
                            checkpoint.recent_seed_complete = true;
                            cached.state.resolved_async_items =
                                record_resolved_attention_items(checkpoint, &resolved);
                        }
                    } else {
                        let resolved = advance_attention_catchup(
                            &mut file,
                            checkpoint,
                            length,
                            if needs_seed { 0 } else { extra },
                        );
                        cached.state.resolved_async_items =
                            record_resolved_attention_items(checkpoint, &resolved);
                    }
                    if checkpoint.recovery_complete {
                        cached.state.pending_async_input = checkpoint.attention.clone();
                    } else if checkpoint.recent_seed_complete {
                        cached.state.pending_async_input = checkpoint.attention.clone();
                    }
                }
            }
            let result = cached.state.clone();
            let mut result = result;
            result.generation = Some(generation.clone());
            cached.state.resolved_async_items.clear();
            return Some(result);
        }
        if cached.generation == generation && cached.length < length {
            cached.state.resolved_async_items.clear();
            let tail_start = length.saturating_sub(MAX_ROLLOUT_TAIL_BYTES);
            let (_, scanned_safe, _) = scan_rollout_range(
                &mut file,
                tail_start,
                length,
                tail_start > 0,
                &mut cached.state,
            )?;
            let safe_pos = if scanned_safe > tail_start {
                scanned_safe
            } else {
                cached.length
            };
            cached.length = safe_pos;
            cached.state.source_cursor = safe_pos;
            if let Some((checkpoint, resolved)) = CODEX_ROLLOUT_CHECKPOINTS
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .ok()
                .and_then(|mut checkpoints| {
                    checkpoints.get_mut(&checkpoint_key).map(|value| {
                        value.observed_length = length;
                        value.safe_cursor = safe_pos;
                        value.attention = cached.state.pending_async_input.clone();
                        let needs_seed = !value.recent_seed_complete && !value.recovery_complete;
                        let needed = if needs_seed {
                            length
                                .saturating_sub(MAX_ROLLOUT_TAIL_BYTES)
                                .min(MAX_ROLLOUT_EXTRA_CHUNK_BYTES)
                        } else {
                            length
                                .saturating_sub(value.catchup_cursor)
                                .min(MAX_ROLLOUT_EXTRA_CHUNK_BYTES)
                        };
                        let extra = if !needs_seed && value.catchup_stalled_length == Some(length) {
                            0
                        } else {
                            budget.grant(&checkpoint_key, needed)
                        };
                        let mut resolved = record_resolved_attention_items(
                            value,
                            &cached.state.resolved_async_items,
                        );
                        if value.recovery_complete {
                            if value.catchup_cursor >= length {
                                value.recent_seed_complete = true;
                            } else {
                                value.recovery_complete = false;
                                let caught =
                                    advance_attention_catchup(&mut file, value, length, extra);
                                resolved.extend(record_resolved_attention_items(value, &caught));
                            }
                        } else if needs_seed && budget.is_seed_grant(&checkpoint_key) && extra > 0 {
                            match scan_recent_attention_seed(
                                &mut file,
                                length,
                                extra,
                                &value.attention,
                            ) {
                                Some((seeded, seed_resolutions)) => {
                                    value.attention = seeded;
                                    value.recent_seed_complete = true;
                                    resolved.extend(record_resolved_attention_items(
                                        value,
                                        &seed_resolutions,
                                    ));
                                }
                                None => {}
                            }
                        } else {
                            let caught = advance_attention_catchup(
                                &mut file,
                                value,
                                length,
                                if needs_seed { 0 } else { extra },
                            );
                            resolved.extend(record_resolved_attention_items(value, &caught));
                        }
                        (value.clone(), resolved)
                    })
                })
            {
                if checkpoint.recovery_complete {
                    cached.state.pending_async_input = checkpoint.attention.clone();
                } else if checkpoint.recent_seed_complete {
                    cached.state.pending_async_input = checkpoint.attention;
                }
                cached.state.resolved_async_items.extend(resolved);
            }
            let result = cached.state.clone();
            let mut result = result;
            result.generation = Some(generation.clone());
            cached.state.resolved_async_items.clear();
            return Some(result);
        }
    }

    let mut checkpoints = CODEX_ROLLOUT_CHECKPOINTS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .ok()?;
    let mut checkpoint = checkpoints
        .get(&checkpoint_key)
        .filter(|checkpoint| checkpoint.generation == generation && checkpoint.is_valid(length))
        .cloned();
    let mut state = RolloutState::default();
    let mut safe_pos;
    if let Some(saved) = checkpoint.as_mut() {
        state.pending_async_input = saved.attention.clone();
        let needs_seed = !saved.recent_seed_complete && !saved.recovery_complete;
        let grant_need = if needs_seed {
            length
                .saturating_sub(MAX_ROLLOUT_TAIL_BYTES)
                .min(MAX_ROLLOUT_EXTRA_CHUNK_BYTES)
        } else {
            length
                .saturating_sub(saved.catchup_cursor)
                .min(MAX_ROLLOUT_EXTRA_CHUNK_BYTES)
        };
        let extra = if !needs_seed && saved.catchup_stalled_length == Some(length) {
            0
        } else {
            budget.grant(&checkpoint_key, grant_need)
        };
        if saved.recovery_complete && saved.observed_length >= length {
            let start = length.saturating_sub(MAX_ROLLOUT_TAIL_BYTES);
            let (_, scanned_safe, _) =
                scan_rollout_range(&mut file, start, length, start > 0, &mut state)?;
            if scanned_safe > start {
                saved.attention = state.pending_async_input.clone();
            }
            state.resolved_async_items =
                record_resolved_attention_items(saved, &state.resolved_async_items);
            saved.recent_seed_complete = true;
            safe_pos = if scanned_safe > start {
                scanned_safe
            } else {
                saved.safe_cursor.min(length)
            };
        } else if needs_seed && budget.is_seed_grant(&checkpoint_key) && extra > 0 {
            let start = length.saturating_sub(MAX_ROLLOUT_TAIL_BYTES.saturating_add(extra));
            let (_, scanned_safe, _) =
                scan_rollout_range(&mut file, start, length, start > 0, &mut state)?;
            saved.attention = state.pending_async_input.clone();
            saved.recent_seed_complete = true;
            state.resolved_async_items =
                record_resolved_attention_items(saved, &state.resolved_async_items);
            safe_pos = if scanned_safe > start {
                scanned_safe
            } else {
                saved.safe_cursor.min(length)
            };
        } else {
            let start = length.saturating_sub(MAX_ROLLOUT_TAIL_BYTES);
            let (_, scanned_safe, _) =
                scan_rollout_range(&mut file, start, length, start > 0, &mut state)?;
            if scanned_safe > saved.safe_cursor {
                saved.attention = state.pending_async_input.clone();
            }
            safe_pos = if scanned_safe > start {
                scanned_safe
            } else {
                saved.safe_cursor.min(length)
            };
            state.resolved_async_items =
                record_resolved_attention_items(saved, &state.resolved_async_items);
            let resolved = advance_attention_catchup(
                &mut file,
                saved,
                length,
                if needs_seed { 0 } else { extra },
            );
            state
                .resolved_async_items
                .extend(record_resolved_attention_items(saved, &resolved));
            if saved.recovery_complete || saved.recent_seed_complete {
                state.pending_async_input = saved.attention.clone();
            }
        }
        saved.observed_length = length;
        saved.safe_cursor = safe_pos;
        state.pending_async_input = saved.attention.clone();
    } else {
        let seed_need = length
            .saturating_sub(MAX_ROLLOUT_TAIL_BYTES)
            .min(MAX_ROLLOUT_EXTRA_CHUNK_BYTES);
        let extra = budget.grant(&checkpoint_key, seed_need);
        let start = length.saturating_sub(MAX_ROLLOUT_TAIL_BYTES.saturating_add(extra));
        let (_, scanned_safe, _) =
            scan_rollout_range(&mut file, start, length, start > 0, &mut state)?;
        safe_pos = scanned_safe;
        checkpoint = Some(RolloutAttentionCheckpoint {
            generation: generation.clone(),
            observed_length: length,
            safe_cursor: safe_pos,
            attention: state.pending_async_input.clone(),
            catchup_cursor: 0,
            catchup_attention: AsyncInputAttention::default(),
            catchup_skip_line: false,
            catchup_skipped_unknown: false,
            catchup_stalled_length: None,
            recent_seed_complete: length <= MAX_ROLLOUT_TAIL_BYTES || extra >= seed_need,
            resolved_attention_items: Vec::new(),
            recovery_complete: length == 0,
        });
        if let Some(checkpoint) = checkpoint.as_mut() {
            state.resolved_async_items =
                record_resolved_attention_items(checkpoint, &state.resolved_async_items);
        }
    }
    let checkpoint = checkpoint?;
    let cursor_key = checkpoint_key;
    checkpoints.insert(cursor_key, checkpoint);
    drop(checkpoints);
    state.source_cursor = safe_pos;
    state.generation = Some(generation.clone());
    states.insert(
        canonical_path,
        CachedRolloutState {
            length: safe_pos,
            generation,
            state: state.clone(),
        },
    );
    Some(state)
}

fn is_guardian_thread(thread_source: Option<&str>, source: Option<&str>) -> bool {
    match thread_source {
        Some("subagent") | Some("guardian_review") => {}
        _ => return false,
    }
    let Some(source_json) = source else {
        return false;
    };
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(source_json) else {
        return false;
    };
    parsed
        .get("subagent")
        .and_then(|s| s.get("other"))
        .and_then(|o| o.as_str())
        .is_some_and(|v| v == "guardian")
}

fn recover_codex_root_key(thread_id: &str) -> String {
    let digest = opaque_digest(thread_id);
    format!("codex:session:{digest}:bootstrap-root:{digest}")
}

fn recover_codex_child_key(parent_id: &str, child_id: &str) -> String {
    let session_digest = opaque_digest(parent_id);
    let agent_digest = opaque_digest(child_id);
    format!("codex:session:{session_digest}:bootstrap-child:{agent_digest}")
}

fn collect_guardian_excluded_keys(
    connection: &Connection,
) -> Result<HashSet<String>, rusqlite::Error> {
    let mut excluded = HashSet::new();
    let mut stmt = connection.prepare(
        "SELECT t.id, e.parent_thread_id, t.thread_source, t.source \
         FROM threads t \
         LEFT JOIN thread_spawn_edges e ON e.child_thread_id = t.id",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    })?;
    for row in rows {
        let (thread_id, parent_id, thread_source, source) = row?;
        if is_guardian_thread(thread_source.as_deref(), source.as_deref()) {
            excluded.insert(recover_codex_root_key(&thread_id));
            if let Some(ref parent_id) = parent_id {
                excluded.insert(recover_codex_child_key(parent_id, &thread_id));
            }
        }
    }
    Ok(excluded)
}

fn threads_has_physical_rowid(connection: &Connection) -> Result<bool, rusqlite::Error> {
    let ordinary_table = {
        let mut statement =
            connection.prepare("SELECT type FROM sqlite_schema WHERE name=?1 COLLATE NOCASE")?;
        let mut rows = statement.query(["threads"])?;
        match rows.next()? {
            Some(row) => row.get::<_, String>(0)?.eq_ignore_ascii_case("table"),
            None => false,
        }
    };
    if !ordinary_table {
        return Ok(false);
    }
    let mut statement = connection.prepare("PRAGMA table_info(threads)")?;
    let columns = statement.query_map([], |row| row.get::<_, String>(1))?;
    for column in columns {
        if column?.eq_ignore_ascii_case("rowid") {
            return Ok(false);
        }
    }
    Ok(true)
}

fn collect_guardian_and_navigation_metadata(
    connection: &Connection,
) -> Result<
    (
        HashSet<String>,
        Option<HashMap<String, Option<String>>>,
        bool,
    ),
    rusqlite::Error,
> {
    match threads_has_physical_rowid(connection) {
        Ok(true) => {}
        Ok(false) | Err(_) => {
            return Ok((collect_guardian_excluded_keys(connection)?, None, false));
        }
    }
    let mut statement = match connection.prepare(
        "SELECT t.rowid, t.id, e.parent_thread_id, t.thread_source, t.source, t.archived, \
                EXISTS(SELECT 1 FROM thread_spawn_edges x WHERE x.child_thread_id = t.id) \
         FROM threads t \
         LEFT JOIN thread_spawn_edges e ON e.child_thread_id = t.id",
    ) {
        Ok(statement) => statement,
        Err(_) => return Ok((collect_guardian_excluded_keys(connection)?, None, false)),
    };
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, i64>(5),
            row.get::<_, bool>(6),
        ))
    })?;
    let mut excluded = HashSet::new();
    let mut navigation_targets: Option<HashMap<String, Option<String>>> = Some(HashMap::new());
    let mut navigation_rowids = HashSet::new();
    let mut navigation_count = 0_usize;
    for row in rows {
        let (rowid, thread_id, parent_id, thread_source, source, archived, has_child) = row?;
        if is_guardian_thread(thread_source.as_deref(), source.as_deref()) {
            excluded.insert(recover_codex_root_key(&thread_id));
            if let Some(ref parent_id) = parent_id {
                excluded.insert(recover_codex_child_key(parent_id, &thread_id));
            }
        }

        if navigation_targets.is_none() {
            continue;
        }
        if !navigation_rowids.insert(rowid) {
            continue;
        }
        navigation_count += 1;
        if navigation_count > MAX_CODEX_NAVIGATION_IDENTITIES {
            navigation_targets = None;
            continue;
        }
        let (Ok(archived), Ok(has_child)) = (archived, has_child) else {
            navigation_targets = None;
            continue;
        };
        let digest = opaque_digest(&thread_id);
        let eligible = archived == 0
            && !has_child
            && valid_codex_thread_id(&thread_id)
            && !is_guardian_thread(thread_source.as_deref(), source.as_deref());
        let Some(targets) = navigation_targets.as_mut() else {
            continue;
        };
        if targets.contains_key(&digest) {
            targets.insert(digest, None);
        } else {
            targets.insert(digest, eligible.then_some(thread_id));
        }
    }
    Ok((excluded, navigation_targets, true))
}

fn discovered_event(
    thread_id: &str,
    agent_source_id: &str,
    parent_source_id: Option<&str>,
    cwd: &str,
    task_title: &str,
    action: &str,
    phase: AgentPhase,
    updated_at_ms: i64,
    child: bool,
) -> Option<AgentEvent> {
    let occurred_at = DateTime::<Utc>::from_timestamp_millis(updated_at_ms)?.to_rfc3339();
    let normalized_cwd = cwd.trim().to_lowercase();
    let project_name = Path::new(cwd)
        .file_name()
        .and_then(|value| value.to_str())
        .map(|value| safe_discovery_label(Some(value), "Проект", 120))
        .unwrap_or_else(|| "Без проекта".to_string());
    let session_digest = opaque_digest(thread_id);
    let agent_digest = opaque_digest(agent_source_id);
    let agent_id = if child {
        format!("bootstrap-child:{agent_digest}")
    } else {
        format!("bootstrap-root:{agent_digest}")
    };
    let parent_agent_id = parent_source_id
        .map(opaque_digest)
        .map(|digest| format!("bootstrap-root:{digest}"));
    let event_seed =
        format!("{thread_id}\0{agent_source_id}\0{updated_at_ms}\0{phase:?}\0{action}");
    Some(AgentEvent {
        protocol_version: PROTOCOL_VERSION.to_string(),
        event_id: format!("bootstrap:{}", opaque_digest(&event_seed)),
        sequence: u64::try_from(updated_at_ms).ok()?,
        occurred_at: occurred_at.clone(),
        provider: Provider::Codex,
        session_id: format!("session:{session_digest}"),
        agent_id,
        parent_agent_id,
        event_type: EventType::Discovered,
        payload: EventPayload {
            project: Some(ProjectPayload {
                id: format!("project:{}", opaque_digest(&normalized_cwd)),
                name: project_name,
                path: None,
            }),
            task: Some(TaskPayload {
                title: safe_discovery_label(Some(task_title), "Задача Codex", 120),
                detail: None,
            }),
            phase: Some(phase),
            progress: (!phase.is_terminal() && phase != AgentPhase::WaitingInput).then_some(
                EventProgress {
                    kind: ProgressKind::Activity,
                    current: None,
                    total: None,
                    label: action.to_string(),
                    source: ProgressSource::Inferred,
                },
            ),
            current_action: Some(action.to_string()),
            started_at: matches!(phase, AgentPhase::Working | AgentPhase::Planning)
                .then_some(occurred_at.clone()),
            navigation: Some(NavigationPayload {
                kind: "task".to_string(),
                label: "Открыть в Codex".to_string(),
                target: agent_source_id.to_string(),
            }),
            result: phase.is_terminal().then_some(ResultPayload {
                summary: action.to_string(),
                outcome: if phase == AgentPhase::Cancelled {
                    ResultOutcome::Cancelled
                } else {
                    ResultOutcome::Success
                },
                completed_at: occurred_at.clone(),
                unread: true,
            }),
            ..EventPayload::default()
        },
    })
}

const CODEX_RECENT_ROOTS_INDEXED_SQL: &str = "WITH candidate_ids AS MATERIALIZED (\
         SELECT id FROM threads INDEXED BY idx_threads_updated_at_ms WHERE updated_at_ms >= ?1 \
         UNION ALL \
         SELECT id FROM threads INDEXED BY idx_threads_updated_at_ms \
         WHERE updated_at_ms IS NULL AND updated_at * 1000 >= ?1\
     ) \
     SELECT t.id, t.cwd, t.rollout_path, \
            COALESCE(t.updated_at_ms, t.updated_at * 1000) \
     FROM candidate_ids c CROSS JOIN threads t ON t.id = c.id \
     WHERE t.archived = 0 \
       AND COALESCE(t.updated_at_ms, t.updated_at * 1000) >= ?1 \
       AND NOT EXISTS (SELECT 1 FROM thread_spawn_edges e WHERE e.child_thread_id = t.id) \
     ORDER BY t.rowid";

const CODEX_RECENT_ROOTS_LEGACY_SQL: &str = "SELECT t.id, t.cwd, t.rollout_path, \
            COALESCE(t.updated_at_ms, t.updated_at * 1000) \
     FROM threads t \
     WHERE t.archived = 0 \
       AND COALESCE(t.updated_at_ms, t.updated_at * 1000) >= ?1 \
       AND NOT EXISTS (SELECT 1 FROM thread_spawn_edges e WHERE e.child_thread_id = t.id)";

fn prepare_codex_recent_roots(
    connection: &Connection,
) -> Result<(rusqlite::Statement<'_>, bool), rusqlite::Error> {
    match connection.prepare(CODEX_RECENT_ROOTS_INDEXED_SQL) {
        Ok(statement) => Ok((statement, true)),
        Err(_) => connection
            .prepare(CODEX_RECENT_ROOTS_LEGACY_SQL)
            .map(|statement| (statement, false)),
    }
}

const CODEX_OPEN_CHILDREN_INDEXED_SQL: &str = "WITH candidate_ids AS MATERIALIZED (\
         SELECT id FROM threads INDEXED BY idx_threads_updated_at_ms WHERE updated_at_ms >= ?1 \
         UNION ALL \
         SELECT id FROM threads INDEXED BY idx_threads_updated_at_ms \
         WHERE updated_at_ms IS NULL AND updated_at * 1000 >= ?1\
     ) \
     SELECT e.parent_thread_id, t.id, t.cwd, t.agent_nickname, t.rollout_path, \
            COALESCE(t.updated_at_ms, t.updated_at * 1000) \
     FROM candidate_ids c CROSS JOIN threads t ON t.id = c.id \
     JOIN thread_spawn_edges e ON e.child_thread_id = t.id \
     WHERE e.status = 'open' AND t.archived = 0 \
       AND COALESCE(t.updated_at_ms, t.updated_at * 1000) >= ?1 \
     ORDER BY t.rowid";

const CODEX_OPEN_CHILDREN_LEGACY_SQL: &str =
    "SELECT e.parent_thread_id, t.id, t.cwd, t.agent_nickname, t.rollout_path, \
            COALESCE(t.updated_at_ms, t.updated_at * 1000) \
     FROM thread_spawn_edges e \
     JOIN threads t ON t.id = e.child_thread_id \
     WHERE e.status = 'open' AND t.archived = 0 \
       AND COALESCE(t.updated_at_ms, t.updated_at * 1000) >= ?1";

fn threads_id_is_unique(connection: &Connection) -> Result<bool, rusqlite::Error> {
    let mut statement = connection.prepare("PRAGMA table_info(threads)")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(1)?, row.get::<_, i64>(5)?))
    })?;
    let mut primary_key_columns = 0_i64;
    let mut id_is_sole_primary_key = false;
    for row in rows {
        let (name, primary_key_position) = row?;
        if primary_key_position > 0 {
            primary_key_columns += 1;
            id_is_sole_primary_key = name.eq_ignore_ascii_case("id") && primary_key_position == 1;
        }
    }
    if primary_key_columns != 1 || !id_is_sole_primary_key {
        return Ok(false);
    }
    // SQLite permits NULL in a non-INTEGER PRIMARY KEY on ordinary rowid tables.
    // The indexed join must not change the legacy query's row/error behavior there.
    let has_null_id: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM threads WHERE id IS NULL LIMIT 1)",
        [],
        |row| row.get(0),
    )?;
    Ok(!has_null_id)
}

fn codex_child_edge_is_unique(connection: &Connection) -> Result<bool, rusqlite::Error> {
    let mut statement = connection.prepare("PRAGMA table_info(thread_spawn_edges)")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(1)?, row.get::<_, i64>(5)?))
    })?;
    let mut primary_key_columns = 0_i64;
    let mut child_is_sole_primary_key = false;
    for row in rows {
        let (name, primary_key_position) = row?;
        if primary_key_position > 0 {
            primary_key_columns += 1;
            child_is_sole_primary_key =
                name.eq_ignore_ascii_case("child_thread_id") && primary_key_position == 1;
        }
    }
    Ok(primary_key_columns == 1 && child_is_sole_primary_key)
}

fn codex_open_children_legacy_order_is_rowid(
    connection: &Connection,
) -> Result<bool, rusqlite::Error> {
    let reverse_unordered_selects: i64 =
        connection.query_row("PRAGMA reverse_unordered_selects", [], |row| row.get(0))?;
    if reverse_unordered_selects != 0 {
        return Ok(false);
    }
    let mut indexes = connection.prepare("PRAGMA index_list(threads)")?;
    let rows = indexes.query_map([], |row| {
        Ok((
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(4)?,
        ))
    })?;
    let mut archived_index_compatible = false;
    for row in rows {
        let (name, unique, partial) = row?;
        if name.eq_ignore_ascii_case("idx_threads_archived") && unique == 0 && partial == 0 {
            let mut info = connection.prepare("PRAGMA index_xinfo('idx_threads_archived')")?;
            let keys = info.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(5)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })?;
            let key_columns = keys
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .filter(|(is_key, _, _)| *is_key == 1)
                .collect::<Vec<_>>();
            archived_index_compatible = key_columns == [(1, Some("archived".to_string()), 0)];
        }
    }
    if !archived_index_compatible {
        return Ok(false);
    }
    let mut plan =
        connection.prepare(&("EXPLAIN QUERY PLAN ".to_owned() + CODEX_OPEN_CHILDREN_LEGACY_SQL))?;
    let details = plan
        .query_map(rusqlite::params![0_i64], |row| row.get::<_, String>(3))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(details.first().is_some_and(|detail| {
        detail.starts_with("SEARCH t USING INDEX idx_threads_archived (")
            && detail.contains("archived=?")
    }))
}

fn prepare_codex_open_children(
    connection: &Connection,
) -> Result<(rusqlite::Statement<'_>, bool), rusqlite::Error> {
    let compatible = threads_has_physical_rowid(connection)
        .and_then(|has_rowid| {
            if has_rowid {
                threads_id_is_unique(connection)
            } else {
                Ok(false)
            }
        })
        .and_then(|unique_id| {
            if unique_id {
                codex_child_edge_is_unique(connection).and_then(|unique_edge| {
                    if unique_edge {
                        codex_open_children_legacy_order_is_rowid(connection)
                    } else {
                        Ok(false)
                    }
                })
            } else {
                Ok(false)
            }
        })
        .unwrap_or(false);
    if compatible {
        if let Ok(statement) = connection.prepare(CODEX_OPEN_CHILDREN_INDEXED_SQL) {
            return Ok((statement, true));
        }
    }
    connection
        .prepare(CODEX_OPEN_CHILDREN_LEGACY_SQL)
        .map(|statement| (statement, false))
}

fn discover_codex_tasks(
    database_path: &Path,
    session_index_path: &Path,
    now: DateTime<Utc>,
) -> Result<CodexDiscoveryScan, rusqlite::Error> {
    let (connection, _, _) = open_codex_discovery_connection(database_path)?;
    discover_codex_tasks_with_connection(&connection, session_index_path, now)
}

fn discover_codex_tasks_with_connection(
    connection: &Connection,
    session_index_path: &Path,
    now: DateTime<Utc>,
) -> Result<CodexDiscoveryScan, rusqlite::Error> {
    let visible_cutoff_ms =
        (now - chrono::Duration::minutes(CODEX_DISCOVERY_TTL_MINUTES)).timestamp_millis();
    let recovery_cutoff_ms =
        (now - chrono::Duration::hours(CODEX_DISCOVERY_RECOVERY_HOURS)).timestamp_millis();
    let names = session_names(session_index_path);
    let sessions_root = session_index_path
        .parent()
        .map(|path| path.join("sessions"))
        .unwrap_or_default();
    let mut scan = CodexDiscoveryScan::default();
    let archive_history = input_attention_archive::archive_path()
        .and_then(|path| input_attention_archive::ArchiveHistory::read(path).ok())
        .unwrap_or_default();
    let (excluded_keys, navigation_targets, _) =
        collect_guardian_and_navigation_metadata(connection)?;
    scan.excluded_keys = excluded_keys;
    scan.navigation_targets = navigation_targets;

    let (mut roots, _used_indexed_query) = prepare_codex_recent_roots(connection)?;
    let root_rows = roots
        .query_map(rusqlite::params![recovery_cutoff_ms], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(roots);
    let (mut children, _used_indexed_query) = prepare_codex_open_children(connection)?;
    let child_rows = children
        .query_map(rusqlite::params![recovery_cutoff_ms], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(children);
    let rollout_paths = root_rows
        .iter()
        .filter(|row| !scan.excluded_keys.contains(&recover_codex_root_key(&row.0)))
        .map(|row| (PathBuf::from(row.2.as_str()), row.3))
        .chain(
            child_rows
                .iter()
                .filter(|row| {
                    !scan
                        .excluded_keys
                        .contains(&recover_codex_child_key(&row.0, &row.1))
                })
                .map(|row| (PathBuf::from(row.4.as_str()), row.5)),
        )
        .collect::<Vec<_>>();
    let mut rollout_budget = RolloutPassBudget::for_paths(&rollout_paths, &sessions_root);
    for row in root_rows {
        let (thread_id, cwd, rollout_path, updated_at_ms) = row;
        if scan
            .excluded_keys
            .contains(&recover_codex_root_key(&thread_id))
        {
            continue;
        }
        let title = names
            .get(&thread_id)
            .map(String::as_str)
            .unwrap_or("Задача Codex");
        let state = rollout_state_with_budget(
            Path::new(&rollout_path),
            &sessions_root,
            &mut rollout_budget,
        );
        let resolved_attention_items = state
            .as_ref()
            .map_or(0, |state| state.resolved_async_items.len());
        if !rollout_recovery_complete(Path::new(&rollout_path), &sessions_root) {
            scan.recovery_incomplete_keys
                .insert(recover_codex_root_key(&thread_id));
        }
        let working = state
            .as_ref()
            .and_then(RolloutState::is_working)
            .unwrap_or_else(|| now.timestamp_millis() - updated_at_ms <= 30_000);
        let waiting_input = state.as_ref().is_some_and(RolloutState::is_waiting_input);
        let mut state = state;
        if let Some(current) = state.as_mut() {
            apply_archived_attention_filter(&thread_id, current, &archive_history);
        }
        let input_attention = state.as_ref().and_then(RolloutState::input_attention);
        let source_cursor = state.as_ref().map(|state| state.source_cursor);
        let attention_fingerprint = state
            .as_ref()
            .map(|state| {
                serde_json::to_string(&confirmed_question_identities(&state.pending_async_input))
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        if updated_at_ms < visible_cutoff_ms && !working {
            continue;
        }
        let started_at = state.as_ref().and_then(|state| state.started_at.clone());
        let interrupted_at = state
            .as_ref()
            .and_then(|state| state.interrupted_at.clone());
        let phase = if waiting_input {
            AgentPhase::WaitingInput
        } else if working {
            AgentPhase::Working
        } else if interrupted_at.is_some() {
            AgentPhase::Cancelled
        } else {
            AgentPhase::Completed
        };
        // Async questions survive the source turn; its exact terminal receipt
        // remains available independently of the visible attention phase.
        let completion_phase = if !working
            && state
                .as_ref()
                .is_some_and(|state| state.completed_turn.is_some())
        {
            AgentPhase::Completed
        } else {
            phase
        };
        if completion_phase.is_terminal() {
            if let Some(turn_id) = state
                .as_ref()
                .and_then(|state| state.completed_turn.as_deref())
            {
                let completed_at = state
                    .as_ref()
                    .and_then(|state| state.completed_at.clone())
                    .or_else(|| {
                        DateTime::<Utc>::from_timestamp_millis(updated_at_ms)
                            .map(|value| value.to_rfc3339())
                    });
                if let Some(completed_at) = completed_at {
                    scan.completions.push(CodexCompletionCandidate {
                        session_id: format!("session:{}", opaque_digest(&thread_id)),
                        agent_id: format!("turn:{}", opaque_digest(turn_id)),
                        phase: completion_phase,
                        completed_at,
                    });
                }
            }
        }
        let action = if waiting_input {
            "Ждёт ответа".to_string()
        } else if phase == AgentPhase::Cancelled {
            "Ход в Codex остановлен".to_string()
        } else {
            state
                .and_then(|state| state.last_message)
                .unwrap_or_else(|| {
                    if working {
                        "Работает в Codex".to_string()
                    } else {
                        "Закончил работу".to_string()
                    }
                })
        };
        if let Some(mut event) = discovered_event(
            &thread_id,
            &thread_id,
            None,
            &cwd,
            title,
            &action,
            phase,
            updated_at_ms,
            false,
        ) {
            // A confirmed question or exact reply can arrive while the database
            // timestamp and visible action stay unchanged. The parsed cursor
            // gives that fresh state its own replay identity without raw text.
            if let Some(cursor) = source_cursor {
                event.event_id = format!(
                    "bootstrap:{}",
                    opaque_digest(&format!(
                        "{}\0{cursor}\0{attention_fingerprint}",
                        event.event_id
                    ))
                );
            }
            event.payload.input_attention = input_attention;
            event.payload.started_at = started_at.or(event.payload.started_at);
            if let Some(interrupted_at) = interrupted_at {
                if let Some(result) = event.payload.result.as_mut() {
                    result.completed_at = interrupted_at;
                }
            }
            scan.active_keys.insert(event.key());
            if resolved_attention_items > 0 {
                scan.resolved_attention_items
                    .insert(event.key(), resolved_attention_items);
            }
            scan.events.push(event);
        }
    }

    for row in child_rows {
        let (parent_id, child_id, _cwd, _nickname, rollout_path, updated_at_ms) = row;
        let child_key = recover_codex_child_key(&parent_id, &child_id);
        if scan.excluded_keys.contains(&child_key) {
            continue;
        }
        scan.excluded_keys.insert(child_key);
        let state = rollout_state_with_budget(
            Path::new(&rollout_path),
            &sessions_root,
            &mut rollout_budget,
        );
        let working = state
            .as_ref()
            .and_then(RolloutState::is_working)
            .unwrap_or_else(|| now.timestamp_millis() - updated_at_ms <= 30_000);
        if updated_at_ms < visible_cutoff_ms && !working {
            continue;
        }
        if let Some((turn, completed)) = state
            .as_ref()
            .and_then(|s| s.completed_turn.as_ref().zip(s.completed_at.as_ref()))
        {
            // Separate private terminal lane; admission is checked by Core's durable proof.
            scan.native_completions.push(CodexCompletionCandidate {
                session_id: format!("session:{}", opaque_digest(&child_id)),
                agent_id: format!("turn:{}", opaque_digest(turn)),
                phase: AgentPhase::Completed,
                completed_at: completed.clone(),
            });
        }
    }

    scan.events.sort_by(|left, right| {
        left.sequence
            .cmp(&right.sequence)
            .then_with(|| left.event_id.cmp(&right.event_id))
    });
    rollout_budget.finish();
    Ok(scan)
}

#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
fn import_codex_tasks(
    database_path: &Path,
    session_index_path: &Path,
    store: &SharedStore,
    now: DateTime<Utc>,
) -> Option<HubSnapshot> {
    let (connection, database_signature, initial_data_version) =
        open_codex_discovery_connection(database_path).ok()?;
    let checkpoints_before = CODEX_ROLLOUT_CHECKPOINTS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .ok()?
        .clone();
    let mut scan =
        discover_codex_tasks_with_connection(&connection, session_index_path, now).ok()?;
    let checkpoint_changed = checkpoints_before
        != CODEX_ROLLOUT_CHECKPOINTS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .ok()?
            .clone();
    let waiting_cards = {
        let store = store.0.lock().ok()?;
        let mut cards = store
            .agents
            .values()
            .filter(|agent| {
                agent.provider == Provider::Codex
                    && matches!(
                        agent.phase,
                        AgentPhase::WaitingInput | AgentPhase::WaitingApproval
                    )
            })
            .take(MAX_HISTORICAL_WAITING_CARDS + 1)
            .map(|agent| WaitingCodexCardMetadata {
                agent_key: agent.key.clone(),
                session_id: agent.session_id.clone(),
                agent_id: agent.agent_id.clone(),
                updated_at: agent.updated_at.clone(),
            })
            .collect::<Vec<_>>();
        if cards.len() <= MAX_HISTORICAL_WAITING_CARDS {
            cards.shrink_to_fit();
        }
        cards
    };
    let historical_resolutions =
        historical_codex_waiting_resolutions(database_path, session_index_path, waiting_cards);
    let navigation_targets = scan.navigation_targets.take();
    let recovery_incomplete_keys = std::mem::take(&mut scan.recovery_incomplete_keys);
    let resolved_attention_items = std::mem::take(&mut scan.resolved_attention_items);
    let mut store = store.0.lock().ok()?;
    store.with_persistence_batch(|store| {
        let mut changed = store.remove_keys(&scan.excluded_keys);
        if checkpoint_changed {
            store.persist();
        }
        changed |= store.retain_recovered(&scan.active_keys, now);
        for mut event in scan.events {
            if recovery_incomplete_keys.contains(&event.key()) {
                let cached_key = event.key();
                preserve_cached_attention_hint(
                    &mut event,
                    store.agents.get(&cached_key),
                    resolved_attention_items
                        .get(&cached_key)
                        .copied()
                        .unwrap_or(0),
                );
            }
            if let Some(merged) = store.merge_recovered_navigation(&event) {
                changed |= merged;
                continue;
            }
            match store.apply(event.clone()) {
                Ok(_) => changed = true,
                Err(ApplyError::Replay | ApplyError::StaleSequence | ApplyError::TerminalState) => {
                    changed |= store.restore_recovered_placeholder_navigation(&event);
                }
                Err(_) => {}
            }
        }
        changed |= store.rehydrate_codex_root_navigation_from_discovery(
            database_path,
            &connection,
            navigation_targets,
            initial_data_version,
            database_signature.as_ref(),
        );
        let mut completion_changed = false;
        for completion in scan.native_completions {
            if store.native.admits(
                &completion.session_id,
                &completion.agent_id,
                &completion.completed_at,
            ) {
                completion_changed |= store.record_codex_candidate(completion);
            }
        }
        for completion in scan.completions {
            completion_changed |= store.record_codex_candidate(completion);
        }
        if completion_changed {
            store.revision = store.revision.saturating_add(1);
            store.persist();
            changed = true;
        }
        changed |= reconcile_historical_codex_waiting(store, historical_resolutions);
        changed.then(|| store.snapshot())
    })
}

fn preserve_cached_attention_hint(
    event: &mut AgentEvent,
    cached: Option<&AgentSnapshot>,
    resolved_exact_items: usize,
) {
    let Some(cached) = cached else { return };
    let cached_count = cached
        .input_attention
        .as_ref()
        .map(|value| value.pending_count)
        .unwrap_or(0);
    let waiting_hint = matches!(
        cached.phase,
        AgentPhase::WaitingInput | AgentPhase::WaitingApproval
    );
    let known_count = cached_count
        .saturating_sub(resolved_exact_items)
        .max(usize::from(waiting_hint));
    if known_count
        > event
            .payload
            .input_attention
            .as_ref()
            .map(|value| value.pending_count)
            .unwrap_or(0)
    {
        event.payload.input_attention = Some(InputAttentionPayload {
            pending_count: known_count,
        });
    }
}

fn codex_state_sources() -> Option<(PathBuf, PathBuf)> {
    let codex_home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .map(PathBuf::from)
                .map(|path| path.join(".codex"))
        })?;
    let sqlite_home = std::env::var_os("CODEX_SQLITE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| codex_home.clone());
    let database_path = fs::read_dir(sqlite_home)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let name = path.file_name()?.to_str()?;
            let version = name
                .strip_prefix("state_")?
                .strip_suffix(".sqlite")?
                .parse::<u64>()
                .ok()?;
            Some((version, path))
        })
        .max_by_key(|(version, _)| *version)?
        .1;
    Some((database_path, codex_home.join("session_index.jsonl")))
}

#[derive(Clone)]
struct HttpState {
    token: Arc<String>,
    store: SharedStore,
    codex_sources: Option<(PathBuf, PathBuf)>,
    archive_path: Option<PathBuf>,
    emitter: Option<SnapshotEmitter>,
    completion_notifier: tokio::sync::watch::Sender<u64>,
}

type SnapshotEmitter = Arc<dyn Fn(HubSnapshot) + Send + Sync>;

#[derive(Clone, Debug, Serialize)]
pub struct HubConnection {
    endpoint: String,
    token: String,
    protocol_version: String,
}

#[cfg(feature = "desktop")]
pub struct HubRuntime {
    connection: HubConnection,
    store: Option<SharedStore>,
    runtime_path: Option<PathBuf>,
    registry_path: Option<PathBuf>,
    codex_sources: Option<(PathBuf, PathBuf)>,
    registry_cache: Option<SharedRegistryScanCache>,
    emitter: Option<SnapshotEmitter>,
    _codex_black_box: Option<BlackBoxHandle>,
    _ownership: Option<CoreOwnership>,
}

#[derive(Debug, Deserialize, Serialize)]
struct RuntimeDescriptor {
    endpoint: String,
    protocol_version: String,
    process_id: u32,
    secret_file: String,
}

struct PreparedCore {
    connection: HubConnection,
    store: SharedStore,
    runtime_path: PathBuf,
    registry_path: PathBuf,
    codex_sources: Option<(PathBuf, PathBuf)>,
    registry_cache: SharedRegistryScanCache,
    core_poll_settings_path: PathBuf,
    emitter: SnapshotEmitter,
    codex_black_box: Option<BlackBoxHandle>,
    listener: StdTcpListener,
    router: Router,
    ownership: CoreOwnership,
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    status: &'static str,
    protocol_version: &'static str,
}

#[derive(Debug, Serialize)]
struct AcceptedResponse {
    revision: u64,
}

#[derive(Debug, Default, Deserialize)]
struct CompletionQuery {
    #[serde(default)]
    after: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InputAttentionQuery {
    thread_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveInputRequest {
    thread_id: String,
    generation: String,
    items: Vec<input_attention_archive::QuestionIdentity>,
    reason: String,
    authority: String,
    evidence_digest: String,
}

#[derive(Debug, Serialize)]
struct InputAttentionResponse {
    thread_id: String,
    generation: String,
    pending: Vec<input_attention_archive::QuestionIdentity>,
    archived: Vec<input_attention_archive::Disposition>,
}

#[derive(Debug, Serialize)]
struct ErrorResponse {
    error: &'static str,
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    code: &'static str,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str) -> Self {
        Self { status, code }
    }
}

impl From<ApplyError> for ApiError {
    fn from(error: ApplyError) -> Self {
        match error {
            ApplyError::Invalid(code) => Self::new(StatusCode::BAD_REQUEST, code),
            ApplyError::Replay => Self::new(StatusCode::CONFLICT, "replayed_event"),
            ApplyError::StaleSequence => Self::new(StatusCode::CONFLICT, "stale_sequence"),
            ApplyError::TerminalState => Self::new(StatusCode::CONFLICT, "terminal_state"),
            ApplyError::MissingAgent => Self::new(StatusCode::CONFLICT, "missing_agent"),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(ErrorResponse { error: self.code })).into_response()
    }
}

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        protocol_version: PROTOCOL_VERSION,
    })
}

fn trusted_codex_rollout(
    thread_id: &str,
    sources: Option<&(PathBuf, PathBuf)>,
) -> Result<(PathBuf, PathBuf, String, RolloutState), ApiError> {
    if thread_id.is_empty() || thread_id.len() > 512 || thread_id.trim() != thread_id {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_thread_id"));
    }
    let (database_path, session_index_path) = sources
        .cloned()
        .or_else(codex_state_sources)
        .ok_or_else(|| {
            ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "codex_source_unavailable")
        })?;
    let connection = Connection::open_with_flags(
        &database_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "codex_source_unavailable"))?;
    connection
        .busy_timeout(Duration::from_millis(100))
        .map_err(|_| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "codex_source_unavailable"))?;
    let rollout_path: String = connection
        .query_row(
            "SELECT rollout_path FROM threads WHERE id=?1",
            [thread_id],
            |row| row.get(0),
        )
        .map_err(|_| ApiError::new(StatusCode::NOT_FOUND, "thread_not_found"))?;
    let sessions_root = session_index_path
        .parent()
        .map(|path| path.join("sessions"))
        .ok_or_else(|| {
            ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "codex_source_unavailable")
        })?;
    let canonical_root = fs::canonicalize(&sessions_root)
        .map_err(|_| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "codex_source_unavailable"))?;
    let canonical_path = fs::canonicalize(&rollout_path)
        .map_err(|_| ApiError::new(StatusCode::NOT_FOUND, "rollout_not_found"))?;
    if !canonical_path.starts_with(&canonical_root) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "rollout_outside_sessions",
        ));
    }
    let mut file = fs::File::open(&canonical_path)
        .map_err(|_| ApiError::new(StatusCode::NOT_FOUND, "rollout_not_found"))?;
    let length = file
        .metadata()
        .map_err(|_| ApiError::new(StatusCode::NOT_FOUND, "rollout_not_found"))?
        .len();
    let generation = rollout_generation(&canonical_path, &mut file, length)
        .ok_or_else(|| ApiError::new(StatusCode::CONFLICT, "rollout_generation_unavailable"))?;
    let state = rollout_state(&canonical_path, &sessions_root)
        .ok_or_else(|| ApiError::new(StatusCode::CONFLICT, "rollout_recovery_unavailable"))?;
    Ok((canonical_path, sessions_root, generation, state))
}

fn confirmed_question_identities(
    attention: &AsyncInputAttention,
) -> Vec<input_attention_archive::QuestionIdentity> {
    serde_json::to_value(attention)
        .ok()
        .and_then(|value| {
            value
                .get("pending")
                .and_then(serde_json::Value::as_array)
                .cloned()
        })
        .unwrap_or_default()
        .into_iter()
        .filter(|item| item.get("confirmed").and_then(serde_json::Value::as_bool) == Some(true))
        .filter_map(|item| {
            Some(input_attention_archive::QuestionIdentity {
                call_id: item.get("call_id")?.as_str()?.to_owned(),
                index: usize::try_from(item.get("index")?.as_u64()?).ok()?,
            })
        })
        .collect()
}

fn read_input_archive(
    path: Option<&Path>,
) -> Result<input_attention_archive::ArchiveHistory, ApiError> {
    let path = match path {
        Some(path) => path,
        None => input_attention_archive::archive_path().ok_or_else(|| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "archive_storage_unavailable",
            )
        })?,
    };
    input_attention_archive::ArchiveHistory::read(path).map_err(|_| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "archive_history_unavailable",
        )
    })
}

fn refresh_archived_projection(
    store: &mut EventStore,
    thread_id: &str,
    newly_archived: usize,
) -> Option<HubSnapshot> {
    if newly_archived == 0 {
        return None;
    }
    let key = recover_codex_root_key(thread_id);
    let agent = store.agents.get_mut(&key)?;
    if let Some(attention) = agent.input_attention.as_mut() {
        attention.pending_count = attention.pending_count.saturating_sub(newly_archived);
        if attention.pending_count == 0 {
            agent.input_attention = None;
        }
    }
    store.revision = store.revision.saturating_add(1);
    store.persist();
    Some(store.snapshot())
}

async fn get_input_attention(
    State(state): State<HttpState>,
    headers: HeaderMap,
    Query(query): Query<InputAttentionQuery>,
) -> Result<Json<InputAttentionResponse>, ApiError> {
    if !authorized(&headers, &state.token) {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    let (_, _, generation, mut rollout) =
        trusted_codex_rollout(&query.thread_id, state.codex_sources.as_ref())?;
    let history = read_input_archive(state.archive_path.as_deref())?;
    apply_archived_attention_filter(&query.thread_id, &mut rollout, &history);
    let pending = confirmed_question_identities(&rollout.pending_async_input)
        .into_iter()
        .take(64)
        .collect();
    let archived = history
        .records()
        .iter()
        .filter(|item| item.thread_id == query.thread_id && item.generation == generation)
        .cloned()
        .take(64)
        .collect();
    Ok(Json(InputAttentionResponse {
        thread_id: query.thread_id,
        generation,
        pending,
        archived,
    }))
}

async fn archive_input_attention(
    State(state): State<HttpState>,
    headers: HeaderMap,
    payload: Result<Json<ArchiveInputRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<InputAttentionResponse>), ApiError> {
    if !authorized(&headers, &state.token) {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    let Json(request) = payload.map_err(|rejection| {
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large")
        } else {
            ApiError::new(StatusCode::BAD_REQUEST, "invalid_json")
        }
    })?;
    if request.items.is_empty()
        || request.items.len() > 64
        || request.reason != "superseded"
        || request.authority != "user_reviewed"
    {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_archive_request",
        ));
    }
    let (_, _, generation, mut rollout) =
        trusted_codex_rollout(&request.thread_id, state.codex_sources.as_ref())?;
    if generation != request.generation {
        return Err(ApiError::new(StatusCode::CONFLICT, "stale_generation"));
    }
    let current = confirmed_question_identities(&rollout.pending_async_input)
        .into_iter()
        .map(|item| (item.call_id, item.index))
        .collect::<HashSet<_>>();
    let mut unique = HashSet::new();
    if request.items.iter().any(|item| {
        !unique.insert((item.call_id.clone(), item.index))
            || !current.contains(&(item.call_id.clone(), item.index))
    }) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "pending_identity_mismatch",
        ));
    }
    let archive_path = match state.archive_path.as_deref() {
        Some(path) => path,
        None => input_attention_archive::archive_path().ok_or_else(|| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "archive_storage_unavailable",
            )
        })?,
    };
    let _archive_guard = input_attention_archive::ARCHIVE_LOCK.lock().map_err(|_| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "archive_storage_unavailable",
        )
    })?;
    let mut history =
        input_attention_archive::ArchiveHistory::read(archive_path).map_err(|_| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "archive_history_unavailable",
            )
        })?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let newly_archived = request
        .items
        .iter()
        .filter(|item| !history.contains(&request.thread_id, &request.generation, item))
        .count();
    let records = request
        .items
        .iter()
        .cloned()
        .map(|item| input_attention_archive::Disposition {
            thread_id: request.thread_id.clone(),
            generation: request.generation.clone(),
            item,
            archived_at_unix_ms: now,
            reason: request.reason.clone(),
            authority: request.authority.clone(),
            evidence_digest: request.evidence_digest.clone(),
        })
        .collect::<Vec<_>>();
    history
        .archive_batch(archive_path, &records)
        .map_err(|error| match error {
            input_attention_archive::ArchiveError::Invalid => {
                ApiError::new(StatusCode::BAD_REQUEST, "invalid_archive_request")
            }
            input_attention_archive::ArchiveError::Conflict => {
                ApiError::new(StatusCode::CONFLICT, "archive_conflict")
            }
            input_attention_archive::ArchiveError::Capacity => {
                ApiError::new(StatusCode::CONFLICT, "archive_capacity")
            }
            _ => ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "archive_persistence_failed",
            ),
        })?;
    apply_archived_attention_filter(&request.thread_id, &mut rollout, &history);
    let projected = if newly_archived == 0 {
        None
    } else {
        let mut store = state
            .store
            .0
            .lock()
            .map_err(|_| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "store_unavailable"))?;
        refresh_archived_projection(&mut store, &request.thread_id, newly_archived)
    };
    if let (Some(snapshot), Some(emitter)) = (projected, state.emitter.as_ref()) {
        emitter(snapshot);
    }
    if newly_archived > 0 {
        if let Some((database, index)) = state.codex_sources.clone().or_else(codex_state_sources) {
            if let Some(snapshot) = import_codex_tasks(&database, &index, &state.store, Utc::now())
            {
                if let Some(emitter) = &state.emitter {
                    emitter(snapshot);
                }
            }
        }
    }
    let pending = confirmed_question_identities(&rollout.pending_async_input);
    let archived = history
        .records()
        .iter()
        .filter(|item| item.thread_id == request.thread_id && item.generation == generation)
        .cloned()
        .take(64)
        .collect();
    Ok((
        StatusCode::OK,
        Json(InputAttentionResponse {
            thread_id: request.thread_id,
            generation,
            pending,
            archived,
        }),
    ))
}

fn constant_time_equal(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0_u8, |difference, (left, right)| {
            difference | (left ^ right)
        })
        == 0
}

fn authorized(headers: &HeaderMap, token: &str) -> bool {
    let Some(value) = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let expected = format!("Bearer {token}");
    constant_time_equal(value.as_bytes(), expected.as_bytes())
}

async fn submit_event(
    State(state): State<HttpState>,
    headers: HeaderMap,
    payload: Result<Json<AgentEvent>, JsonRejection>,
) -> Result<(StatusCode, Json<AcceptedResponse>), ApiError> {
    if !authorized(&headers, &state.token) {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    let Json(event) = payload.map_err(|rejection| {
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large")
        } else {
            ApiError::new(StatusCode::BAD_REQUEST, "invalid_json")
        }
    })?;
    if (is_generic_codex_hook_turn(&event) || is_codex_child_event(&event))
        && !event.event_type.is_terminal()
    {
        event.validate().map_err(ApiError::from)?;
        let revision = state
            .store
            .0
            .lock()
            .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "store_unavailable"))?
            .revision;
        return Ok((StatusCode::ACCEPTED, Json(AcceptedResponse { revision })));
    }
    let snapshot = {
        let mut store =
            state.store.0.lock().map_err(|_| {
                ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "store_unavailable")
            })?;
        store.apply(event).map_err(ApiError::from)?
    };
    if let Some(emitter) = &state.emitter {
        emitter(snapshot.clone());
    }
    Ok((
        StatusCode::ACCEPTED,
        Json(AcceptedResponse {
            revision: snapshot.revision,
        }),
    ))
}

async fn get_completions(
    State(state): State<HttpState>,
    headers: HeaderMap,
    Query(query): Query<CompletionQuery>,
) -> Result<Json<CompletionInbox>, ApiError> {
    if !authorized(&headers, &state.token) {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    let inbox = state
        .store
        .0
        .lock()
        .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "store_unavailable"))?
        .completion_inbox(query.after);
    Ok(Json(inbox))
}

struct CompletionStreamState {
    store: SharedStore,
    receiver: tokio::sync::watch::Receiver<u64>,
    after: u64,
    pending: VecDeque<CompletionRecord>,
    native_lease: Option<NativeLeaseGuard>,
    native_hello: bool,
}

struct NativeLeaseGuard {
    store: SharedStore,
    lease: String,
    credential: String,
}
impl Drop for NativeLeaseGuard {
    fn drop(&mut self) {
        if let Ok(mut s) = self.store.0.lock() {
            s.native.release(&self.lease);
        }
    }
}
struct NativeAttemptGuard {
    store: SharedStore,
    start_id: String,
}
impl Drop for NativeAttemptGuard {
    fn drop(&mut self) {
        if let Ok(mut s) = self.store.0.lock() {
            s.native.close(&self.start_id, "request_cancelled");
        }
    }
}

fn native_relation_active(
    request: &serde_json::Value,
) -> Result<crate::native_return_relation::VerifiedRelation, &'static str> {
    let child = request["child_thread_id"]
        .as_str()
        .ok_or("invalid_native_identity")?;
    let root = request["root_session_id"]
        .as_str()
        .ok_or("invalid_native_identity")?;
    let turn = request["child_turn_id"]
        .as_str()
        .ok_or("invalid_native_identity")?;
    let (database, index) = codex_state_sources().ok_or("native_database_missing")?;
    let c = Connection::open_with_flags(
        database,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| "native_database_unavailable")?;
    c.busy_timeout(Duration::from_millis(100))
        .map_err(|_| "native_database_unavailable")?;
    let relation =
        crate::native_return_relation::verify_relation(&c, child, root, is_guardian_thread)
            .map_err(|_| "native_relation_gap")?;
    let rollout: String = c
        .query_row(
            "SELECT rollout_path FROM threads WHERE id=?1",
            [child],
            |r| r.get(0),
        )
        .map_err(|_| "native_rollout_missing")?;
    let root = index
        .parent()
        .ok_or("native_rollout_missing")?
        .join("sessions");
    let state = rollout_state(Path::new(&rollout), &root).ok_or("native_turn_missing")?;
    if state.active_turn.as_deref() != Some(turn) || state.completed_turn.as_deref() == Some(turn) {
        return Err("native_turn_inactive");
    }
    Ok(relation)
}

fn native_api_error(code: &'static str) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, code)
}
async fn native_start(
    State(state): State<HttpState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !authorized(&headers, &state.token) {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    if body.len() > 4096 {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
        ));
    }
    let request: serde_json::Value =
        serde_json::from_slice(&body).map_err(|_| native_api_error("invalid_native_json"))?;
    if let (Some(child), Some(turn)) = (
        request["child_thread_id"].as_str(),
        request["child_turn_id"].as_str(),
    ) {
        let key = native_return_protocol::start_key(child, turn);
        let store = state
            .store
            .0
            .lock()
            .map_err(|_| native_api_error("store_unavailable"))?;
        if let Ok(ack) = store.native.read(&key) {
            if request["schema_version"] != 1
                || request["hook_event_name"] != "SubagentStart"
                || [
                    "child_thread_id",
                    "child_turn_id",
                    "root_session_id",
                    "request_nonce",
                ]
                .iter()
                .any(|k| request[*k] != ack[*k])
            {
                return Err(native_api_error("native_ack_mismatch"));
            }
            return Ok(Json(ack));
        }
    }
    let (key, existing) = {
        let mut store = state
            .store
            .0
            .lock()
            .map_err(|_| native_api_error("store_unavailable"))?;
        // Relation/lifecycle read and begin share the same admission critical section.
        let relation = native_relation_active(&request).map_err(native_api_error)?;
        let cursor = store.completion_cursor;
        store
            .native
            .begin(&request, &relation, cursor)
            .map_err(native_api_error)?
    };
    if let Some(ack) = existing {
        return Ok(Json(ack));
    }
    let _guard = NativeAttemptGuard {
        store: state.store.clone(),
        start_id: key.clone(),
    };
    state
        .completion_notifier
        .send_modify(|n| *n = n.saturating_add(1));
    let deadline = tokio::time::Instant::now() + native_return_protocol::BUDGET;
    let mut receiver = state.completion_notifier.subscribe();
    loop {
        if let Ok(store) = state.store.0.lock() {
            if let Ok(ack) = store.native.read(&key) {
                return Ok(Json(ack));
            }
        }
        if tokio::time::timeout_at(deadline, receiver.changed())
            .await
            .is_err()
        {
            return Err(native_api_error("native_attempt_expired"));
        }
    }
}
async fn native_ack(
    State(state): State<HttpState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !authorized(&headers, &state.token) {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    if body.len() > 4096 {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
        ));
    }
    let request: serde_json::Value =
        serde_json::from_slice(&body).map_err(|_| native_api_error("invalid_native_json"))?;
    let lease = headers
        .get("X-PetCrew-Native-Consumer")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| native_api_error("native_lease_missing"))?;
    let mut store = state
        .store
        .0
        .lock()
        .map_err(|_| native_api_error("store_unavailable"))?;
    let key = request["start_id"].as_str().unwrap_or("");
    let active = store.native.read(key).is_ok()
        || native_relation_active(&request)
            .is_ok_and(|relation| store.native.relation_matches(&request, &relation));
    let ack = store
        .native
        .ack(&request, lease, active)
        .map_err(native_api_error)?;
    state
        .completion_notifier
        .send_modify(|n| *n = n.saturating_add(1));
    Ok(Json(ack))
}
async fn native_read(
    State(state): State<HttpState>,
    headers: HeaderMap,
    axum::extract::Path(key): axum::extract::Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !authorized(&headers, &state.token) {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    let store = state
        .store
        .0
        .lock()
        .map_err(|_| native_api_error("store_unavailable"))?;
    Ok(Json(store.native.read(&key).map_err(native_api_error)?))
}

#[derive(Debug, Deserialize)]
struct AcknowledgementRequest {
    key: String,
}

async fn get_snapshot(
    State(state): State<HttpState>,
    headers: HeaderMap,
) -> Result<Json<HubSnapshot>, ApiError> {
    if !authorized(&headers, &state.token) {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    let snapshot = state
        .store
        .0
        .lock()
        .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "store_unavailable"))?
        .snapshot();
    Ok(Json(snapshot))
}

async fn acknowledge_agent(
    State(state): State<HttpState>,
    headers: HeaderMap,
    payload: Result<Json<AcknowledgementRequest>, JsonRejection>,
) -> Result<Json<HubSnapshot>, ApiError> {
    if !authorized(&headers, &state.token) {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    let Json(request) =
        payload.map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "invalid_json"))?;
    if request.key.is_empty() || request.key.len() > 512 {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_agent_key"));
    }
    let snapshot = state
        .store
        .0
        .lock()
        .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "store_unavailable"))?
        .acknowledge(&request.key)
        .map_err(ApiError::from)?;
    let _ = state.completion_notifier.send(snapshot.revision);
    if let Some(emitter) = &state.emitter {
        emitter(snapshot.clone());
    }
    Ok(Json(snapshot))
}

async fn reset_monitor(
    State(state): State<HttpState>,
    headers: HeaderMap,
) -> Result<Json<HubSnapshot>, ApiError> {
    if !authorized(&headers, &state.token) {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    let snapshot = state
        .store
        .0
        .lock()
        .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "store_unavailable"))?
        .reset_monitor();
    let _ = state.completion_notifier.send(snapshot.revision);
    if let Some(emitter) = &state.emitter {
        emitter(snapshot.clone());
    }
    Ok(Json(snapshot))
}

struct SnapshotStreamState {
    store: SharedStore,
    receiver: tokio::sync::watch::Receiver<u64>,
    after: u64,
}

fn snapshot_stream(state: SnapshotStreamState) -> impl Stream<Item = Result<SseEvent, Infallible>> {
    stream::unfold(state, |mut state| async move {
        loop {
            let snapshot = match state.store.0.lock() {
                Ok(store) => store.snapshot(),
                Err(_) => return None,
            };
            if snapshot.revision > state.after {
                state.after = snapshot.revision;
                let data = serde_json::to_string(&snapshot)
                    .unwrap_or_else(|_| "{\"error\":\"serialization_failed\"}".to_string());
                let event = SseEvent::default()
                    .event("snapshot")
                    .id(snapshot.revision.to_string())
                    .data(data);
                return Some((Ok(event), state));
            }
            if state.receiver.changed().await.is_err() {
                return None;
            }
        }
    })
}

async fn stream_snapshots(
    State(state): State<HttpState>,
    headers: HeaderMap,
    Query(query): Query<CompletionQuery>,
) -> Result<Sse<impl Stream<Item = Result<SseEvent, Infallible>>>, ApiError> {
    if !authorized(&headers, &state.token) {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    let stream_state = SnapshotStreamState {
        store: state.store,
        receiver: state.completion_notifier.subscribe(),
        after: query.after,
    };
    Ok(Sse::new(snapshot_stream(stream_state)).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    ))
}

fn completion_stream(
    state: CompletionStreamState,
) -> impl Stream<Item = Result<SseEvent, Infallible>> {
    stream::unfold(state, |mut state| async move {
        loop {
            if let Some(guard) = &state.native_lease {
                let mut store = state.store.0.lock().ok()?;
                let payload = if !state.native_hello {
                    state.native_hello = true;
                    Some((
                        "native_consumer",
                        serde_json::json!({"schema_version":1,"capability":native_return_protocol::CAPABILITY,"consumer_lease_id":guard.lease,"consumer_credential":guard.credential,"core_epoch":store.native.epoch}),
                    ))
                } else {
                    store.native.next(&guard.lease).map(|v| ("native_start", v))
                };
                if let Some((name, value)) = payload {
                    let event = SseEvent::default().event(name).data(value.to_string());
                    drop(store);
                    return Some((Ok(event), state));
                }
            }
            if let Some(record) = state.pending.pop_front() {
                state.after = state.after.max(record.cursor);
                let data = serde_json::to_string(&record)
                    .unwrap_or_else(|_| "{\"error\":\"serialization_failed\"}".to_string());
                let event = SseEvent::default()
                    .event("completion")
                    .id(record.cursor.to_string())
                    .data(data);
                return Some((Ok(event), state));
            }

            let inbox = match state.store.0.lock() {
                Ok(store) => store.completion_inbox(state.after),
                Err(_) => return None,
            };
            state.pending = inbox.completions.into();
            if !state.pending.is_empty() {
                continue;
            }
            if state.receiver.changed().await.is_err() {
                return None;
            }
        }
    })
}

async fn stream_completions(
    State(state): State<HttpState>,
    headers: HeaderMap,
    Query(query): Query<CompletionQuery>,
) -> Result<Sse<impl Stream<Item = Result<SseEvent, Infallible>>>, ApiError> {
    if !authorized(&headers, &state.token) {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    let native_lease = if headers
        .get("X-PetCrew-Native-Return")
        .and_then(|v| v.to_str().ok())
        == Some("1")
    {
        let (lease, credential) = state
            .store
            .0
            .lock()
            .map_err(|_| native_api_error("store_unavailable"))?
            .native
            .acquire()
            .map_err(native_api_error)?;
        Some(NativeLeaseGuard {
            store: state.store.clone(),
            lease,
            credential,
        })
    } else {
        None
    };
    let stream_state = CompletionStreamState {
        store: state.store,
        receiver: state.completion_notifier.subscribe(),
        after: query.after,
        pending: VecDeque::new(),
        native_lease,
        native_hello: false,
    };
    Ok(Sse::new(completion_stream(stream_state)).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    ))
}

fn build_router(state: HttpState) -> Router {
    let cors = CorsLayer::new()
        .allow_origin([
            HeaderValue::from_static("http://tauri.localhost"),
            HeaderValue::from_static("https://tauri.localhost"),
            HeaderValue::from_static("http://localhost:1420"),
        ])
        .allow_methods([Method::GET, Method::POST])
        .allow_headers([AUTHORIZATION, CONTENT_TYPE]);

    Router::new()
        .route("/health", get(health))
        .route("/v1/events", post(submit_event))
        .route("/v1/snapshot", get(get_snapshot))
        .route("/v1/input-attention", get(get_input_attention))
        .route("/v1/input-attention/archive", post(archive_input_attention))
        .route("/v1/snapshots/stream", get(stream_snapshots))
        .route("/v1/acknowledgements", post(acknowledge_agent))
        .route("/v1/monitor/reset", post(reset_monitor))
        .route("/v1/completions", get(get_completions))
        .route("/v1/completions/stream", get(stream_completions))
        .route("/v1/codex/native-start", post(native_start))
        .route("/v1/codex/native-start/ack", post(native_ack))
        .route("/v1/codex/native-start/{start_id}", get(native_read))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(2),
        ))
        .layer(cors)
        .with_state(state)
}

fn load_or_create_secret(path: &Path) -> std::io::Result<String> {
    if let Ok(existing) = fs::read_to_string(path) {
        let token = existing.trim();
        if token.len() == 64 && token.chars().all(|character| character.is_ascii_hexdigit()) {
            return Ok(token.to_string());
        }
    }

    let mut bytes = [0_u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let token = bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    fs::write(path, token.as_bytes())?;
    Ok(token)
}

fn valid_secret(token: &str) -> bool {
    token.len() == 64 && token.chars().all(|character| character.is_ascii_hexdigit())
}

fn runtime_is_healthy(descriptor: &RuntimeDescriptor, deadline: Instant) -> bool {
    if descriptor.protocol_version != PROTOCOL_VERSION {
        return false;
    }
    let Ok(url) = url::Url::parse(&descriptor.endpoint) else {
        return false;
    };
    if url.scheme() != "http" || url.host_str() != Some("127.0.0.1") {
        return false;
    }
    let Some(port) = url.port() else {
        return false;
    };
    probe_http_health(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        deadline,
    )
    .unwrap_or(false)
}

fn probe_existing_core(
    app_data: &Path,
    deadline: Instant,
) -> Result<Option<HubConnection>, StartupError> {
    let bytes = match fs::read(app_data.join("hub-runtime.json")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(StartupError::Io("core_descriptor_read", error)),
    };
    let Ok(descriptor) = serde_json::from_slice::<RuntimeDescriptor>(&bytes) else {
        return Ok(None);
    };
    let expected_secret = app_data.join("hub-secret.txt");
    if Path::new(&descriptor.secret_file) != expected_secret
        || !runtime_is_healthy(&descriptor, deadline)
    {
        return Ok(None);
    }
    let token = match fs::read_to_string(expected_secret) {
        Ok(token) => token,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(StartupError::Io("core_secret_read", error)),
    };
    let token = token.trim();
    if !valid_secret(token) {
        return Err(StartupError::Io(
            "core_secret_invalid",
            io::Error::from(io::ErrorKind::InvalidData),
        ));
    }
    Ok(Some(HubConnection {
        endpoint: descriptor.endpoint,
        token: token.to_string(),
        protocol_version: descriptor.protocol_version,
    }))
}

fn existing_core_connection(app_data: &Path) -> Option<HubConnection> {
    probe_existing_core(app_data, Instant::now() + Duration::from_secs(1))
        .ok()
        .flatten()
}

fn refreshed_core_connection(app_data: Option<&Path>, fallback: &HubConnection) -> HubConnection {
    app_data
        .and_then(existing_core_connection)
        .unwrap_or_else(|| fallback.clone())
}

fn import_core_sources(
    registry_path: &Path,
    codex_sources: &Option<(PathBuf, PathBuf)>,
    store: &SharedStore,
    emitter: &SnapshotEmitter,
    registry_cache: &SharedRegistryScanCache,
) {
    if let Some(snapshot) = import_registry_cached(registry_path, store, Utc::now(), registry_cache)
    {
        emitter(snapshot);
    }
    if let Some((database_path, session_index_path)) = codex_sources {
        if let Some(snapshot) =
            import_codex_tasks(database_path, session_index_path, store, Utc::now())
        {
            emitter(snapshot);
        }
    }
}

async fn poll_core_sources(
    registry_path: PathBuf,
    codex_sources: Option<(PathBuf, PathBuf)>,
    store: SharedStore,
    emitter: SnapshotEmitter,
    registry_cache: SharedRegistryScanCache,
    settings_path: PathBuf,
) {
    let mut settings = CorePollSettings::load(&settings_path);
    let mut schedule = CorePollSchedule::new(
        Instant::now(),
        settings.agent_registry_poll_interval_seconds,
    );
    let mut interval = tokio::time::interval(Duration::from_secs(CODEX_POLL_INTERVAL_SECONDS));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let _ = interval.tick().await;
    loop {
        let registry_deadline = tokio::time::Instant::from_std(schedule.next_registry);
        let registry_timer_woke = tokio::select! {
            _ = interval.tick() => false,
            _ = tokio::time::sleep_until(registry_deadline) => true,
        };
        if registry_timer_woke {
            if let Some(snapshot) =
                import_registry_cached(&registry_path, &store, Utc::now(), &registry_cache)
            {
                emitter(snapshot);
            }
            schedule.registry_completed(Instant::now());
        } else {
            let latest = CorePollSettings::load(&settings_path);
            if latest != settings {
                settings = latest;
                schedule.set_registry_interval(
                    Instant::now(),
                    settings.agent_registry_poll_interval_seconds,
                );
            }
            if let Some((database_path, session_index_path)) = &codex_sources {
                if let Some(snapshot) =
                    import_codex_tasks(database_path, session_index_path, &store, Utc::now())
                {
                    emitter(snapshot);
                }
            }
        }
    }
}

struct CorePollSchedule {
    registry_interval: Duration,
    next_registry: Instant,
}

impl CorePollSchedule {
    fn new(now: Instant, registry_interval_seconds: u64) -> Self {
        let registry_interval = Duration::from_secs(registry_interval_seconds);
        Self {
            registry_interval,
            next_registry: now + registry_interval,
        }
    }

    fn set_registry_interval(&mut self, now: Instant, seconds: u64) {
        self.registry_interval = Duration::from_secs(seconds);
        self.next_registry = now + self.registry_interval;
    }

    fn registry_due(&self, now: Instant) -> bool {
        now >= self.next_registry
    }

    fn registry_completed(&mut self, completed_at: Instant) {
        self.next_registry = completed_at + self.registry_interval;
    }
}

fn initialize_attention_archive_storage(app_data: &Path, storage: &OnceLock<PathBuf>) {
    // Shared preparation precedes the first import for both headless Core and
    // embedded desktop hosting. Discovery must use the same history as HTTP.
    let _ = storage.set(app_data.join("input-attention-archive.json"));
}

fn prepare_core(
    app_data: &Path,
    external_emitter: Option<SnapshotEmitter>,
) -> Result<PreparedCore, Box<dyn std::error::Error>> {
    fs::create_dir_all(app_data)?;
    if existing_core_connection(app_data).is_some() {
        return Err("petcrew_core_already_running".into());
    }

    let runtime_path = app_data.join("hub-runtime.json");
    let ownership = acquire_core_ownership(app_data)?;
    initialize_attention_archive_storage(app_data, &INPUT_ATTENTION_ARCHIVE_PATH);
    let _ = fs::remove_file(&runtime_path);

    let secret_path = app_data.join("hub-secret.txt");
    let cache_path = app_data.join("hub-cache.json");
    let registry_path = app_data.join(REGISTRY_FOLDER);
    fs::create_dir_all(&registry_path)?;
    let (core_poll_settings_path, _) = CorePollSettings::load_or_initialize(app_data)?;
    let registry_cache = Arc::new(Mutex::new(RegistryScanCache::default()));
    let token = load_or_create_secret(&secret_path)?;

    let listener = StdTcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let endpoint = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let descriptor = RuntimeDescriptor {
        endpoint: endpoint.clone(),
        protocol_version: PROTOCOL_VERSION.to_string(),
        process_id: std::process::id(),
        secret_file: secret_path.to_string_lossy().into_owned(),
    };
    fs::write(&runtime_path, serde_json::to_vec_pretty(&descriptor)?)?;

    let store = SharedStore(Arc::new(Mutex::new(EventStore::load(Some(cache_path)))));
    let connection = HubConnection {
        endpoint,
        token: token.clone(),
        protocol_version: PROTOCOL_VERSION.to_string(),
    };
    let (completion_notifier, _) = tokio::sync::watch::channel(0_u64);
    let emitter_notifier = completion_notifier.clone();
    let emitter: SnapshotEmitter = Arc::new(move |snapshot: HubSnapshot| {
        let _ = emitter_notifier.send(snapshot.revision);
        if let Some(external) = &external_emitter {
            external(snapshot);
        }
    });
    let router = build_router(HttpState {
        token: Arc::new(token),
        store: store.clone(),
        codex_sources: codex_state_sources(),
        archive_path: Some(app_data.join("input-attention-archive.json")),
        emitter: Some(emitter.clone()),
        completion_notifier,
    });
    let codex_sources = codex_state_sources();
    let codex_black_box = codex_sources
        .as_ref()
        .and_then(|(database, session_index)| {
            let codex_home = database.parent()?;
            let sessions_root = session_index.parent().map(|root| root.join("sessions"));
            BlackBoxHandle::spawn(codex_home, Some(database.clone()), sessions_root, app_data)
        });
    import_core_sources(
        &registry_path,
        &codex_sources,
        &store,
        &emitter,
        &registry_cache,
    );

    Ok(PreparedCore {
        connection,
        store,
        runtime_path,
        registry_path,
        codex_sources,
        registry_cache,
        core_poll_settings_path,
        emitter,
        codex_black_box,
        listener,
        router,
        ownership,
    })
}

pub async fn run_headless(app_data: PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    if existing_core_connection(&app_data).is_some() {
        return Err("petcrew_core_already_running".into());
    }
    let mut prepared = prepare_core(&app_data, None)?;
    let poll = tokio::spawn(poll_core_sources(
        prepared.registry_path.clone(),
        prepared.codex_sources.clone(),
        prepared.store.clone(),
        prepared.emitter.clone(),
        prepared.registry_cache.clone(),
        prepared.core_poll_settings_path.clone(),
    ));
    let codex_black_box = prepared.codex_black_box.take();
    let listener = tokio::net::TcpListener::from_std(prepared.listener)?;
    let result = axum::serve(listener, prepared.router).await;
    drop(codex_black_box);
    poll.abort();
    let _ = fs::remove_file(&prepared.runtime_path);
    drop(prepared.ownership);
    result.map_err(Into::into)
}

#[cfg(feature = "desktop")]
#[derive(Clone)]
pub struct HubStartup {
    app_data: PathBuf,
    state: Arc<tokio::sync::Mutex<HubStartupState>>,
    closing: Arc<AtomicBool>,
}

#[cfg(feature = "desktop")]
enum HubStartupState {
    Initial,
    WaitingForOwner,
    Failed(&'static str),
    Ready,
}

#[cfg(feature = "desktop")]
fn choose_hub(
    app_data: &Path,
    emitter: Option<SnapshotEmitter>,
) -> Result<CoreStart<HubConnection, PreparedCore>, StartupError> {
    choose_core(
        |deadline| probe_existing_core(app_data, deadline),
        || fs::create_dir_all(app_data).map_err(|error| StartupError::Io("core_app_data", error)),
        || {
            startup_diag::core_phase(CorePhase::Preparation);
            prepare_core(app_data, emitter).map_err(|error| {
                if error.to_string() == "petcrew_core_already_running" {
                    return StartupError::OwnerBusy;
                }
                let cause = error
                    .downcast::<io::Error>()
                    .map(|inner| *inner)
                    .unwrap_or_else(|_| io::Error::other("core preparation failed"));
                StartupError::Io("core_preparation", cause)
            })
        },
    )
}

#[cfg(feature = "desktop")]
pub fn setup(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let startup = HubStartup {
        app_data: app.path().app_local_data_dir()?,
        state: Arc::new(tokio::sync::Mutex::new(HubStartupState::Initial)),
        closing: Arc::new(AtomicBool::new(false)),
    };
    app.manage(startup.clone());
    let handle = app.handle().clone();
    tauri::async_runtime::spawn(async move {
        let _ = connect_desktop(&handle, &startup, false).await;
    });
    Ok(())
}

#[cfg(feature = "desktop")]
fn prepare_desktop_runtime(
    core: CoreStart<HubConnection, PreparedCore>,
) -> Result<HubRuntime, StartupError> {
    let mut prepared = match core {
        CoreStart::External(connection) => {
            return Ok(HubRuntime {
                connection,
                store: None,
                runtime_path: None,
                registry_path: None,
                codex_sources: None,
                registry_cache: None,
                emitter: None,
                _codex_black_box: None,
                _ownership: None,
            });
        }
        CoreStart::Owned(prepared) => prepared,
    };
    let listener = tokio::net::TcpListener::from_std(prepared.listener)
        .map_err(|error| StartupError::Io("core_listener_register", error))?;
    let router = prepared.router;

    tauri::async_runtime::spawn(async move {
        if axum::serve(listener, router).await.is_err() {
            startup_diag::managed_failure("core_listener_stopped", None);
        }
    });

    tauri::async_runtime::spawn(poll_core_sources(
        prepared.registry_path.clone(),
        prepared.codex_sources.clone(),
        prepared.store.clone(),
        prepared.emitter.clone(),
        prepared.registry_cache.clone(),
        prepared.core_poll_settings_path.clone(),
    ));

    Ok(HubRuntime {
        connection: prepared.connection,
        store: Some(prepared.store),
        runtime_path: Some(prepared.runtime_path),
        registry_path: Some(prepared.registry_path),
        codex_sources: prepared.codex_sources,
        registry_cache: Some(prepared.registry_cache),
        emitter: Some(prepared.emitter),
        _codex_black_box: prepared.codex_black_box.take(),
        _ownership: Some(prepared.ownership),
    })
}

#[cfg(feature = "desktop")]
async fn connect_desktop(
    app: &AppHandle,
    startup: &HubStartup,
    retry: bool,
) -> Result<HubConnection, String> {
    let mut state = startup.state.lock().await;
    if startup.closing.load(Ordering::Acquire) {
        return Err("monitor_closing".into());
    }
    let follow_owner = match *state {
        HubStartupState::Ready => {
            return app
                .try_state::<HubRuntime>()
                .map(|runtime| {
                    refreshed_core_connection(Some(&startup.app_data), &runtime.connection)
                })
                .ok_or_else(|| "core_startup_state".to_owned())
        }
        HubStartupState::Failed(code) => return Err(code.into()),
        HubStartupState::WaitingForOwner if !retry => return Err("core_owner_not_ready".into()),
        HubStartupState::WaitingForOwner => true,
        HubStartupState::Initial => false,
    };

    let app_data = startup.app_data.clone();
    let emit_handle = app.clone();
    let prepared = tauri::async_runtime::spawn_blocking(move || {
        if !follow_owner {
            startup_diag::core_phase(CorePhase::Discovery);
            let emitter = Arc::new(move |snapshot: HubSnapshot| {
                let _ = emit_handle.emit(SNAPSHOT_EVENT, snapshot);
            });
            match choose_hub(&app_data, Some(emitter)) {
                Err(StartupError::OwnerBusy) => {}
                outcome => return outcome,
            }
        }
        startup_diag::core_phase(CorePhase::WaitingForOwner);
        wait_for_owner(Duration::from_millis(2500), |deadline| {
            probe_existing_core(&app_data, deadline)
        })
        .map(CoreStart::External)
    })
    .await;

    if startup.closing.load(Ordering::Acquire) {
        return Err("monitor_closing".into());
    }
    let result = match prepared {
        Ok(result) => result.and_then(prepare_desktop_runtime),
        Err(_) => Err(StartupError::Io(
            "core_startup_worker",
            io::Error::other("startup worker did not finish"),
        )),
    };
    match result {
        Ok(runtime) => {
            let connection = runtime.connection.clone();
            app.manage(runtime);
            if startup.closing.load(Ordering::Acquire) {
                cleanup(app);
                return Err("monitor_closing".into());
            }
            *state = HubStartupState::Ready;
            startup_diag::core_phase(CorePhase::Attached);
            Ok(connection)
        }
        Err(error) => {
            let code = error.code();
            *state = if matches!(error, StartupError::OwnerNotReady) {
                HubStartupState::WaitingForOwner
            } else {
                HubStartupState::Failed(code)
            };
            startup_diag::managed_failure(code, error.raw_os_error());
            Err(code.into())
        }
    }
}

#[cfg(feature = "desktop")]
pub fn cleanup(app: &AppHandle) {
    if let Some(startup) = app.try_state::<HubStartup>() {
        startup.closing.store(true, Ordering::Release);
    }
    if let Some(runtime) = app.try_state::<HubRuntime>() {
        if let Some(runtime_path) = &runtime.runtime_path {
            let _ = fs::remove_file(runtime_path);
        }
    }
}

#[cfg(feature = "desktop")]
pub fn resume(app: &AppHandle) {
    let Some(runtime) = app.try_state::<HubRuntime>() else {
        return;
    };
    let (Some(registry_path), Some(store), Some(emitter), Some(registry_cache)) = (
        runtime.registry_path.clone(),
        runtime.store.clone(),
        runtime.emitter.clone(),
        runtime.registry_cache.clone(),
    ) else {
        return;
    };
    let codex_sources = runtime.codex_sources.clone();
    tauri::async_runtime::spawn(async move {
        import_core_sources(
            &registry_path,
            &codex_sources,
            &store,
            &emitter,
            &registry_cache,
        );
    });
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn get_hub_connection(
    app: AppHandle,
    state: TauriState<'_, HubStartup>,
    retry: Option<bool>,
) -> Result<HubConnection, String> {
    connect_desktop(&app, &state, retry.unwrap_or(false)).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub fn get_hub_snapshot(state: TauriState<'_, HubRuntime>) -> Result<HubSnapshot, String> {
    state
        .store
        .as_ref()
        .ok_or_else(|| "hub_snapshot_available_over_http".to_string())?
        .0
        .lock()
        .map(|store| store.snapshot())
        .map_err(|_| "hub_store_unavailable".to_string())
}

fn valid_codex_thread_id(value: &str) -> bool {
    if value.len() != 36 {
        return false;
    }
    value.chars().enumerate().all(|(index, character)| {
        if matches!(index, 8 | 13 | 18 | 23) {
            character == '-'
        } else {
            character.is_ascii_hexdigit()
        }
    })
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub fn open_codex_thread(thread_id: String) -> Result<(), String> {
    if !valid_codex_thread_id(&thread_id) {
        return Err("invalid_codex_thread_id".to_string());
    }
    std::process::Command::new("explorer.exe")
        .arg(format!("codex://threads/{thread_id}"))
        .spawn()
        .map(|_| ())
        .map_err(|_| "codex_navigation_failed".to_string())
}

fn opencode_project_uri(directory: &str) -> Result<String, &'static str> {
    let path = Path::new(directory);
    if directory.len() > 500 || directory.contains('\0') || !path.is_absolute() || !path.is_dir() {
        return Err("invalid_opencode_directory");
    }
    let mut uri = url::Url::parse("opencode://open-project").map_err(|_| "invalid_opencode_uri")?;
    uri.query_pairs_mut().append_pair("directory", directory);
    Ok(uri.into())
}

fn opencode_desktop_executable(local_app_data: &Path) -> Result<PathBuf, &'static str> {
    let executable = local_app_data
        .join("Programs")
        .join("@opencode-aidesktop")
        .join("OpenCode.exe");
    executable
        .is_file()
        .then_some(executable)
        .ok_or("opencode_desktop_not_found")
}

#[cfg(feature = "desktop")]
const OPENCODE_COLD_START_READY_DELAY: Duration = Duration::from_secs(7);

#[cfg(all(feature = "desktop", windows))]
fn exact_process_running(executable: &Path) -> Result<bool, String> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    let expected = executable.to_string_lossy();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err("opencode_navigation_probe_failed".to_string());
        }

        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut has_entry = Process32FirstW(snapshot, &mut entry) != 0;
        while has_entry {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, entry.th32ProcessID);
            if !process.is_null() {
                let mut buffer = vec![0u16; 32_768];
                let mut size = buffer.len() as u32;
                if QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut size) != 0 {
                    let process_path = OsString::from_wide(&buffer[..size as usize]);
                    if process_path
                        .to_string_lossy()
                        .eq_ignore_ascii_case(&expected)
                    {
                        CloseHandle(process);
                        CloseHandle(snapshot);
                        return Ok(true);
                    }
                }
                CloseHandle(process);
            }
            has_entry = Process32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    Ok(false)
}

fn opencode_project_label(directory: &Path) -> Result<String, &'static str> {
    directory
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .ok_or("invalid_opencode_project_label")
}

fn accessible_project_name_matches(accessible_name: &str, project_label: &str) -> bool {
    let accessible_name = accessible_name.trim();
    let project_label = project_label.trim();
    accessible_name.eq_ignore_ascii_case(project_label)
        || accessible_name
            .strip_suffix(project_label)
            .is_some_and(|prefix| prefix.chars().last().is_some_and(char::is_whitespace))
}

#[cfg(all(feature = "desktop", windows))]
fn process_image_matches(process_id: u32, executable: &Path) -> bool {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process_id);
        if process.is_null() {
            return false;
        }
        let mut buffer = vec![0u16; 32_768];
        let mut size = buffer.len() as u32;
        let matched = QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut size) != 0
            && OsString::from_wide(&buffer[..size as usize])
                .to_string_lossy()
                .eq_ignore_ascii_case(&executable.to_string_lossy());
        CloseHandle(process);
        matched
    }
}

#[cfg(all(feature = "desktop", windows))]
fn select_opencode_project_in_new_layout(
    executable: &Path,
    directory: &Path,
) -> Result<(), String> {
    use std::thread;
    use uiautomation::{
        patterns::{UIInvokePattern, UITogglePattern},
        types::{ControlType, ToggleState, UIProperty},
        variants::Value,
        UIAutomation, UIElement,
    };

    const HOME_LABELS: [&str; 2] = ["Главная", "Home"];
    const SERVER_SECTION_MARKERS: [&str; 2] = ["проекты сервера", "server projects"];
    const RELAY_SERVER_NAME: &str = "PetCrew Relay";

    fn aria_properties(element: &UIElement) -> String {
        match element
            .get_property_value(UIProperty::AriaProperties)
            .and_then(|value| value.get_value())
        {
            Ok(Value::STRING(value)) => value,
            _ => String::new(),
        }
    }

    let project_label = opencode_project_label(directory).map_err(str::to_string)?;
    let automation = UIAutomation::new().map_err(|_| "opencode_accessibility_unavailable")?;
    let windows = automation
        .create_matcher()
        .name("OpenCode")
        .classname("Chrome_WidgetWin_1")
        .depth(4)
        .timeout(0)
        .find_all()
        .map_err(|_| "opencode_window_not_found")?;
    let mut windows = windows.into_iter().filter(|window| {
        window
            .get_process_id()
            .is_ok_and(|process_id| process_image_matches(process_id, executable))
            && window.is_offscreen().is_ok_and(|offscreen| !offscreen)
    });
    let window = windows.next().ok_or("opencode_window_not_found")?;
    if windows.next().is_some() {
        return Err("opencode_window_ambiguous".to_string());
    }

    let home = HOME_LABELS
        .iter()
        .find_map(|label| {
            automation
                .create_matcher()
                .from(window.clone())
                .control_type(ControlType::Button)
                .name(*label)
                .depth(12)
                .timeout(0)
                .find_first()
                .ok()
        })
        .ok_or("opencode_home_control_not_found")?;
    let home_toggle = home
        .get_pattern::<UITogglePattern>()
        .map_err(|_| "opencode_home_control_unavailable")?;
    if home_toggle
        .get_toggle_state()
        .map_err(|_| "opencode_home_state_unavailable")?
        != ToggleState::On
    {
        home_toggle
            .toggle()
            .map_err(|_| "opencode_home_navigation_failed")?;
        thread::sleep(Duration::from_millis(500));
    }

    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    let mut relay_section_seen = false;
    loop {
        let buttons = automation
            .create_matcher()
            .from(window.clone())
            .control_type(ControlType::Button)
            .depth(24)
            .timeout(0)
            .find_all()
            .map_err(|_| "opencode_project_list_unavailable")?;
        let mut server_sections = buttons
            .iter()
            .filter_map(|button| {
                let name = button.get_name().ok()?;
                let normalized = name.to_lowercase();
                SERVER_SECTION_MARKERS
                    .iter()
                    .any(|marker| normalized.contains(marker))
                    .then(|| {
                        button
                            .get_bounding_rectangle()
                            .ok()
                            .map(|bounds| (bounds.get_top(), name))
                    })
                    .flatten()
            })
            .collect::<Vec<_>>();
        server_sections.sort_by_key(|(top, _)| *top);

        if let Some(relay_section) = server_sections
            .iter()
            .position(|(_, name)| name.contains(RELAY_SERVER_NAME))
        {
            relay_section_seen = true;
            let section_top = server_sections[relay_section].0;
            let section_bottom = server_sections
                .get(relay_section + 1)
                .map_or(i32::MAX, |(top, _)| *top);

            let mut candidates = buttons.into_iter().filter(|button| {
                let Ok(bounds) = button.get_bounding_rectangle() else {
                    return false;
                };
                if bounds.get_top() <= section_top || bounds.get_top() >= section_bottom {
                    return false;
                }
                button
                    .get_name()
                    .is_ok_and(|name| accessible_project_name_matches(&name, &project_label))
            });
            if let Some(project) = candidates.next() {
                if candidates.next().is_some() {
                    return Err("opencode_project_ambiguous".to_string());
                }
                if aria_properties(&project).contains("current=page") {
                    return Ok(());
                }
                project
                    .get_pattern::<UIInvokePattern>()
                    .and_then(|pattern| pattern.invoke())
                    .map_err(|_| "opencode_project_selection_failed")?;
                thread::sleep(Duration::from_millis(350));
                return Ok(());
            }
        }

        if std::time::Instant::now() >= deadline {
            return Err(if relay_section_seen {
                "opencode_project_not_registered".to_string()
            } else {
                "opencode_relay_section_not_found".to_string()
            });
        }
        thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(feature = "desktop")]
async fn launch_opencode_uri(
    executable: &Path,
    uri: &str,
    was_running: bool,
    cold_start_ready_delay: Duration,
) -> Result<(), String> {
    std::process::Command::new(executable)
        .arg(uri)
        .spawn()
        .map_err(|_| "opencode_navigation_failed".to_string())?;

    if was_running {
        return Ok(());
    }

    tokio::time::sleep(cold_start_ready_delay).await;
    std::process::Command::new(executable)
        .arg(uri)
        .spawn()
        .map(|_| ())
        .map_err(|_| "opencode_navigation_failed".to_string())
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn open_opencode_project(directory: String) -> Result<(), String> {
    let uri = opencode_project_uri(&directory).map_err(str::to_string)?;
    let local_app_data =
        std::env::var_os("LOCALAPPDATA").ok_or_else(|| "local_app_data_missing".to_string())?;
    let executable =
        opencode_desktop_executable(Path::new(&local_app_data)).map_err(str::to_string)?;
    let was_running = exact_process_running(&executable)?;
    launch_opencode_uri(
        &executable,
        &uri,
        was_running,
        OPENCODE_COLD_START_READY_DELAY,
    )
    .await?;

    #[cfg(windows)]
    {
        let fallback_executable = executable.clone();
        let fallback_directory = PathBuf::from(directory);
        tokio::task::spawn_blocking(move || {
            select_opencode_project_in_new_layout(&fallback_executable, &fallback_directory)
        })
        .await
        .map_err(|_| "opencode_accessibility_task_failed".to_string())??;
    }

    Ok(())
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub fn acknowledge_hub_agent(
    app: AppHandle,
    state: TauriState<'_, HubRuntime>,
    key: String,
) -> Result<HubSnapshot, String> {
    let snapshot = {
        let mut store = state
            .store
            .as_ref()
            .ok_or_else(|| "hub_acknowledgement_available_over_http".to_string())?
            .0
            .lock()
            .map_err(|_| "hub_store_unavailable".to_string())?;
        store
            .acknowledge(&key)
            .map_err(|_| "hub_agent_not_found".to_string())?
    };
    let _ = app.emit(SNAPSHOT_EVENT, snapshot.clone());
    Ok(snapshot)
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub fn clear_hub(app: AppHandle, state: TauriState<'_, HubRuntime>) -> Result<HubSnapshot, String> {
    let snapshot = {
        let mut store = state
            .store
            .as_ref()
            .ok_or_else(|| "hub_clear_available_only_on_core".to_string())?
            .0
            .lock()
            .map_err(|_| "hub_store_unavailable".to_string())?;
        store.reset_monitor()
    };
    let _ = app.emit(SNAPSHOT_EVENT, snapshot.clone());
    Ok(snapshot)
}

pub(crate) const CARD_CONTRACT_CHECK_NAMES: [&str; 8] = [
    "generic_all_phases",
    "children_all_phases",
    "root_navigation",
    "named_result",
    "other_provider",
    "completion_replay",
    "cache_migration",
    "registry_replay",
];

const CARD_CONTRACT_PHASES: [AgentPhase; 10] = [
    AgentPhase::Queued,
    AgentPhase::Planning,
    AgentPhase::Working,
    AgentPhase::Idle,
    AgentPhase::WaitingInput,
    AgentPhase::WaitingApproval,
    AgentPhase::Blocked,
    AgentPhase::Completed,
    AgentPhase::Failed,
    AgentPhase::Cancelled,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CardContractCheckError {
    pub(crate) check: &'static str,
    pub(crate) message: &'static str,
}

fn contract_ensure(
    check: &'static str,
    condition: bool,
    message: &'static str,
) -> Result<(), CardContractCheckError> {
    if condition {
        Ok(())
    } else {
        Err(CardContractCheckError { check, message })
    }
}

fn contract_event_type(phase: AgentPhase) -> EventType {
    match phase {
        AgentPhase::Completed => EventType::Completed,
        AgentPhase::Failed => EventType::Failed,
        AgentPhase::Cancelled => EventType::Cancelled,
        AgentPhase::WaitingApproval => EventType::AttentionRequested,
        _ => EventType::Started,
    }
}

fn contract_result_payload(
    phase: AgentPhase,
    summary: String,
    occurred_at: &str,
) -> Option<ResultPayload> {
    phase.is_terminal().then_some(ResultPayload {
        summary,
        outcome: match phase {
            AgentPhase::Failed => ResultOutcome::Failure,
            AgentPhase::Cancelled => ResultOutcome::Cancelled,
            _ => ResultOutcome::Success,
        },
        completed_at: occurred_at.to_string(),
        unread: true,
    })
}

fn contract_generic_action(phase: AgentPhase) -> &'static str {
    match phase {
        AgentPhase::Queued => "Продолжает работу",
        AgentPhase::Planning => "Выполняет план",
        AgentPhase::Working => "Начал задачу",
        AgentPhase::Idle => "Сессия приостановлена в OpenCode",
        AgentPhase::WaitingInput => "Ждёт ответа",
        AgentPhase::WaitingApproval => "Ждёт подтверждения",
        AgentPhase::Blocked => "Ход прерван",
        _ => "Задача завершена",
    }
}

fn contract_generic_event(
    event_id: &str,
    sequence: u64,
    session_seed: &str,
    turn_seed: &str,
    phase: AgentPhase,
) -> AgentEvent {
    let occurred_at = Utc::now().to_rfc3339();
    AgentEvent {
        protocol_version: PROTOCOL_VERSION.to_string(),
        event_id: event_id.to_string(),
        sequence,
        occurred_at: occurred_at.clone(),
        provider: Provider::Codex,
        session_id: format!("session:{}", opaque_digest(session_seed)),
        agent_id: format!("turn:{}", opaque_digest(turn_seed)),
        parent_agent_id: None,
        event_type: contract_event_type(phase),
        payload: EventPayload {
            task: Some(TaskPayload {
                title: "Задача Codex".to_string(),
                detail: None,
            }),
            phase: Some(phase),
            current_action: Some(contract_generic_action(phase).to_string()),
            attention: (phase == AgentPhase::WaitingApproval).then_some(AttentionPayload {
                kind: AttentionKind::Approval,
                summary: "Ждёт подтверждения".to_string(),
                requested_at: occurred_at.clone(),
            }),
            result: contract_result_payload(phase, "Задача завершена".to_string(), &occurred_at),
            ..EventPayload::default()
        },
    }
}

fn contract_child_event(
    event_id: &str,
    sequence: u64,
    session_seed: &str,
    turn_seed: &str,
    parent_seed: &str,
    phase: AgentPhase,
) -> AgentEvent {
    let occurred_at = Utc::now().to_rfc3339();
    AgentEvent {
        protocol_version: PROTOCOL_VERSION.to_string(),
        event_id: event_id.to_string(),
        sequence,
        occurred_at: occurred_at.clone(),
        provider: Provider::Codex,
        session_id: format!("session:{}", opaque_digest(session_seed)),
        agent_id: format!("turn:{}", opaque_digest(turn_seed)),
        parent_agent_id: Some(format!("turn:{}", opaque_digest(parent_seed))),
        event_type: contract_event_type(phase),
        payload: EventPayload {
            task: Some(TaskPayload {
                title: "Контрактный помощник".to_string(),
                detail: None,
            }),
            phase: Some(phase),
            current_action: Some("Работает над частью".to_string()),
            attention: (phase == AgentPhase::WaitingApproval).then_some(AttentionPayload {
                kind: AttentionKind::Approval,
                summary: "Ждёт решения по части".to_string(),
                requested_at: occurred_at.clone(),
            }),
            result: contract_result_payload(phase, "Часть завершена".to_string(), &occurred_at),
            ..EventPayload::default()
        },
    }
}

fn contract_named_result_event() -> AgentEvent {
    let occurred_at = Utc::now().to_rfc3339();
    AgentEvent {
        protocol_version: PROTOCOL_VERSION.to_string(),
        event_id: "contract-named-result".to_string(),
        sequence: 1,
        occurred_at: occurred_at.clone(),
        provider: Provider::Codex,
        session_id: format!("session:{}", opaque_digest("contract-named-session")),
        agent_id: format!("turn:{}", opaque_digest("contract-named-turn")),
        parent_agent_id: None,
        event_type: EventType::Completed,
        payload: EventPayload {
            task: Some(TaskPayload {
                title: "Ручной отчёт".to_string(),
                detail: None,
            }),
            phase: Some(AgentPhase::Completed),
            current_action: Some("Готовит отчёт".to_string()),
            result: Some(ResultPayload {
                summary: "Отчёт готов".to_string(),
                outcome: ResultOutcome::Success,
                completed_at: occurred_at,
                unread: true,
            }),
            ..EventPayload::default()
        },
    }
}

fn contract_opencode_root_event() -> AgentEvent {
    AgentEvent {
        protocol_version: PROTOCOL_VERSION.to_string(),
        event_id: "contract-opencode-root".to_string(),
        sequence: 1,
        occurred_at: Utc::now().to_rfc3339(),
        provider: Provider::Opencode,
        session_id: format!("session:{}", opaque_digest("contract-opencode-session")),
        agent_id: format!("root:{}", opaque_digest("contract-opencode-session")),
        parent_agent_id: None,
        event_type: EventType::Started,
        payload: EventPayload {
            task: Some(TaskPayload {
                title: "Задача OpenCode".to_string(),
                detail: None,
            }),
            phase: Some(AgentPhase::Working),
            current_action: Some("Работает в OpenCode".to_string()),
            ..EventPayload::default()
        },
    }
}

fn contract_simulator_event() -> AgentEvent {
    AgentEvent {
        protocol_version: PROTOCOL_VERSION.to_string(),
        event_id: "contract-simulator-event".to_string(),
        sequence: 1,
        occurred_at: Utc::now().to_rfc3339(),
        provider: Provider::Simulator,
        session_id: "contract-simulator-session".to_string(),
        agent_id: "contract-simulator-agent".to_string(),
        parent_agent_id: None,
        event_type: EventType::Activity,
        payload: EventPayload {
            task: Some(TaskPayload {
                title: "Задача симулятора".to_string(),
                detail: None,
            }),
            phase: Some(AgentPhase::Working),
            current_action: Some("Симуляция события".to_string()),
            ..EventPayload::default()
        },
    }
}

struct CardContractWorkspace {
    root: PathBuf,
    files: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
}

impl CardContractWorkspace {
    fn create() -> Result<Self, CardContractCheckError> {
        let base = std::env::temp_dir();
        for attempt in 0_u32..16 {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or_default();
            let root = base.join(format!(
                "petcrew-card-contract-{}-{nanos}-{attempt}",
                std::process::id()
            ));
            match fs::create_dir(&root) {
                Ok(()) => {
                    return Ok(Self {
                        root,
                        files: Vec::new(),
                        dirs: Vec::new(),
                    })
                }
                Err(_) => continue,
            }
        }
        Err(CardContractCheckError {
            check: "fixture_cleanup",
            message: "fixture directory unavailable",
        })
    }

    fn file(&mut self, name: &str) -> PathBuf {
        let path = self.root.join(name);
        self.files.push(path.clone());
        path
    }

    fn subdir(&mut self, name: &str) -> Result<PathBuf, CardContractCheckError> {
        let path = self.root.join(name);
        fs::create_dir(&path).map_err(|_| CardContractCheckError {
            check: "registry_replay",
            message: "fixture registry unavailable",
        })?;
        self.dirs.push(path.clone());
        Ok(path)
    }

    fn cleanup(self) -> Result<(), CardContractCheckError> {
        for file in &self.files {
            if file.exists() {
                fs::remove_file(file).map_err(|_| CardContractCheckError {
                    check: "fixture_cleanup",
                    message: "fixture file cleanup failed",
                })?;
            }
        }
        for dir in self.dirs.iter().rev() {
            fs::remove_dir(dir).map_err(|_| CardContractCheckError {
                check: "fixture_cleanup",
                message: "fixture directory cleanup failed",
            })?;
        }
        fs::remove_dir(&self.root).map_err(|_| CardContractCheckError {
            check: "fixture_cleanup",
            message: "fixture workspace cleanup failed",
        })
    }
}

fn check_generic_all_phases() -> Result<(), CardContractCheckError> {
    let mut store = EventStore::load(None);
    for (index, phase) in CARD_CONTRACT_PHASES.into_iter().enumerate() {
        let sequence = u64::try_from(index + 1).unwrap_or(u64::MAX);
        let event = contract_generic_event(
            &format!("contract-generic-{index}"),
            sequence,
            "contract-generic-session",
            &format!("contract-generic-turn-{index}"),
            phase,
        );
        store.apply(event).map_err(|_| CardContractCheckError {
            check: "generic_all_phases",
            message: "generic event rejected",
        })?;
    }
    let snapshot = store.snapshot();
    let inbox = store.completion_inbox(0);
    let terminal_receipts = inbox
        .completions
        .iter()
        .filter(|record| record.phase.is_terminal())
        .count();
    contract_ensure(
        "generic_all_phases",
        snapshot.agents.is_empty(),
        "generic turns left visible cards",
    )?;
    contract_ensure(
        "generic_all_phases",
        terminal_receipts == 3,
        "terminal generic receipts missing",
    )
}

fn check_children_all_phases() -> Result<(), CardContractCheckError> {
    let mut store = EventStore::load(None);
    for (index, phase) in CARD_CONTRACT_PHASES.into_iter().enumerate() {
        let sequence = u64::try_from(index + 1).unwrap_or(u64::MAX);
        let event = contract_child_event(
            &format!("contract-child-{index}"),
            sequence,
            "contract-child-session",
            &format!("contract-child-turn-{index}"),
            "contract-child-parent",
            phase,
        );
        store.apply(event).map_err(|_| CardContractCheckError {
            check: "children_all_phases",
            message: "child event rejected",
        })?;
    }
    let snapshot = store.snapshot();
    let inbox = store.completion_inbox(0);
    contract_ensure(
        "children_all_phases",
        snapshot.agents.is_empty(),
        "child turns left visible cards",
    )?;
    contract_ensure(
        "children_all_phases",
        inbox.completions.is_empty(),
        "child turns leaked completion records",
    )
}

fn check_root_navigation() -> Result<(), CardContractCheckError> {
    let mut store = EventStore::load(None);
    let root = discovered_event(
        "contract-root-thread",
        "contract-root-thread",
        None,
        r"C:\Projects\ContractRoot",
        "Живая задача контракта",
        "Работает в Codex",
        AgentPhase::Working,
        Utc::now().timestamp_millis(),
        false,
    )
    .ok_or(CardContractCheckError {
        check: "root_navigation",
        message: "root fixture unavailable",
    })?;
    let root_key = root.key();
    store.apply(root).map_err(|_| CardContractCheckError {
        check: "root_navigation",
        message: "root event rejected",
    })?;
    let generic = contract_generic_event(
        "contract-root-generic",
        1,
        "contract-root-generic-session",
        "contract-root-generic-turn",
        AgentPhase::Working,
    );
    let snapshot = store.apply(generic).map_err(|_| CardContractCheckError {
        check: "root_navigation",
        message: "generic follow-up rejected",
    })?;
    contract_ensure(
        "root_navigation",
        snapshot.agents.len() == 1,
        "root visibility changed",
    )?;
    let root_card = snapshot
        .agents
        .iter()
        .find(|agent| agent.key == root_key)
        .ok_or(CardContractCheckError {
            check: "root_navigation",
            message: "root card missing",
        })?;
    contract_ensure(
        "root_navigation",
        root_card.task == "Живая задача контракта",
        "root title changed",
    )?;
    contract_ensure(
        "root_navigation",
        root_card
            .navigation
            .as_ref()
            .is_some_and(|navigation| navigation.target == "contract-root-thread"),
        "root navigation changed",
    )
}

fn check_named_result() -> Result<(), CardContractCheckError> {
    let mut store = EventStore::load(None);
    let snapshot =
        store
            .apply(contract_named_result_event())
            .map_err(|_| CardContractCheckError {
                check: "named_result",
                message: "named result event rejected",
            })?;
    contract_ensure(
        "named_result",
        snapshot.agents.len() == 1,
        "named result card missing",
    )?;
    let card = &snapshot.agents[0];
    contract_ensure(
        "named_result",
        card.result.as_deref() == Some("Отчёт готов"),
        "named result summary lost",
    )?;
    contract_ensure("named_result", card.unread, "named result unread lost")
}

fn check_other_provider() -> Result<(), CardContractCheckError> {
    let mut store = EventStore::load(None);
    store
        .apply(contract_opencode_root_event())
        .map_err(|_| CardContractCheckError {
            check: "other_provider",
            message: "opencode event rejected",
        })?;
    let snapshot = store
        .apply(contract_simulator_event())
        .map_err(|_| CardContractCheckError {
            check: "other_provider",
            message: "simulator event rejected",
        })?;
    contract_ensure(
        "other_provider",
        snapshot.agents.len() == 2,
        "other provider cards missing",
    )
}

fn check_completion_replay() -> Result<(), CardContractCheckError> {
    let mut store = EventStore::load(None);
    let event = contract_generic_event(
        "contract-replay-terminal",
        1,
        "contract-replay-session",
        "contract-replay-turn",
        AgentPhase::Completed,
    );
    store
        .apply(event.clone())
        .map_err(|_| CardContractCheckError {
            check: "completion_replay",
            message: "terminal generic rejected",
        })?;
    let inbox = store.completion_inbox(0);
    let first = inbox.completions.first().ok_or(CardContractCheckError {
        check: "completion_replay",
        message: "sanitized receipt missing",
    })?;
    let completion_id = first.completion_id.clone();
    let cursor = store.completion_cursor;
    contract_ensure(
        "completion_replay",
        inbox.completions.len() == 1,
        "unexpected receipt count",
    )?;
    let replay = store.apply(event);
    let inbox_after = store.completion_inbox(0);
    contract_ensure(
        "completion_replay",
        matches!(replay, Err(ApplyError::Replay)),
        "replayed terminal was not rejected",
    )?;
    contract_ensure(
        "completion_replay",
        store.completion_cursor == cursor
            && inbox_after.completions.len() == 1
            && inbox_after.completions[0].completion_id == completion_id,
        "receipt identity changed on replay",
    )
}

fn check_cache_migration(
    workspace: &mut CardContractWorkspace,
) -> Result<(), CardContractCheckError> {
    let cache_path = workspace.file("hub-cache.json");
    let mut store = EventStore::load(Some(cache_path.clone()));
    let root = discovered_event(
        "contract-cache-root",
        "contract-cache-root",
        None,
        r"C:\Projects\ContractCache",
        "Корневая задача кэша",
        "Работает в Codex",
        AgentPhase::Working,
        Utc::now().timestamp_millis(),
        false,
    )
    .ok_or(CardContractCheckError {
        check: "cache_migration",
        message: "cache root fixture unavailable",
    })?;
    let root_key = root.key();
    store.apply(root).map_err(|_| CardContractCheckError {
        check: "cache_migration",
        message: "cache root rejected",
    })?;
    let root_snapshot = store
        .snapshot()
        .agents
        .first()
        .cloned()
        .ok_or(CardContractCheckError {
            check: "cache_migration",
            message: "cache root card missing",
        })?;
    let mut generic = root_snapshot.clone();
    generic.agent_id = format!("turn:{}", opaque_digest("contract-cache-generic"));
    generic.parent_agent_id = None;
    generic.task = "Задача Codex".to_string();
    generic.current_action = "Начал задачу".to_string();
    generic.phase = AgentPhase::Working;
    generic.result = None;
    generic.unread = false;
    generic.change_summary = None;
    generic.return_receipt = None;
    generic.key = format!("codex:{}:{}", generic.session_id, generic.agent_id);
    store.agents.insert(generic.key.clone(), generic);
    for (index, phase) in CARD_CONTRACT_PHASES.into_iter().enumerate() {
        let mut child = root_snapshot.clone();
        child.agent_id = format!("bootstrap-child:{index:064x}");
        child.parent_agent_id = Some(root_snapshot.agent_id.clone());
        child.key = format!("codex:{}:{}", child.session_id, child.agent_id);
        child.phase = phase;
        store.agents.insert(child.key.clone(), child);
    }
    store
        .apply(contract_generic_event(
            "contract-cache-terminal",
            1,
            "contract-cache-session",
            "contract-cache-turn",
            AgentPhase::Completed,
        ))
        .map_err(|_| CardContractCheckError {
            check: "cache_migration",
            message: "cache terminal generic rejected",
        })?;
    store.persist();
    let before_revision = store.revision;
    drop(store);

    let reloaded = EventStore::load(Some(cache_path));
    let snapshot = reloaded.snapshot();
    let inbox = reloaded.completion_inbox(0);
    contract_ensure(
        "cache_migration",
        snapshot.agents.len() == 1,
        "cache reload kept polluted cards",
    )?;
    contract_ensure(
        "cache_migration",
        snapshot.agents[0].key == root_key,
        "cache reload lost the genuine root",
    )?;
    contract_ensure(
        "cache_migration",
        reloaded.revision == before_revision + 1,
        "cache migration revision unchanged",
    )?;
    contract_ensure(
        "cache_migration",
        inbox.completions.len() == 1 && reloaded.completion_cursor == inbox.completions[0].cursor,
        "cache reload lost the completion receipt",
    )
}

fn write_contract_registry_file(
    path: &Path,
    event: &AgentEvent,
) -> Result<(), CardContractCheckError> {
    let bytes = serde_json::to_vec(event).map_err(|_| CardContractCheckError {
        check: "registry_replay",
        message: "registry fixture serialization failed",
    })?;
    fs::write(path, bytes).map_err(|_| CardContractCheckError {
        check: "registry_replay",
        message: "registry fixture write failed",
    })
}

fn check_registry_replay(
    workspace: &mut CardContractWorkspace,
) -> Result<(), CardContractCheckError> {
    let registry = workspace.subdir("registry")?;
    let generic_path = workspace.file("registry/generic.json");
    let child_path = workspace.file("registry/child.json");
    let root_path = workspace.file("registry/root.json");
    let opencode_path = workspace.file("registry/opencode.json");
    let terminal_path = workspace.file("registry/terminal.json");
    write_contract_registry_file(
        &generic_path,
        &contract_generic_event(
            "contract-registry-generic",
            1,
            "contract-registry-generic-session",
            "contract-registry-generic-turn",
            AgentPhase::Working,
        ),
    )?;
    write_contract_registry_file(
        &child_path,
        &contract_child_event(
            "contract-registry-child",
            1,
            "contract-registry-child-session",
            "contract-registry-child-turn",
            "contract-registry-child-parent",
            AgentPhase::Working,
        ),
    )?;
    write_contract_registry_file(
        &root_path,
        &discovered_event(
            "contract-registry-root",
            "contract-registry-root",
            None,
            r"C:\Projects\ContractRegistry",
            "Задача из реестра",
            "Работает в Codex",
            AgentPhase::Working,
            Utc::now().timestamp_millis(),
            false,
        )
        .ok_or(CardContractCheckError {
            check: "registry_replay",
            message: "registry root fixture unavailable",
        })?,
    )?;
    write_contract_registry_file(&opencode_path, &contract_opencode_root_event())?;

    let store = SharedStore(Arc::new(Mutex::new(EventStore::load(None))));
    let first = import_registry(&registry, &store, Utc::now());
    {
        let guard = store.0.lock().map_err(|_| CardContractCheckError {
            check: "registry_replay",
            message: "registry store unavailable",
        })?;
        let snapshot = guard.snapshot();
        contract_ensure(
            "registry_replay",
            first.is_some(),
            "registry import reported no change",
        )?;
        contract_ensure(
            "registry_replay",
            snapshot.agents.len() == 2,
            "registry kept generic/child cards",
        )?;
        contract_ensure(
            "registry_replay",
            snapshot.agents.iter().any(|agent| {
                agent
                    .navigation
                    .as_ref()
                    .is_some_and(|navigation| navigation.target == "contract-registry-root")
            }),
            "registry lost the real root",
        )?;
        contract_ensure(
            "registry_replay",
            snapshot
                .agents
                .iter()
                .any(|agent| agent.task == "Задача OpenCode"),
            "registry lost the other-provider card",
        )?;
    }

    write_contract_registry_file(
        &terminal_path,
        &contract_generic_event(
            "contract-registry-terminal",
            2,
            "contract-registry-terminal-session",
            "contract-registry-terminal-turn",
            AgentPhase::Completed,
        ),
    )?;
    let second = import_registry(&registry, &store, Utc::now());
    {
        let guard = store.0.lock().map_err(|_| CardContractCheckError {
            check: "registry_replay",
            message: "registry store unavailable",
        })?;
        let inbox = guard.completion_inbox(0);
        contract_ensure(
            "registry_replay",
            second.is_some() && inbox.completions.len() == 1,
            "terminal receipt not imported exactly once",
        )?;
    }
    let third = import_registry(&registry, &store, Utc::now());
    {
        let guard = store.0.lock().map_err(|_| CardContractCheckError {
            check: "registry_replay",
            message: "registry store unavailable",
        })?;
        let inbox = guard.completion_inbox(0);
        contract_ensure(
            "registry_replay",
            third.is_none() && inbox.completions.len() == 1,
            "repeated registry import changed receipts",
        )
    }
}

pub(crate) fn card_contract_check() -> Result<(), CardContractCheckError> {
    check_generic_all_phases()?;
    check_children_all_phases()?;
    check_root_navigation()?;
    check_named_result()?;
    check_other_provider()?;
    check_completion_replay()?;
    let mut workspace = CardContractWorkspace::create()?;
    if let Err(error) = check_cache_migration(&mut workspace) {
        let _ = workspace.cleanup();
        return Err(error);
    }
    if let Err(error) = check_registry_replay(&mut workspace) {
        let _ = workspace.cleanup();
        return Err(error);
    }
    workspace.cleanup()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use futures_util::StreamExt;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tower::ServiceExt;

    fn temp_registry(name: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("petcrew-{name}-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[tokio::test]
    async fn input_attention_http_archive_is_exact_atomic_and_preserves_completed_card() {
        use axum::body::to_bytes;
        use rusqlite::Connection as SqlConnection;
        let directory = temp_registry("input-attention-http-archive");
        let codex = directory.join("codex");
        let sessions = codex.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let thread_id = "fixture-thread";
        let rollout = sessions.join("fixture.jsonl");
        let call = serde_json::json!({"type":"response_item","payload":{
            "type":"function_call","name":"request_user_input_async","call_id":"fixture-call",
            "arguments":"{\"questions\":[{},{}]}"}})
        .to_string()
            + "\n";
        let output = serde_json::json!({"type":"response_item","payload":{
            "type":"function_call_output","call_id":"fixture-call","output":"{\"accepted\":true}"}})
        .to_string()
            + "\n";
        fs::write(&rollout, format!("{call}{output}")).unwrap();
        let database = codex.join("state.sqlite");
        let db = SqlConnection::open(&database).unwrap();
        db.execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY,rollout_path TEXT NOT NULL); ")
            .unwrap();
        db.execute(
            "INSERT INTO threads(id,rollout_path) VALUES(?1,?2)",
            rusqlite::params![thread_id, rollout.to_string_lossy()],
        )
        .unwrap();
        let index = codex.join("session_index.jsonl");
        fs::write(&index, "").unwrap();
        let archive_path = directory.join("input-attention-archive.json");

        let mut store = EventStore::load(None);
        let mut event = discovered_event(
            thread_id,
            thread_id,
            None,
            r"C:\fixture",
            "Fixture",
            "Completed",
            AgentPhase::Completed,
            Utc::now().timestamp_millis(),
            false,
        )
        .unwrap();
        event.payload.input_attention = Some(InputAttentionPayload { pending_count: 2 });
        let exact_key = event.key();
        store.apply(event).unwrap();
        let store = SharedStore(Arc::new(Mutex::new(store)));
        let router = build_router(HttpState {
            token: Arc::new("fixture-token".into()),
            store: store.clone(),
            codex_sources: Some((database, index)),
            archive_path: Some(archive_path.clone()),
            emitter: None,
            completion_notifier: test_notifier(),
        });

        let first = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/v1/input-attention?thread_id={thread_id}"))
                    .header(AUTHORIZATION, "Bearer fixture-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let first_bytes = to_bytes(first.into_body(), 64 * 1024).await.unwrap();
        let first_json: serde_json::Value = serde_json::from_slice(&first_bytes).unwrap();
        let generation = first_json["generation"].as_str().unwrap().to_owned();
        assert_eq!(first_json["pending"].as_array().unwrap().len(), 2);

        let post = |items: serde_json::Value, generation: String| {
            Request::builder()
                .method(Method::POST)
                .uri("/v1/input-attention/archive")
                .header(AUTHORIZATION, "Bearer fixture-token")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::json!({"thread_id":thread_id,"generation":generation,"items":items,
                "reason":"superseded","authority":"user_reviewed","evidence_digest":"c".repeat(64)})
                    .to_string(),
                ))
                .unwrap()
        };

        let unauthorized = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/input-attention/archive")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        let unknown_field = router.clone().oneshot(Request::builder().method(Method::POST)
            .uri("/v1/input-attention/archive").header(AUTHORIZATION, "Bearer fixture-token")
            .header(CONTENT_TYPE, "application/json").body(Body::from(serde_json::json!({
                "thread_id":thread_id,"generation":generation.clone(),"items":[{"call_id":"fixture-call","index":0}],
                "reason":"superseded","authority":"user_reviewed","evidence_digest":"c".repeat(64),"question":"private"}).to_string())).unwrap())
            .await.unwrap();
        assert_eq!(unknown_field.status(), StatusCode::BAD_REQUEST);

        let invalid = router
            .clone()
            .oneshot(post(
                serde_json::json!([
            {"call_id":"fixture-call","index":0},{"call_id":"missing","index":0}]),
                generation.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::CONFLICT);
        let stale = router
            .clone()
            .oneshot(post(
                serde_json::json!([{"call_id":"fixture-call","index":0}]),
                "d".repeat(64),
            ))
            .await
            .unwrap();
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        let duplicate = router
            .clone()
            .oneshot(post(
                serde_json::json!([
            {"call_id":"fixture-call","index":0},{"call_id":"fixture-call","index":0}]),
                generation.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(duplicate.status(), StatusCode::CONFLICT);
        assert!(!archive_path.exists());

        let archived = router
            .clone()
            .oneshot(post(
                serde_json::json!([{"call_id":"fixture-call","index":0}]),
                generation.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(archived.status(), StatusCode::OK);
        let archive_bytes = to_bytes(archived.into_body(), 64 * 1024).await.unwrap();
        let archive_json: serde_json::Value = serde_json::from_slice(&archive_bytes).unwrap();
        assert_eq!(archive_json["pending"].as_array().unwrap().len(), 1);
        assert_eq!(archive_json["pending"][0]["index"], 1);
        assert_eq!(archive_json["archived"].as_array().unwrap().len(), 1);
        assert_eq!(archive_json["archived"][0]["authority"], "user_reviewed");
        assert_eq!(
            archive_json["archived"][0]["evidence_digest"],
            "c".repeat(64)
        );

        let snapshot = store.0.lock().unwrap().snapshot();
        let card = snapshot
            .agents
            .iter()
            .find(|agent| agent.key == exact_key)
            .unwrap();
        assert_eq!(card.phase, AgentPhase::Completed);
        assert!(card.unread);
        assert!(card.navigation.is_some());
        assert_eq!(card.input_attention.as_ref().unwrap().pending_count, 1);

        let replay = router
            .clone()
            .oneshot(post(
                serde_json::json!([{"call_id":"fixture-call","index":0}]),
                generation.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::OK);
        assert_eq!(
            store
                .0
                .lock()
                .unwrap()
                .snapshot()
                .agents
                .iter()
                .find(|agent| agent.key == exact_key)
                .unwrap()
                .input_attention
                .as_ref()
                .unwrap()
                .pending_count,
            1
        );

        drop(router);
        let history = input_attention_archive::ArchiveHistory::read(&archive_path).unwrap();
        assert!(history.contains(
            thread_id,
            &generation,
            &input_attention_archive::QuestionIdentity {
                call_id: "fixture-call".into(),
                index: 0
            }
        ));
        drop(db);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn shared_headless_preparation_exposes_persisted_archive_before_import() {
        let directory = temp_registry("headless-attention-storage");
        let storage = OnceLock::new();
        initialize_attention_archive_storage(&directory, &storage);
        let path = storage.get().unwrap();
        assert_eq!(path, &directory.join("input-attention-archive.json"));
        let mut history = input_attention_archive::ArchiveHistory::default();
        history
            .archive_batch(
                path,
                &[input_attention_archive::Disposition {
                    thread_id: "headless-root".into(),
                    generation: "a".repeat(64),
                    item: input_attention_archive::QuestionIdentity {
                        call_id: "headless-old".into(),
                        index: 0,
                    },
                    archived_at_unix_ms: 1,
                    reason: "superseded".into(),
                    authority: "user_reviewed".into(),
                    evidence_digest: "b".repeat(64),
                }],
            )
            .unwrap();
        let reloaded = input_attention_archive::ArchiveHistory::read(path).unwrap();
        assert_eq!(reloaded.records().len(), 1);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn archive_projection_counter_preserves_working_and_completed_card_state() {
        for (suffix, phase) in [
            ("working", AgentPhase::Working),
            ("completed", AgentPhase::Completed),
        ] {
            let thread_id = format!("projection-{suffix}");
            let mut event = discovered_event(
                &thread_id,
                &thread_id,
                None,
                r"C:\fixture",
                "Fixture",
                "State",
                phase,
                Utc::now().timestamp_millis(),
                false,
            )
            .unwrap();
            event.payload.input_attention = Some(InputAttentionPayload { pending_count: 2 });
            let key = event.key();
            let navigation = event.payload.navigation.clone();
            let mut store = EventStore::load(None);
            store.apply(event).unwrap();
            let refreshed = refresh_archived_projection(&mut store, &thread_id, 1).unwrap();
            let card = refreshed
                .agents
                .iter()
                .find(|agent| agent.key == key)
                .unwrap();
            assert_eq!(card.phase, phase);
            assert_eq!(card.input_attention.as_ref().unwrap().pending_count, 1);
            assert_eq!(card.navigation, navigation);
            assert_eq!(card.unread, phase.is_terminal());
        }
    }

    #[test]
    fn exact_disposition_filters_incomplete_checkpoint_after_cold_recovery() {
        let directory = temp_registry("input-attention-incomplete-restart");
        let sessions = directory.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("incomplete.jsonl");
        let call = serde_json::json!({"type":"response_item","payload":{
            "type":"function_call","name":"request_user_input_async","call_id":"incomplete-call",
            "arguments":"{\"questions\":[{},{}]}"}})
        .to_string()
            + "\n";
        let output = serde_json::json!({"type":"response_item","payload":{
            "type":"function_call_output","call_id":"incomplete-call","output":"{\"accepted\":true}"}}).to_string() + "\n";
        fs::write(&rollout, format!("{call}{output}")).unwrap();
        let thread_id = "incomplete-thread";
        let first = rollout_state(&rollout, &sessions).unwrap();
        assert!(!rollout_recovery_complete(&rollout, &sessions));
        assert_eq!(first.pending_async_input.confirmed_count(), 2);
        let generation = first.generation.clone().unwrap();
        let directory_archive = directory.join("archive.json");
        let mut history = input_attention_archive::ArchiveHistory::default();
        history
            .archive_batch(
                &directory_archive,
                &[input_attention_archive::Disposition {
                    thread_id: thread_id.into(),
                    generation: generation.clone(),
                    item: input_attention_archive::QuestionIdentity {
                        call_id: "incomplete-call".into(),
                        index: 0,
                    },
                    archived_at_unix_ms: 1,
                    reason: "superseded".into(),
                    authority: "user_reviewed".into(),
                    evidence_digest: "e".repeat(64),
                }],
            )
            .unwrap();
        let mut projected = first;
        apply_archived_attention_filter(thread_id, &mut projected, &history);
        assert_eq!(
            confirmed_question_identities(&projected.pending_async_input)
                .iter()
                .map(|item| item.index)
                .collect::<Vec<_>>(),
            vec![1]
        );

        let canonical = fs::canonicalize(&rollout).unwrap();
        CODEX_ROLLOUT_STATES
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .remove(&canonical);
        CODEX_ROLLOUT_CHECKPOINTS
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .remove(&rollout_checkpoint_key(&canonical));
        let mut cold = rollout_state(&rollout, &sessions).unwrap();
        assert!(!rollout_recovery_complete(&rollout, &sessions));
        apply_archived_attention_filter(
            thread_id,
            &mut cold,
            &input_attention_archive::ArchiveHistory::read(&directory_archive).unwrap(),
        );
        assert_eq!(
            confirmed_question_identities(&cold.pending_async_input)
                .iter()
                .map(|item| item.index)
                .collect::<Vec<_>>(),
            vec![1]
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn rollout_extra_budget_is_bounded_and_round_robin_for_many_sources() {
        let requests = (0..100)
            .map(|index| {
                (
                    format!("rollout-key-{index:03}"),
                    (MAX_ROLLOUT_EXTRA_CHUNK_BYTES, index),
                )
            })
            .collect::<HashMap<_, _>>();
        let mut seed_rotation = None;
        let mut served = HashSet::new();
        for _ in 0..100 {
            let mut budget = RolloutPassBudget::allocate(
                requests.clone(),
                HashMap::new(),
                seed_rotation.as_deref(),
                None,
            );
            let granted_bytes: u64 = budget.grants.values().sum();
            assert!(granted_bytes <= MAX_ROLLOUT_EXTRA_BYTES_PER_PASS);
            assert!(budget.grants.len() <= 1);
            let selected = budget.grants.keys().next().unwrap().clone();
            if served.is_empty() {
                assert_eq!(
                    selected, "rollout-key-099",
                    "most recently updated source seeds first"
                );
            }
            assert_eq!(
                budget.grant(&selected, MAX_ROLLOUT_EXTRA_CHUNK_BYTES),
                granted_bytes
            );
            assert_eq!(budget.grant(&selected, MAX_ROLLOUT_EXTRA_CHUNK_BYTES), 0);
            assert!(budget.is_seed_grant(&selected));
            assert!(served.insert(selected));
            seed_rotation = budget.last_seed_key.clone();
        }
        assert_eq!(served.len(), 100);

        let fleet = (0..139)
            .map(|index| {
                (
                    format!("fleet-key-{index:03}"),
                    (MAX_ROLLOUT_EXTRA_CHUNK_BYTES, index),
                )
            })
            .collect::<HashMap<_, _>>();
        let mut seed_rotation = None;
        let mut fleet_served = HashSet::new();
        for _ in 0..139 {
            let budget = RolloutPassBudget::allocate(
                fleet.clone(),
                HashMap::new(),
                seed_rotation.as_deref(),
                None,
            );
            let granted_bytes = budget.grants.values().sum::<u64>();
            assert_eq!(granted_bytes, MAX_ROLLOUT_EXTRA_BYTES_PER_PASS);
            assert_eq!(budget.seed_grants.len(), 1);
            let selected = budget.seed_grants.iter().next().unwrap().clone();
            assert!(fleet_served.insert(selected));
            seed_rotation = budget.last_seed_key.clone();
        }
        assert_eq!(
            fleet_served.len(),
            139,
            "unequal recency ranks must still rotate without starvation"
        );
    }

    #[test]
    fn resolved_hint_ledger_fails_closed_at_bound_without_evicting_first_identity() {
        let mut checkpoint = RolloutAttentionCheckpoint {
            generation: "a".repeat(64),
            observed_length: 1,
            safe_cursor: 1,
            attention: AsyncInputAttention::default(),
            catchup_cursor: 0,
            catchup_attention: AsyncInputAttention::default(),
            catchup_skip_line: false,
            catchup_skipped_unknown: false,
            catchup_stalled_length: None,
            recent_seed_complete: true,
            resolved_attention_items: Vec::new(),
            recovery_complete: false,
        };
        for index in 0..MAX_RESOLVED_ATTENTION_ITEMS {
            let item = HashSet::from([(format!("resolved-call-{index}"), 0)]);
            assert_eq!(
                record_resolved_attention_items(&mut checkpoint, &item).len(),
                1
            );
        }
        let first = HashSet::from([("resolved-call-0".to_string(), 0)]);
        let overflow =
            HashSet::from([(format!("resolved-call-{MAX_RESOLVED_ATTENTION_ITEMS}"), 0)]);
        assert!(record_resolved_attention_items(&mut checkpoint, &overflow).is_empty());
        assert!(record_resolved_attention_items(&mut checkpoint, &first).is_empty());
        assert_eq!(
            checkpoint.resolved_attention_items.len(),
            MAX_RESOLVED_ATTENTION_ITEMS
        );
        assert_eq!(
            checkpoint.resolved_attention_items[0].call_id,
            "resolved-call-0"
        );
    }

    #[test]
    fn same_length_replacement_receives_bootstrap_budget() {
        let directory = temp_registry("rollout-replacement-budget");
        let sessions = directory.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("replaced.jsonl");
        let old_noise = format!("{}\n", "x".repeat(64 * 1024)).repeat(18);
        let new_noise = format!("{}\n", "y".repeat(64 * 1024))
            + &format!("{}\n", "x".repeat(64 * 1024)).repeat(17);
        let old_lifecycle = interruption_record("task_started", "old-turn", "2026-11-11T00:00:00Z");
        let new_lifecycle = interruption_record("task_started", "new-turn", "2026-11-11T00:00:00Z");
        let old_contents = format!("{old_noise}{old_lifecycle}\n");
        let new_contents = format!("{new_noise}{new_lifecycle}\n");
        assert_eq!(old_contents.len(), new_contents.len());
        fs::write(&rollout, old_contents).unwrap();
        assert_eq!(
            rollout_state(&rollout, &sessions)
                .unwrap()
                .active_turn
                .as_deref(),
            Some("old-turn")
        );
        let _caught_up = rollout_state(&rollout, &sessions).unwrap();
        assert!(rollout_recovery_complete(&rollout, &sessions));

        fs::write(&rollout, new_contents).unwrap();
        let mut budget = RolloutPassBudget::for_paths(&[(rollout.clone(), 0)], &sessions);
        let key = rollout_checkpoint_key(&fs::canonicalize(&rollout).unwrap());
        let granted = budget.grants.get(&key).copied().unwrap_or(0);
        assert!(
            granted > 0,
            "a stale-generation complete checkpoint must bootstrap again"
        );
        assert!(granted <= MAX_ROLLOUT_EXTRA_CHUNK_BYTES);
        let replaced = rollout_state_with_budget(&rollout, &sessions, &mut budget).unwrap();
        assert_eq!(replaced.active_turn.as_deref(), Some("new-turn"));
        assert!(!rollout_recovery_complete(&rollout, &sessions));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn reconnect_resolves_fresh_healthy_descriptor_and_preserves_fallback() {
        let directory = temp_registry("fresh-core-connection");
        let fallback = HubConnection {
            endpoint: "http://127.0.0.1:1".into(),
            token: "a".repeat(64),
            protocol_version: PROTOCOL_VERSION.into(),
        };
        assert_eq!(
            refreshed_core_connection(None, &fallback).endpoint,
            fallback.endpoint
        );
        assert_eq!(
            refreshed_core_connection(Some(&directory), &fallback).endpoint,
            fallback.endpoint
        );
        let listener = StdTcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let responder = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut request = [0u8; 1024];
            stream.read(&mut request).unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
        });
        let secret = directory.join("hub-secret.txt");
        fs::write(&secret, "b".repeat(64)).unwrap();
        let descriptor = RuntimeDescriptor {
            endpoint: endpoint.clone(),
            protocol_version: PROTOCOL_VERSION.into(),
            process_id: std::process::id(),
            secret_file: secret.to_string_lossy().into_owned(),
        };
        fs::write(
            directory.join("hub-runtime.json"),
            serde_json::to_vec(&descriptor).unwrap(),
        )
        .unwrap();
        let current = refreshed_core_connection(Some(&directory), &fallback);
        responder.join().unwrap();
        assert_eq!(current.endpoint, endpoint);
        assert_eq!(current.token, "b".repeat(64));
        // Closed health endpoint retains the known startup connection.
        assert_eq!(
            refreshed_core_connection(Some(&directory), &fallback).endpoint,
            fallback.endpoint
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn core_poll_schedule_keeps_codex_at_five_seconds_and_skips_registry_missed_ticks() {
        assert_eq!(CODEX_POLL_INTERVAL_SECONDS, 5);
        let start = Instant::now();
        let mut schedule = CorePollSchedule::new(start, 30);
        assert!(!schedule.registry_due(start + Duration::from_secs(29)));
        assert!(schedule.registry_due(start + Duration::from_secs(30)));
        schedule.registry_completed(start + Duration::from_millis(30_001));
        assert!(
            !schedule.registry_due(start + Duration::from_millis(60_001) - Duration::from_nanos(1))
        );
        assert!(schedule.registry_due(start + Duration::from_millis(60_001)));
        schedule.registry_completed(start + Duration::from_millis(90_001));
        assert!(!schedule
            .registry_due(start + Duration::from_millis(120_001) - Duration::from_nanos(1)));
        assert!(schedule.registry_due(start + Duration::from_millis(120_001)));
        schedule.set_registry_interval(start + Duration::from_secs(121), 45);
        assert!(!schedule.registry_due(start + Duration::from_secs(165)));
        assert!(schedule.registry_due(start + Duration::from_secs(166)));
    }

    #[test]
    fn core_poll_schedule_coalesces_delayed_registry_timer_without_catch_up() {
        let start = Instant::now();
        let mut schedule = CorePollSchedule::new(start, 30);
        let due = start + Duration::from_secs(30);
        assert!(schedule.registry_due(due + Duration::from_millis(1)));
        let delayed_completion = due + Duration::from_secs(7) + Duration::from_millis(250);
        schedule.registry_completed(delayed_completion);
        assert!(!schedule.registry_due(delayed_completion + Duration::from_millis(29_999)));
        assert!(schedule.registry_due(delayed_completion + Duration::from_secs(30)));
        schedule.registry_completed(
            delayed_completion + Duration::from_secs(30) + Duration::from_millis(4),
        );
        assert!(!schedule.registry_due(delayed_completion + Duration::from_secs(60)));
        assert!(schedule
            .registry_due(delayed_completion + Duration::from_secs(60) + Duration::from_millis(4)));
    }

    #[test]
    fn core_ownership_rejects_a_second_live_owner_and_recovers_after_release() {
        let app_data = temp_registry("core-ownership");
        let first = acquire_core_ownership(&app_data).unwrap();
        let error = match acquire_core_ownership(&app_data) {
            Ok(_) => panic!("second Core owner was accepted"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        drop(first);
        let second = acquire_core_ownership(&app_data).unwrap();
        drop(second);
        fs::remove_dir_all(app_data).unwrap();
    }

    fn sample_event(event_id: &str, sequence: u64) -> AgentEvent {
        AgentEvent {
            protocol_version: PROTOCOL_VERSION.to_string(),
            event_id: event_id.to_string(),
            sequence,
            occurred_at: "2026-07-17T16:00:00+03:00".to_string(),
            provider: Provider::Simulator,
            session_id: "hub-test".to_string(),
            agent_id: "agent-1".to_string(),
            parent_agent_id: None,
            event_type: EventType::Progress,
            payload: EventPayload {
                project: Some(ProjectPayload {
                    id: "petcrew".to_string(),
                    name: "PetCrew".to_string(),
                    path: None,
                }),
                task: Some(TaskPayload {
                    title: "Проверить local hub".to_string(),
                    detail: None,
                }),
                phase: Some(AgentPhase::Working),
                progress: Some(EventProgress {
                    kind: ProgressKind::Steps,
                    current: Some(sequence),
                    total: Some(10),
                    label: format!("Шаг {sequence}"),
                    source: ProgressSource::Explicit,
                }),
                current_action: Some(format!("Выполняет шаг {sequence}")),
                ..EventPayload::default()
            },
        }
    }

    fn completed_event(index: usize, unread: bool) -> AgentEvent {
        let mut event = sample_event(&format!("event-completed-{index}"), 1);
        event.agent_id = format!("completed-{index:03}");
        event.occurred_at = (DateTime::parse_from_rfc3339("2026-07-18T12:00:00+03:00").unwrap()
            + chrono::Duration::minutes(index as i64))
        .to_rfc3339();
        event.event_type = EventType::Completed;
        event.payload.progress = None;
        event.payload.result = Some(ResultPayload {
            summary: format!("Готово {index}"),
            outcome: ResultOutcome::Success,
            completed_at: event.occurred_at.clone(),
            unread,
        });
        event
    }

    fn recent_opencode_completion(event_id: &str, session_digest: &str) -> AgentEvent {
        let completed_at = Utc::now().to_rfc3339();
        let mut event = completed_event(0, true);
        event.event_id = event_id.to_string();
        event.occurred_at = completed_at.clone();
        event.provider = Provider::Opencode;
        event.session_id = format!("session:{session_digest}");
        event.agent_id = format!("root:{session_digest}");
        event.payload.result.as_mut().unwrap().completed_at = completed_at;
        event
    }

    fn recent_codex_completion(
        event_id: &str,
        session_digest: &str,
        turn_digest: &str,
    ) -> AgentEvent {
        let completed_at = Utc::now().to_rfc3339();
        let mut event = completed_event(0, true);
        event.event_id = event_id.to_string();
        event.occurred_at = completed_at.clone();
        event.provider = Provider::Codex;
        event.session_id = format!("session:{session_digest}");
        event.agent_id = format!("turn:{turn_digest}");
        event.parent_agent_id = None;
        event.payload.result.as_mut().unwrap().completed_at = completed_at;
        event
    }

    fn registry_fixture_event(
        event_id: &str,
        sequence: u64,
        now: DateTime<Utc>,
        terminal: bool,
    ) -> AgentEvent {
        let mut event = if terminal {
            completed_event(sequence as usize, true)
        } else {
            sample_event(event_id, sequence)
        };
        event.event_id = event_id.to_string();
        event.sequence = sequence;
        event.occurred_at = now.to_rfc3339();
        if terminal {
            event.payload.result.as_mut().unwrap().completed_at = event.occurred_at.clone();
        }
        event
    }

    fn write_registry_event(path: &Path, event: &AgentEvent) {
        fs::write(path, serde_json::to_vec(event).unwrap()).unwrap();
    }

    #[test]
    fn registry_cache_reuses_parsed_json_and_invalidates_changes_and_atomic_replacements() {
        let registry = temp_registry("cache-change-replace");
        let path = registry.join("agent.json");
        let now = Utc::now();
        write_registry_event(&path, &registry_fixture_event("cache-first", 1, now, false));
        let mut cache = RegistryScanCache::default();

        assert_eq!(
            scan_registry_cached(&registry, now, &mut cache).events[0].event_id,
            "cache-first"
        );
        assert_eq!(
            scan_registry_cached(&registry, now + chrono::Duration::seconds(1), &mut cache)
                .events
                .len(),
            1
        );
        assert_eq!(cache.reads, 1);
        assert_eq!(cache.parses, 1);
        assert_eq!(cache.entries.len(), 1);
        assert!(cache.entries.len() <= MAX_REGISTRY_FILES);

        let mut changed = registry_fixture_event("cache-changed", 2, now, false);
        changed.payload.task.as_mut().unwrap().title = "Изменённый файл".to_string();
        write_registry_event(&path, &changed);
        let old_stamp = SystemTime::now() - Duration::from_secs(120);
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old_stamp))
            .unwrap();
        assert_eq!(
            scan_registry_cached(&registry, now, &mut cache).events[0].event_id,
            "cache-changed"
        );
        assert_eq!(cache.parses, 2);

        let replacement_stamp = SystemTime::now() - Duration::from_secs(120);
        let replacement_original = registry_fixture_event("replace-0001", 3, now, false);
        write_registry_event(&path, &replacement_original);
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(replacement_stamp))
            .unwrap();
        assert_eq!(
            scan_registry_cached(&registry, now, &mut cache).events[0].event_id,
            "replace-0001"
        );
        let prior_signature = registry_path_signature(&path).unwrap();
        let old_handle = std::fs::File::open(&path).unwrap();
        let replacement = registry.join("replacement.tmp");
        write_registry_event(
            &replacement,
            &registry_fixture_event("replace-0002", 3, now, false),
        );
        assert_eq!(
            fs::metadata(&replacement).unwrap().len(),
            prior_signature.length
        );
        fs::OpenOptions::new()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(replacement_stamp))
            .unwrap();
        fs::rename(&replacement, &path).unwrap();
        let replacement_signature = registry_path_signature(&path).unwrap();
        assert_eq!(replacement_signature.length, prior_signature.length);
        assert_eq!(replacement_signature.modified, prior_signature.modified);
        #[cfg(windows)]
        assert_ne!(replacement_signature.identity, prior_signature.identity);
        assert_eq!(
            scan_registry_cached(&registry, now, &mut cache).events[0].event_id,
            "replace-0002"
        );
        assert_eq!(cache.parses, 4);
        drop(old_handle);
        fs::remove_dir_all(registry).unwrap();
    }

    #[test]
    fn registry_cache_deletion_and_ttl_advance_on_cache_hits() {
        let registry = temp_registry("cache-delete-ttl");
        let active_path = registry.join("active.json");
        let terminal_path = registry.join("terminal.json");
        let now = Utc::now();
        write_registry_event(
            &active_path,
            &registry_fixture_event("cache-active", 1, now, false),
        );
        write_registry_event(
            &terminal_path,
            &registry_fixture_event("cache-terminal", 2, now, true),
        );
        let mut cache = RegistryScanCache::default();
        assert_eq!(
            scan_registry_cached(&registry, now, &mut cache)
                .events
                .len(),
            2
        );
        assert_eq!(cache.parses, 2);

        let active_expired = scan_registry_cached(
            &registry,
            now + chrono::Duration::hours(ACTIVE_REGISTRY_TTL_HOURS) + chrono::Duration::seconds(1),
            &mut cache,
        );
        assert_eq!(active_expired.events.len(), 1);
        assert!(active_expired
            .expired_active_keys
            .contains(&registry_fixture_event("cache-active", 1, now, false).key()));
        assert!(!active_path.exists());
        assert!(terminal_path.exists());
        assert_eq!(cache.parses, 2);

        let terminal_expired = scan_registry_cached(
            &registry,
            now + chrono::Duration::hours(TERMINAL_REGISTRY_TTL_HOURS)
                + chrono::Duration::seconds(1),
            &mut cache,
        );
        assert!(terminal_expired.events.is_empty());
        assert!(!terminal_path.exists());
        assert_eq!(cache.parses, 2);

        let deleted_path = registry.join("deleted.json");
        write_registry_event(
            &deleted_path,
            &registry_fixture_event("cache-delete", 4, now, false),
        );
        let _ = scan_registry_cached(&registry, now, &mut cache);
        assert!(cache.entries.contains_key(&deleted_path));
        fs::remove_file(&deleted_path).unwrap();
        let _ = scan_registry_cached(&registry, now, &mut cache);
        assert!(!cache.entries.contains_key(&deleted_path));
        fs::remove_dir_all(registry).unwrap();
    }

    #[test]
    fn registry_cache_removes_malformed_oversize_and_read_error_entries() {
        let registry = temp_registry("cache-errors");
        let malformed = registry.join("malformed.json");
        fs::write(&malformed, b"{").unwrap();
        let oversize = registry.join("oversize.json");
        fs::write(&oversize, vec![b'x'; MAX_REGISTRY_EVENT_BYTES as usize + 1]).unwrap();
        let mut cache = RegistryScanCache::default();
        assert!(scan_registry_cached(&registry, Utc::now(), &mut cache)
            .events
            .is_empty());
        assert!(!malformed.exists());
        assert!(!oversize.exists());
        assert!(cache.entries.is_empty());
        assert_eq!(cache.reads, 1);
        assert_eq!(cache.parses, 1);

        let read_error = registry.join("read-error.json");
        write_registry_event(
            &read_error,
            &registry_fixture_event("read-error-first", 1, Utc::now(), false),
        );
        let _ = scan_registry_cached(&registry, Utc::now(), &mut cache);
        assert!(cache.entries.contains_key(&read_error));
        write_registry_event(
            &read_error,
            &registry_fixture_event("read-error-second", 2, Utc::now(), false),
        );
        fs::OpenOptions::new()
            .write(true)
            .open(&read_error)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(SystemTime::now() + Duration::from_secs(120)),
            )
            .unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let locked = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&read_error)
                .unwrap();
            let _ = scan_registry_cached(&registry, Utc::now(), &mut cache);
            assert!(!cache.entries.contains_key(&read_error));
            drop(locked);
            assert_eq!(
                scan_registry_cached(&registry, Utc::now(), &mut cache).events[0].event_id,
                "read-error-second"
            );
            assert!(cache.entries.contains_key(&read_error));
        }
        fs::remove_dir_all(registry).unwrap();
    }

    #[test]
    fn registry_cache_read_metadata_race_guard_rejects_changed_identity_or_length() {
        let registry = temp_registry("cache-race");
        let path = registry.join("event.json");
        write_registry_event(
            &path,
            &registry_fixture_event("cache-race", 1, Utc::now(), false),
        );
        let signature = registry_path_signature(&path).unwrap();
        let mut changed = signature.clone();
        changed.length += 1;
        assert!(!registry_read_is_stable(
            &signature,
            &changed,
            &signature,
            signature.length as usize
        ));
        assert!(!registry_read_is_stable(
            &signature,
            &signature,
            &changed,
            signature.length as usize
        ));
        assert!(registry_read_is_stable(
            &signature,
            &signature,
            &signature,
            signature.length as usize
        ));
        fs::remove_dir_all(registry).unwrap();
    }

    #[test]
    fn registry_read_work_for_unchanged_minute_is_bounded_and_reduced() {
        let registry = temp_registry("cache-work-count");
        let now = Utc::now();
        for index in 0..100 {
            let mut event = registry_fixture_event(&format!("work-{index}"), index + 1, now, false);
            event.payload.progress.as_mut().unwrap().total = Some(100);
            event.validate().unwrap();
            write_registry_event(&registry.join(format!("{index}.json")), &event);
        }
        let mut old_reads = 0;
        let mut old_parses = 0;
        for second in (0..=60).step_by(5) {
            let mut no_cache = RegistryScanCache::default();
            assert_eq!(
                scan_registry_cached(
                    &registry,
                    now + chrono::Duration::seconds(second),
                    &mut no_cache
                )
                .events
                .len(),
                100
            );
            old_reads += no_cache.reads;
            old_parses += no_cache.parses;
        }
        let mut cache = RegistryScanCache::default();
        for second in (0..=60).step_by(30) {
            assert_eq!(
                scan_registry_cached(
                    &registry,
                    now + chrono::Duration::seconds(second),
                    &mut cache
                )
                .events
                .len(),
                100
            );
        }
        assert_eq!((old_reads, old_parses), (1300, 1300));
        assert_eq!((cache.reads, cache.parses), (100, 100));
        println!("registry_unchanged_60s files=100 old_scans=13 new_scans=3 old_reads={old_reads} new_reads={} old_parses={old_parses} new_parses={}", cache.reads, cache.parses);
        fs::remove_dir_all(registry).unwrap();
    }

    fn codex_waiting_approval(
        event_id: &str,
        sequence: u64,
        session_id: String,
        agent_id: String,
        occurred_at: &str,
    ) -> AgentEvent {
        let mut event = sample_event(event_id, sequence);
        event.provider = Provider::Codex;
        event.session_id = session_id;
        event.agent_id = agent_id;
        event.event_type = EventType::AttentionRequested;
        event.occurred_at = occurred_at.to_string();
        event.payload.phase = Some(AgentPhase::WaitingApproval);
        event.payload.progress = None;
        event.payload.current_action = Some("Ждёт подтверждения".to_string());
        event.payload.attention = Some(AttentionPayload {
            kind: AttentionKind::Approval,
            summary: "Ждёт подтверждения".to_string(),
            requested_at: occurred_at.to_string(),
        });
        event
    }

    fn codex_working_turn(
        event_id: &str,
        sequence: u64,
        session_id: String,
        agent_id: String,
        occurred_at: &str,
    ) -> AgentEvent {
        let mut event =
            codex_waiting_approval(event_id, sequence, session_id, agent_id, occurred_at);
        event.event_type = EventType::Started;
        event.payload.phase = Some(AgentPhase::Working);
        event.payload.current_action = Some("Начал задачу".to_string());
        event.payload.attention = None;
        event
    }

    fn generic_codex_hook_turn(mut event: AgentEvent) -> AgentEvent {
        event.payload.task = Some(TaskPayload {
            title: "Задача Codex".to_string(),
            detail: None,
        });
        event
    }

    fn test_notifier() -> tokio::sync::watch::Sender<u64> {
        tokio::sync::watch::channel(0_u64).0
    }

    fn test_http_state() -> HttpState {
        HttpState {
            token: Arc::new("test-token".to_string()),
            store: SharedStore(Arc::new(Mutex::new(EventStore::load(None)))),
            codex_sources: None,
            archive_path: None,
            emitter: None,
            completion_notifier: test_notifier(),
        }
    }

    #[test]
    fn accepts_truthful_progress_and_rejects_stale_sequence() {
        let mut store = EventStore::load(None);
        let snapshot = store.apply(sample_event("event-1", 1)).unwrap();
        assert_eq!(snapshot.revision, 1);
        assert_eq!(snapshot.agents[0].progress.current, Some(1));

        let error = store.apply(sample_event("event-2", 1)).unwrap_err();
        assert!(matches!(error, ApplyError::StaleSequence));
    }

    #[test]
    fn preserves_provider_change_summary_and_rejects_other_sources() {
        let mut event = sample_event("event-change-summary", 1);
        event.payload.change_summary = Some(ChangeSummaryPayload {
            files: 2,
            additions: 164,
            deletions: 0,
            source: "provider".to_string(),
        });
        let mut store = EventStore::load(None);
        let snapshot = store.apply(event).unwrap();
        let summary = snapshot.agents[0].change_summary.as_ref().unwrap();
        assert_eq!(summary.files, 2);
        assert_eq!(summary.additions, 164);
        assert_eq!(summary.deletions, 0);

        let mut invalid = sample_event("event-invalid-change-summary", 2);
        invalid.payload.change_summary = Some(ChangeSummaryPayload {
            files: 1,
            additions: 1,
            deletions: 0,
            source: "inferred".to_string(),
        });
        let error = invalid.validate().unwrap_err();
        assert!(matches!(
            error,
            ApplyError::Invalid("invalid_change_summary")
        ));
    }

    #[test]
    fn rejects_invented_step_progress() {
        let mut event = sample_event("event-invalid", 1);
        event.payload.progress.as_mut().unwrap().source = ProgressSource::Inferred;
        let error = event.validate().unwrap_err();
        assert!(matches!(error, ApplyError::Invalid("invalid_progress")));
    }

    #[test]
    fn input_attention_is_optional_bounded_and_legacy_snapshot_compatible() {
        let mut event = sample_event("input-attention-count", 1);
        event.payload.input_attention = Some(InputAttentionPayload { pending_count: 1 });
        assert!(event.validate().is_ok());
        assert!(serde_json::to_value(&event).unwrap()["payload"]
            .get("input_attention")
            .is_some());
        let mut null_attention =
            serde_json::to_value(sample_event("input-attention-null", 1)).unwrap();
        null_attention["payload"]["input_attention"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<AgentEvent>(null_attention)
            .unwrap()
            .validate()
            .is_ok());

        for pending_count in [0, 65, usize::MAX] {
            let mut invalid = sample_event("input-attention-invalid", 1);
            invalid.payload.input_attention = Some(InputAttentionPayload { pending_count });
            assert!(matches!(
                invalid.validate(),
                Err(ApplyError::Invalid("invalid_input_attention"))
            ));
        }

        let mut store = EventStore::load(None);
        let snapshot = store.apply(sample_event("legacy-snapshot", 1)).unwrap();
        let mut legacy = serde_json::to_value(&snapshot.agents[0]).unwrap();
        legacy.as_object_mut().unwrap().remove("input_attention");
        let loaded: AgentSnapshot = serde_json::from_value(legacy).unwrap();
        assert_eq!(loaded.input_attention, None);
        assert!(serde_json::to_value(&loaded)
            .unwrap()
            .get("input_attention")
            .is_none());
    }

    #[test]
    fn acknowledged_terminal_retention_keeps_pending_input_attention() {
        let mut store = EventStore::load(None);
        let mut pending = completed_event(0, false);
        pending.payload.input_attention = Some(InputAttentionPayload { pending_count: 1 });
        let pending_key = pending.key();
        store.apply(pending).unwrap();
        for index in 1..=MAX_RETAINED_AGENTS {
            store.apply(completed_event(index, false)).unwrap();
        }
        let snapshot = store.snapshot();
        let retained = snapshot
            .agents
            .iter()
            .find(|agent| agent.key == pending_key);
        assert_eq!(retained.unwrap().input_attention.unwrap().pending_count, 1);
        assert!(snapshot.agents.len() <= MAX_RETAINED_AGENTS);
    }

    #[test]
    fn terminal_state_is_sticky() {
        let mut store = EventStore::load(None);
        let mut completed = sample_event("event-complete", 1);
        completed.event_type = EventType::Completed;
        completed.payload.progress = None;
        completed.payload.result = Some(ResultPayload {
            summary: "Готово".to_string(),
            outcome: ResultOutcome::Success,
            completed_at: completed.occurred_at.clone(),
            unread: true,
        });
        store.apply(completed).unwrap();

        let error = store.apply(sample_event("event-late", 2)).unwrap_err();
        assert!(matches!(error, ApplyError::TerminalState));
    }

    #[test]
    fn legacy_opencode_root_turns_coalesce_into_one_conversation_card() {
        let mut store = EventStore::load(None);
        let session_id = format!("session:{}", "a".repeat(64));

        let mut first = sample_event("opencode-root-first", 1);
        first.provider = Provider::Opencode;
        first.session_id = session_id.clone();
        first.agent_id = "turn:legacy-first".to_string();
        first.event_type = EventType::Started;
        store.apply(first).unwrap();

        let mut next = sample_event("opencode-root-next", 2);
        next.provider = Provider::Opencode;
        next.session_id = session_id;
        next.agent_id = "turn:legacy-second".to_string();
        next.event_type = EventType::Activity;
        let snapshot = store.apply(next).unwrap();

        assert_eq!(snapshot.agents.len(), 1);
        assert_eq!(
            snapshot.agents[0].agent_id,
            format!("root:{}", "a".repeat(64))
        );
    }

    fn opencode_idle_root_event(
        event_id: &str,
        sequence: u64,
        session_digest: &str,
        phase: AgentPhase,
        event_type: EventType,
        occurred_at: &str,
        started_at: &str,
    ) -> AgentEvent {
        let mut event = sample_event(event_id, sequence);
        event.provider = Provider::Opencode;
        event.session_id = format!("session:{session_digest}");
        event.agent_id = format!("root:{session_digest}");
        event.parent_agent_id = None;
        event.event_type = event_type;
        event.occurred_at = occurred_at.to_string();
        event.payload.phase = Some(phase);
        event.payload.progress = None;
        event.payload.current_action = Some(if phase == AgentPhase::Idle {
            "Сессия приостановлена в OpenCode".to_string()
        } else {
            "Работает над задачей".to_string()
        });
        event.payload.started_at = Some(started_at.to_string());
        event
    }

    #[test]
    fn agent_phase_idle_serializes_as_idle_and_stays_nonterminal() {
        assert_eq!(AgentPhase::Idle.as_str(), "idle");
        assert!(!AgentPhase::Idle.is_terminal());
        let value = serde_json::to_value(AgentPhase::Idle).unwrap();
        assert_eq!(value, serde_json::json!("idle"));
        let parsed: AgentPhase = serde_json::from_value(serde_json::json!("idle")).unwrap();
        assert_eq!(parsed, AgentPhase::Idle);
    }

    #[test]
    fn opencode_idle_without_receipt_replays_as_nonterminal_and_same_root_restart_restores_working()
    {
        let mut store = EventStore::load(None);
        let digest = "c".repeat(64);

        let started = opencode_idle_root_event(
            "idle-started",
            1,
            &digest,
            AgentPhase::Working,
            EventType::Started,
            "2026-07-19T17:00:05+03:00",
            "2026-07-19T17:00:00+03:00",
        );
        store.apply(started).unwrap();

        let idle = opencode_idle_root_event(
            "idle-discovered",
            2,
            &digest,
            AgentPhase::Idle,
            EventType::Discovered,
            "2026-07-19T17:10:00+03:00",
            "2026-07-19T17:00:00+03:00",
        );
        let snapshot = store.apply(idle.clone()).unwrap();
        assert_eq!(snapshot.agents.len(), 1);
        assert_eq!(snapshot.agents[0].phase, AgentPhase::Idle);
        assert_eq!(snapshot.agents[0].agent_id, format!("root:{digest}"));
        assert!(snapshot.agents[0].result.is_none());
        assert!(!snapshot.agents[0].phase.is_terminal());
        assert!(store.completion_inbox(0).completions.is_empty());

        let replay = store.apply(idle).unwrap_err();
        assert!(matches!(replay, ApplyError::Replay));

        let restarted = opencode_idle_root_event(
            "idle-restarted",
            3,
            &digest,
            AgentPhase::Working,
            EventType::Started,
            "2026-07-19T17:20:05+03:00",
            "2026-07-19T17:20:00+03:00",
        );
        let snapshot = store.apply(restarted).unwrap();
        assert_eq!(snapshot.agents.len(), 1);
        assert_eq!(snapshot.agents[0].phase, AgentPhase::Working);
        assert_eq!(
            snapshot.agents[0].started_at.as_deref(),
            Some("2026-07-19T17:20:00+03:00")
        );
        assert!(snapshot.agents[0].result.is_none());
        assert!(store.completion_inbox(0).completions.is_empty());
    }

    #[test]
    fn opencode_stale_idle_cannot_reopen_an_existing_terminal_card() {
        let mut store = EventStore::load(None);
        let digest = "d".repeat(64);
        let mut completed = completed_event(2, true);
        completed.provider = Provider::Opencode;
        completed.session_id = format!("session:{digest}");
        completed.agent_id = format!("root:{digest}");
        completed.occurred_at = "2026-07-19T18:00:00+03:00".to_string();
        completed.payload.result.as_mut().unwrap().completed_at = completed.occurred_at.clone();
        store.apply(completed).unwrap();

        let stale_idle = opencode_idle_root_event(
            "stale-idle",
            2,
            &digest,
            AgentPhase::Idle,
            EventType::Discovered,
            "2026-07-19T18:05:00+03:00",
            "2026-07-19T17:00:00+03:00",
        );
        let error = store.apply(stale_idle).unwrap_err();
        assert!(matches!(error, ApplyError::TerminalState));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.agents.len(), 1);
        assert_eq!(snapshot.agents[0].phase, AgentPhase::Completed);
    }

    #[test]
    fn explicit_opencode_root_start_reactivates_a_completed_conversation() {
        let mut store = EventStore::load(None);
        let session_id = format!("session:{}", "b".repeat(64));
        let mut completed = completed_event(1, true);
        completed.provider = Provider::Opencode;
        completed.session_id = session_id.clone();
        completed.agent_id = "turn:legacy-completed".to_string();
        store.apply(completed).unwrap();

        let mut started = sample_event("opencode-root-restarted", 2);
        started.provider = Provider::Opencode;
        started.session_id = session_id;
        started.agent_id = "root:adapter-stable".to_string();
        started.event_type = EventType::Started;
        started.occurred_at = "2026-07-19T16:05:00+03:00".to_string();
        started.payload.started_at = Some(started.occurred_at.clone());
        let snapshot = store.apply(started).unwrap();

        assert_eq!(snapshot.agents.len(), 1);
        assert_eq!(snapshot.agents[0].phase, AgentPhase::Working);
        assert!(!snapshot.agents[0].unread);
        assert!(snapshot.agents[0].result.is_none());
        assert_eq!(
            snapshot.agents[0].started_at.as_deref(),
            Some("2026-07-19T16:05:00+03:00")
        );
    }

    #[test]
    fn relay_card_reactivates_terminal_card_with_newer_started_at() {
        let mut store = EventStore::load(None);
        let digest = "c".repeat(64);
        let session_id = format!("session:{digest}");
        let relay_agent_id = format!("relay:{digest}");

        let mut completed = completed_event(1, true);
        completed.provider = Provider::Codex;
        completed.session_id = session_id.clone();
        completed.agent_id = relay_agent_id.clone();
        store.apply(completed).unwrap();

        let snapshot_after_complete = store.snapshot();
        assert_eq!(snapshot_after_complete.agents.len(), 1);
        assert!(snapshot_after_complete.agents[0].phase.is_terminal());

        let mut reactivated = sample_event("relay-return-reactivation", 2);
        reactivated.provider = Provider::Codex;
        reactivated.session_id = session_id;
        reactivated.agent_id = relay_agent_id;
        reactivated.event_type = EventType::Discovered;
        reactivated.occurred_at = "2026-07-19T16:10:00+03:00".to_string();
        reactivated.payload.started_at = Some("2026-07-19T16:10:00+03:00".to_string());
        reactivated.payload.phase = Some(AgentPhase::Working);
        let snapshot = store.apply(reactivated).unwrap();

        assert_eq!(snapshot.agents.len(), 1);
        assert_eq!(snapshot.agents[0].phase, AgentPhase::Working);
        assert!(!snapshot.agents[0].unread);
        assert_eq!(
            snapshot.agents[0].started_at.as_deref(),
            Some("2026-07-19T16:10:00+03:00")
        );
    }

    #[test]
    fn relay_card_rejects_reactivation_without_newer_started_at() {
        let mut store = EventStore::load(None);
        let digest = "d".repeat(64);
        let session_id = format!("session:{digest}");
        let relay_agent_id = format!("relay:{digest}");

        let mut completed = completed_event(1, true);
        completed.provider = Provider::Codex;
        completed.session_id = session_id.clone();
        completed.agent_id = relay_agent_id.clone();
        completed.occurred_at = "2026-07-19T16:10:00+03:00".to_string();
        store.apply(completed).unwrap();

        let mut same_time = sample_event("relay-return-same-time", 2);
        same_time.provider = Provider::Codex;
        same_time.session_id = session_id;
        same_time.agent_id = relay_agent_id;
        same_time.event_type = EventType::Discovered;
        same_time.occurred_at = "2026-07-19T16:10:00+03:00".to_string();
        same_time.payload.started_at = Some("2026-07-19T16:10:00+03:00".to_string());
        same_time.payload.phase = Some(AgentPhase::Working);
        let result = store.apply(same_time);

        assert!(result.is_err());
    }

    #[test]
    fn relay_card_rejects_reactivation_for_non_relay_agent() {
        let mut store = EventStore::load(None);
        let digest = "e".repeat(64);
        let session_id = format!("session:{digest}");

        let mut completed = completed_event(1, true);
        completed.provider = Provider::Codex;
        completed.session_id = session_id.clone();
        completed.agent_id = format!("root:{digest}");
        store.apply(completed).unwrap();

        let mut reactivated = sample_event("non-relay-reactivation", 2);
        reactivated.provider = Provider::Codex;
        reactivated.session_id = session_id;
        reactivated.agent_id = format!("root:{digest}");
        reactivated.event_type = EventType::Discovered;
        reactivated.occurred_at = "2026-07-19T16:10:00+03:00".to_string();
        reactivated.payload.started_at = Some("2026-07-19T16:10:00+03:00".to_string());
        reactivated.payload.phase = Some(AgentPhase::Working);
        let result = store.apply(reactivated);

        assert!(result.is_err());
    }

    #[test]
    fn relay_card_rejects_wrong_provider() {
        let mut store = EventStore::load(None);
        let digest = "a".repeat(64);
        let session_id = format!("session:{digest}");
        let relay_agent_id = format!("relay:{digest}");

        let mut completed = completed_event(1, true);
        completed.provider = Provider::Codex;
        completed.session_id = session_id.clone();
        completed.agent_id = relay_agent_id.clone();
        let snapshot = store.apply(completed).unwrap();

        let mut reactivated = sample_event("relay-wrong-provider", 2);
        reactivated.provider = Provider::Opencode;
        reactivated.session_id = session_id;
        reactivated.agent_id = relay_agent_id;
        reactivated.event_type = EventType::Discovered;
        reactivated.occurred_at = "2026-07-19T16:10:00+03:00".to_string();
        reactivated.payload.started_at = Some("2026-07-19T16:10:00+03:00".to_string());
        reactivated.payload.phase = Some(AgentPhase::Working);
        assert!(!proves_new_relay_return(&reactivated, &snapshot.agents[0]));
    }

    #[test]
    fn relay_card_rejects_short_relay_id() {
        let mut store = EventStore::load(None);
        let digest = "b".repeat(64);
        let session_id = format!("session:{digest}");

        let mut completed = completed_event(1, true);
        completed.provider = Provider::Codex;
        completed.session_id = session_id.clone();
        completed.agent_id = format!("relay:{}", "b".repeat(32));
        store.apply(completed).unwrap();

        let mut reactivated = sample_event("relay-short-id", 2);
        reactivated.provider = Provider::Codex;
        reactivated.session_id = session_id;
        reactivated.agent_id = format!("relay:{}", "b".repeat(32));
        reactivated.event_type = EventType::Discovered;
        reactivated.occurred_at = "2026-07-19T16:10:00+03:00".to_string();
        reactivated.payload.started_at = Some("2026-07-19T16:10:00+03:00".to_string());
        reactivated.payload.phase = Some(AgentPhase::Working);
        let result = store.apply(reactivated);

        assert!(result.is_err());
    }

    #[test]
    fn relay_card_rejects_parented_agent() {
        let mut store = EventStore::load(None);
        let digest = "f".repeat(64);
        let session_id = format!("session:{digest}");
        let relay_agent_id = format!("relay:{digest}");

        let mut completed = completed_event(1, true);
        completed.provider = Provider::Codex;
        completed.session_id = session_id.clone();
        completed.agent_id = relay_agent_id.clone();
        store.apply(completed).unwrap();

        let mut reactivated = sample_event("relay-parented", 2);
        reactivated.provider = Provider::Codex;
        reactivated.session_id = session_id;
        reactivated.agent_id = relay_agent_id;
        reactivated.parent_agent_id = Some("turn:some-parent".to_string());
        reactivated.event_type = EventType::Discovered;
        reactivated.occurred_at = "2026-07-19T16:10:00+03:00".to_string();
        reactivated.payload.started_at = Some("2026-07-19T16:10:00+03:00".to_string());
        reactivated.payload.phase = Some(AgentPhase::Working);
        let result = store.apply(reactivated);

        assert!(result.is_err());
    }

    #[test]
    fn relay_card_keeps_original_terminal_card_for_mismatched_session() {
        let mut store = EventStore::load(None);
        let digest = "a".repeat(64);
        let session_id = format!("session:{digest}");
        let relay_agent_id = format!("relay:{digest}");

        let mut completed = completed_event(1, true);
        completed.provider = Provider::Codex;
        completed.session_id = session_id.clone();
        completed.agent_id = relay_agent_id.clone();
        let original_key = completed.key();
        store.apply(completed).unwrap();

        let wrong_session = format!("session:{}", "b".repeat(64));
        let mut reactivated = sample_event("relay-wrong-session", 2);
        reactivated.provider = Provider::Codex;
        reactivated.session_id = wrong_session;
        reactivated.agent_id = relay_agent_id;
        reactivated.event_type = EventType::Discovered;
        reactivated.occurred_at = "2026-07-19T16:10:00+03:00".to_string();
        reactivated.payload.started_at = Some("2026-07-19T16:10:00+03:00".to_string());
        reactivated.payload.phase = Some(AgentPhase::Working);
        let snapshot = store.apply(reactivated).unwrap();

        assert_eq!(snapshot.agents.len(), 2);
        let original = snapshot
            .agents
            .iter()
            .find(|agent| agent.key == original_key)
            .unwrap();
        assert!(original.phase.is_terminal());
        assert!(original.unread);
        assert!(original.result.is_some());
    }

    #[test]
    fn relay_queued_reactivation_clears_old_result_unread() {
        let mut store = EventStore::load(None);
        let digest = "a".repeat(64);
        let session_id = format!("session:{digest}");
        let relay_agent_id = format!("relay:{digest}");

        let mut completed = completed_event(1, true);
        completed.provider = Provider::Codex;
        completed.session_id = session_id.clone();
        completed.agent_id = relay_agent_id.clone();
        let snapshot = store.apply(completed).unwrap();
        assert!(snapshot.agents[0].unread);
        assert!(snapshot.agents[0].result.is_some());

        let mut reactivated = sample_event("relay-queued-reactivation", 2);
        reactivated.provider = Provider::Codex;
        reactivated.session_id = session_id;
        reactivated.agent_id = relay_agent_id;
        reactivated.event_type = EventType::Discovered;
        reactivated.occurred_at = "2026-07-19T16:10:00+03:00".to_string();
        reactivated.payload.started_at = Some("2026-07-19T16:10:00+03:00".to_string());
        reactivated.payload.phase = Some(AgentPhase::Queued);
        let snapshot = store.apply(reactivated).unwrap();

        assert!(!snapshot.agents[0].unread);
        assert!(snapshot.agents[0].result.is_none());
    }

    #[test]
    fn relay_card_rejects_mismatched_digests() {
        let mut store = EventStore::load(None);
        let agent_digest = "a".repeat(64);
        let session_digest = "b".repeat(64);

        let mut completed = completed_event(1, true);
        completed.provider = Provider::Codex;
        completed.session_id = format!("session:{session_digest}");
        completed.agent_id = format!("relay:{agent_digest}");
        store.apply(completed).unwrap();

        let mut reactivated = sample_event("relay-mismatched-digests", 2);
        reactivated.provider = Provider::Codex;
        reactivated.session_id = format!("session:{session_digest}");
        reactivated.agent_id = format!("relay:{agent_digest}");
        reactivated.event_type = EventType::Discovered;
        reactivated.occurred_at = "2026-07-19T16:10:00+03:00".to_string();
        reactivated.payload.started_at = Some("2026-07-19T16:10:00+03:00".to_string());
        reactivated.payload.phase = Some(AgentPhase::Working);
        let result = store.apply(reactivated);

        assert!(result.is_err());
    }

    #[test]
    fn relay_card_rejects_wrong_event_type() {
        let mut store = EventStore::load(None);
        let digest = "a".repeat(64);
        let session_id = format!("session:{digest}");
        let relay_agent_id = format!("relay:{digest}");

        let mut completed = completed_event(1, true);
        completed.provider = Provider::Codex;
        completed.session_id = session_id.clone();
        completed.agent_id = relay_agent_id.clone();
        store.apply(completed).unwrap();

        let mut reactivated = sample_event("relay-wrong-event-type", 2);
        reactivated.provider = Provider::Codex;
        reactivated.session_id = session_id;
        reactivated.agent_id = relay_agent_id;
        reactivated.event_type = EventType::Started;
        reactivated.occurred_at = "2026-07-19T16:10:00+03:00".to_string();
        reactivated.payload.started_at = Some("2026-07-19T16:10:00+03:00".to_string());
        reactivated.payload.phase = Some(AgentPhase::Working);
        let result = store.apply(reactivated);

        assert!(result.is_err());
    }

    #[test]
    fn newer_opencode_activity_recovers_a_missed_start_event() {
        let mut store = EventStore::load(None);
        let session_id = format!("session:{}", "d".repeat(64));
        let mut completed = completed_event(1, true);
        completed.provider = Provider::Opencode;
        completed.session_id = session_id.clone();
        completed.agent_id = "root:old-turn".to_string();
        store.apply(completed).unwrap();

        let mut activity = sample_event("opencode-newer-activity", 2);
        activity.provider = Provider::Opencode;
        activity.session_id = session_id;
        activity.agent_id = "root:stable".to_string();
        activity.event_type = EventType::Activity;
        activity.occurred_at = "2026-07-19T16:10:00+03:00".to_string();
        activity.payload.started_at = Some("2026-07-19T16:00:00+03:00".to_string());
        let snapshot = store.apply(activity).unwrap();

        assert_eq!(snapshot.agents[0].phase, AgentPhase::Working);
        assert_eq!(
            snapshot.agents[0].started_at.as_deref(),
            Some("2026-07-19T16:00:00+03:00")
        );
        assert!(!snapshot.agents[0].unread);
        assert!(snapshot.agents[0].result.is_none());
    }

    #[test]
    fn same_turn_opencode_activity_cannot_reopen_a_terminal_card() {
        let mut store = EventStore::load(None);
        let session_id = format!("session:{}", "e".repeat(64));
        let mut completed = completed_event(1, true);
        completed.provider = Provider::Opencode;
        completed.session_id = session_id.clone();
        completed.agent_id = "root:stable".to_string();
        store.apply(completed).unwrap();

        let mut late = sample_event("opencode-late-activity", 2);
        late.provider = Provider::Opencode;
        late.session_id = session_id;
        late.agent_id = "root:stable".to_string();
        late.event_type = EventType::Activity;
        late.occurred_at = "2026-07-18T12:10:00+03:00".to_string();
        late.payload.started_at = Some("2026-07-18T11:00:00+03:00".to_string());

        let error = store.apply(late).unwrap_err();
        assert!(matches!(error, ApplyError::TerminalState));
    }

    #[test]
    fn newer_opencode_completion_replaces_an_older_turn_result() {
        let mut store = EventStore::load(None);
        let session_id = format!("session:{}", "f".repeat(64));
        let mut older = completed_event(1, true);
        older.provider = Provider::Opencode;
        older.session_id = session_id.clone();
        older.agent_id = "root:stable".to_string();
        store.apply(older).unwrap();

        let mut newer = completed_event(2, true);
        newer.provider = Provider::Opencode;
        newer.session_id = session_id;
        newer.agent_id = "root:stable".to_string();
        newer.sequence = 2;
        newer.occurred_at = "2026-07-19T17:00:00+03:00".to_string();
        newer.payload.started_at = Some("2026-07-19T16:00:00+03:00".to_string());
        newer.payload.result.as_mut().unwrap().summary = "Новый результат".to_string();
        newer.payload.result.as_mut().unwrap().completed_at = newer.occurred_at.clone();
        let snapshot = store.apply(newer).unwrap();

        assert_eq!(snapshot.agents.len(), 1);
        assert_eq!(snapshot.agents[0].phase, AgentPhase::Completed);
        assert_eq!(
            snapshot.agents[0].result.as_deref(),
            Some("Новый результат")
        );
        assert_eq!(
            snapshot.agents[0].started_at.as_deref(),
            Some("2026-07-19T16:00:00+03:00")
        );
    }

    #[test]
    fn completion_inbox_survives_a_new_turn_and_cache_reload_without_card_text() {
        let directory = temp_registry("completion-inbox");
        let cache_path = directory.join("hub-cache.json");
        let digest = "7".repeat(64);
        let mut store = EventStore::load(Some(cache_path.clone()));
        let completed = recent_opencode_completion("completion-sticky", &digest);
        let completed_at = completed.occurred_at.clone();
        store.apply(completed).unwrap();

        let next_at = (DateTime::parse_from_rfc3339(&completed_at).unwrap()
            + chrono::Duration::seconds(1))
        .to_rfc3339();
        let mut started = sample_event("completion-next-turn", 2);
        started.provider = Provider::Opencode;
        started.session_id = format!("session:{digest}");
        started.agent_id = format!("root:{digest}");
        started.event_type = EventType::Started;
        started.occurred_at = next_at.clone();
        started.payload.started_at = Some(next_at);
        store.apply(started).unwrap();

        let inbox = store.completion_inbox(0);
        assert_eq!(inbox.completions.len(), 1);
        assert_eq!(inbox.completions[0].session_id, format!("session:{digest}"));
        let serialized = serde_json::to_value(&inbox.completions[0]).unwrap();
        for forbidden in [
            "task",
            "project",
            "path",
            "result",
            "summary",
            "progress",
            "navigation",
            "change_summary",
        ] {
            assert!(serialized.get(forbidden).is_none(), "{forbidden}");
        }

        drop(store);
        let reloaded = EventStore::load(Some(cache_path));
        assert_eq!(reloaded.completion_inbox(0).completions.len(), 1);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn monitor_reset_clears_cards_but_preserves_relay_completion_and_replay_state() {
        let directory = temp_registry("monitor-reset");
        let cache_path = directory.join("hub-cache.json");
        let digest = "8".repeat(64);
        let mut store = EventStore::load(Some(cache_path.clone()));
        let event = recent_opencode_completion("monitor-reset-completion", &digest);
        store.apply(event).unwrap();
        let cursor_before = store.completion_cursor;

        let snapshot = store.reset_monitor();

        assert!(snapshot.agents.is_empty());
        assert_eq!(store.completion_cursor, cursor_before);
        assert_eq!(store.completion_inbox(0).completions.len(), 1);
        assert!(store.seen_event_ids.contains("monitor-reset-completion"));

        drop(store);
        let reloaded = EventStore::load(Some(cache_path));
        assert!(reloaded.snapshot().agents.is_empty());
        assert_eq!(reloaded.completion_inbox(0).completions.len(), 1);
        assert!(reloaded.seen_event_ids.contains("monitor-reset-completion"));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn exact_relay_pickup_receipt_survives_snapshot_and_reset_does_not_deliver_it() {
        let directory = temp_registry("relay-pickup-receipt");
        let cache_path = directory.join("hub-cache.json");
        let mut store = EventStore::load(Some(cache_path.clone()));
        let mut event = sample_event("relay-pickup", 1);
        event.provider = Provider::Codex;
        event.session_id = format!("session:{}", "a".repeat(64));
        event.agent_id = format!("relay:{}", "a".repeat(64));
        event.event_type = EventType::Discovered;
        event.payload.project.as_mut().unwrap().name = "Relay Return".to_string();
        event.payload.phase = Some(AgentPhase::Completed);
        event.payload.navigation = Some(NavigationPayload {
            kind: "task".to_string(),
            label: "Открыть в Codex".to_string(),
            target: "01a00000-0000-7000-8000-1f159f67708b".to_string(),
        });
        event.payload.coordination = Some(CoordinationPayload {
            state: CoordinationState::DeliveryUncertain,
            transport: CoordinationTransport::DesktopQueue,
        });
        event.payload.return_receipt = Some(ReturnReceiptPayload {
            session_id: "ses_exact_test".to_string(),
            completion_id: format!("completion:{}", "b".repeat(64)),
            phase: "completed".to_string(),
            workspace: directory.to_string_lossy().to_string(),
        });

        let snapshot = store.apply(event.clone()).unwrap();
        assert_eq!(
            snapshot.agents[0].return_receipt,
            event.payload.return_receipt
        );
        assert_eq!(snapshot.agents[0].coordination, event.payload.coordination);
        drop(store);
        let mut reloaded = EventStore::load(Some(cache_path));
        assert_eq!(
            reloaded.snapshot().agents[0].return_receipt,
            event.payload.return_receipt
        );
        assert_eq!(
            reloaded.snapshot().agents[0].coordination,
            event.payload.coordination
        );
        let cache_path = reloaded.cache_path.clone().unwrap();
        drop(reloaded);
        let mut legacy: serde_json::Value =
            serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
        legacy["agents"][0]
            .as_object_mut()
            .unwrap()
            .remove("coordination");
        fs::write(&cache_path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let legacy_loaded = EventStore::load(Some(cache_path.clone()));
        assert_eq!(legacy_loaded.snapshot().agents[0].coordination, None);
        assert_eq!(
            legacy_loaded.snapshot().agents[0].return_receipt,
            event.payload.return_receipt
        );
        let mut old_payload: serde_json::Value = serde_json::to_value(&event).unwrap();
        old_payload["payload"]
            .as_object_mut()
            .unwrap()
            .remove("coordination");
        assert!(serde_json::from_value::<AgentEvent>(old_payload).is_ok());
        let mut reset_loaded = EventStore::load(Some(cache_path));
        assert!(reset_loaded.reset_monitor().agents.is_empty());
        assert!(reset_loaded.seen_event_ids.contains("relay-pickup"));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn return_receipt_is_rejected_on_unrelated_or_waiting_cards() {
        let mut event = sample_event("invalid-relay-pickup", 1);
        event.payload.coordination = Some(CoordinationPayload {
            state: CoordinationState::Working,
            transport: CoordinationTransport::Unknown,
        });
        assert!(matches!(
            event.validate(),
            Err(ApplyError::Invalid("invalid_coordination_identity"))
        ));
        let mut unknown_enum: serde_json::Value = serde_json::to_value(&event).unwrap();
        unknown_enum["payload"]["coordination"]["state"] = "future_state".into();
        assert!(serde_json::from_value::<AgentEvent>(unknown_enum).is_err());
        event.payload.coordination = None;
        event.payload.return_receipt = Some(ReturnReceiptPayload {
            session_id: "ses_exact_test".to_string(),
            completion_id: format!("completion:{}", "b".repeat(64)),
            phase: "completed".to_string(),
            workspace: std::env::temp_dir().to_string_lossy().to_string(),
        });
        assert!(matches!(
            event.validate(),
            Err(ApplyError::Invalid("invalid_return_receipt"))
        ));
        event.provider = Provider::Codex;
        event.payload.project.as_mut().unwrap().name = "Relay Return".to_string();
        event.payload.navigation = Some(NavigationPayload {
            kind: "task".to_string(),
            label: "Открыть в Codex".to_string(),
            target: "01a00000-0000-7000-8000-1f159f67708b".to_string(),
        });
        assert!(matches!(
            event.validate(),
            Err(ApplyError::Invalid("invalid_return_receipt"))
        ));
    }

    #[test]
    fn codex_completion_receipt_is_deterministic_and_survives_cache_reload() {
        let directory = temp_registry("codex-completion-inbox");
        let cache_path = directory.join("hub-cache.json");
        let session_digest = "1".repeat(64);
        let turn_digest = "2".repeat(64);
        let mut store = EventStore::load(Some(cache_path.clone()));
        let first = recent_codex_completion(
            "codex-completion-first-delivery",
            &session_digest,
            &turn_digest,
        );
        let mut duplicate = first.clone();
        duplicate.event_id = "codex-completion-repeat-delivery".to_string();

        store.record_completion(&first);
        store.record_completion(&duplicate);
        assert_eq!(store.completion_inbox(0).completions.len(), 1);
        store.persist();

        drop(store);
        let reloaded = EventStore::load(Some(cache_path));
        let inbox = reloaded.completion_inbox(0);
        assert_eq!(inbox.completions.len(), 1);
        assert_eq!(inbox.completions[0].provider, Provider::Codex);
        assert_eq!(
            inbox.completions[0].session_id,
            format!("session:{session_digest}")
        );
        assert_eq!(inbox.completions[0].agent_id, format!("turn:{turn_digest}"));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn codex_hook_and_rollout_recovery_converge_on_one_receipt() {
        let session_digest = "3".repeat(64);
        let turn_digest = "4".repeat(64);
        let hook = recent_codex_completion("codex-hook-terminal", &session_digest, &turn_digest);
        let candidate = CodexCompletionCandidate {
            session_id: hook.session_id.clone(),
            agent_id: hook.agent_id.clone(),
            phase: AgentPhase::Completed,
            completed_at: hook.occurred_at.clone(),
        };
        let mut store = EventStore::load(None);

        store.record_completion(&hook);
        assert!(!store.record_codex_candidate(candidate));
        assert_eq!(store.completion_inbox(0).completions.len(), 1);
    }

    #[test]
    fn rollout_recovery_retains_exact_completed_turn_receipt() {
        let mut state = RolloutState::default();
        assert!(apply_rollout_record(
            "{\"timestamp\":\"2026-08-10T10:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-42\"}}",
            &mut state,
        ));
        assert!(apply_rollout_record(
            "{\"timestamp\":\"2026-08-10T10:05:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"turn-42\"}}",
            &mut state,
        ));

        assert_eq!(state.completed_turn.as_deref(), Some("turn-42"));
        assert_eq!(state.completed_at.as_deref(), Some("2026-08-10T10:05:00Z"));
        assert_eq!(state.is_working(), Some(false));
    }

    #[test]
    fn completion_inbox_rejects_non_opaque_opencode_identity() {
        let mut store = EventStore::load(None);
        let mut event = recent_opencode_completion("completion-non-opaque", &"a".repeat(64));
        event.session_id = r"C:\private\session".to_string();
        event.agent_id = "root:visible-session".to_string();
        store.apply(event).unwrap();

        assert!(store.completion_inbox(0).completions.is_empty());
    }

    #[test]
    fn completion_inbox_reports_when_the_requested_cursor_was_truncated() {
        let mut store = EventStore::load(None);
        for index in 0..=MAX_COMPLETION_RECORDS {
            let digest = format!("{index:064x}");
            let mut event =
                recent_opencode_completion(&format!("completion-capacity-{index}"), &digest);
            event.payload.result.as_mut().unwrap().unread = false;
            store.apply(event).unwrap();
        }

        let inbox = store.completion_inbox(0);
        assert_eq!(inbox.completions.len(), MAX_COMPLETION_RECORDS);
        assert_eq!(inbox.oldest_cursor, 2);
        assert_eq!(inbox.latest_cursor, (MAX_COMPLETION_RECORDS + 1) as u64);
        assert!(inbox.truncated);
        assert!(!store.completion_inbox(1).truncated);
    }

    #[test]
    fn cached_legacy_opencode_roots_are_migrated_without_manual_deletion() {
        let directory = temp_registry("opencode-cache-migration");
        let cache_path = directory.join("hub-cache.json");
        let digest = "c".repeat(64);
        let session_id = format!("session:{digest}");

        let mut older = EventStore::load(None)
            .apply(sample_event("cache-source", 1))
            .unwrap()
            .agents
            .remove(0);
        older.provider = Provider::Opencode;
        older.session_id = session_id.clone();
        older.agent_id = "turn:legacy-older".to_string();
        older.key = format!("opencode:{session_id}:{}", older.agent_id);
        older.updated_at = "2026-07-17T16:00:00+03:00".to_string();

        let mut newer = older.clone();
        newer.agent_id = "turn:legacy-newer".to_string();
        newer.key = format!("opencode:{session_id}:{}", newer.agent_id);
        newer.current_action = "Новейшее состояние".to_string();
        newer.updated_at = "2026-07-17T16:05:00+03:00".to_string();
        newer.last_sequence = 2;

        let cache = CacheFile {
            revision: 7,
            agents: vec![older, newer],
            seen_event_ids: Vec::new(),
            completion_cursor: 0,
            completions: Vec::new(),
            rollout_checkpoints: HashMap::new(),
        };
        fs::write(&cache_path, serde_json::to_vec_pretty(&cache).unwrap()).unwrap();

        let store = EventStore::load(Some(cache_path));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.agents.len(), 1);
        assert_eq!(snapshot.agents[0].agent_id, format!("root:{digest}"));
        assert_eq!(snapshot.agents[0].current_action, "Новейшее состояние");
        assert_eq!(snapshot.revision, 8);

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn malformed_rollout_checkpoint_is_ignored_without_losing_cache_state() {
        let directory = temp_registry("malformed-rollout-checkpoint");
        let cache_path = directory.join("hub-cache.json");
        let mut cache = CacheFile::default();
        cache.revision = 42;
        cache.rollout_checkpoints.insert(
            "a".repeat(64),
            serde_json::json!({
                "generation": 7,
                "safe_cursor": "not-a-cursor",
                "attention": {"pending": [{"call_id":"x", "index":0, "confirmed":true}]}
            }),
        );
        fs::write(&cache_path, serde_json::to_vec(&cache).unwrap()).unwrap();
        let restored = EventStore::load(Some(cache_path));
        assert_eq!(restored.revision, 42);
        assert!(restored.agents.is_empty());
        assert!(!CODEX_ROLLOUT_CHECKPOINTS
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .contains_key(&"a".repeat(64)));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn redacts_sensitive_markers_before_snapshot() {
        let mut store = EventStore::load(None);
        let mut event = sample_event("event-secret", 1);
        event.payload.current_action = Some("Bearer very-secret-token".to_string());
        let snapshot = store.apply(event).unwrap();
        assert_eq!(
            snapshot.agents[0].current_action,
            "Выполняет действие (детали скрыты)"
        );
    }

    #[test]
    fn evicts_the_oldest_acknowledged_terminal_records_at_capacity() {
        let mut store = EventStore::load(None);
        for index in 0..105 {
            store.apply(completed_event(index, false)).unwrap();
        }

        let snapshot = store.snapshot();
        let retained_ids: HashSet<_> = snapshot
            .agents
            .iter()
            .map(|agent| agent.agent_id.as_str())
            .collect();
        assert_eq!(snapshot.agents.len(), MAX_RETAINED_AGENTS);
        assert_eq!(snapshot.overflow, 0);
        assert!(!retained_ids.contains("completed-000"));
        assert!(!retained_ids.contains("completed-004"));
        assert!(retained_ids.contains("completed-005"));
        assert!(retained_ids.contains("completed-104"));
    }

    #[test]
    fn protected_records_can_exceed_the_soft_capacity() {
        let mut store = EventStore::load(None);
        for index in 0..=MAX_RETAINED_AGENTS {
            let mut event = sample_event(&format!("event-active-{index}"), 1);
            event.agent_id = format!("active-{index:03}");
            store.apply(event).unwrap();
        }

        let snapshot = store.snapshot();
        assert_eq!(snapshot.agents.len(), MAX_RETAINED_AGENTS + 1);
        assert_eq!(snapshot.overflow, 1);
    }

    #[test]
    fn acknowledgement_is_returned_in_the_next_snapshot() {
        let mut store = EventStore::load(None);
        let created = store.apply(completed_event(0, true)).unwrap();
        let key = created.agents[0].key.clone();

        let acknowledged = store.acknowledge(&key).unwrap();

        assert!(!acknowledged.agents[0].unread);
        assert_eq!(acknowledged.revision, 2);
    }

    #[test]
    fn imports_fresh_cross_project_registry_event() {
        let registry = temp_registry("import");
        let mut event = sample_event("registry-event", 7);
        event.provider = Provider::Codex;
        event.session_id = "session-hash".to_string();
        event.agent_id = "agent-hash".to_string();
        event.occurred_at = Utc::now().to_rfc3339();
        event.payload.project = Some(ProjectPayload {
            id: "project-hash".to_string(),
            name: "Другой проект".to_string(),
            path: None,
        });
        fs::write(
            registry.join("agent-hash.json"),
            serde_json::to_vec(&event).unwrap(),
        )
        .unwrap();
        let store = SharedStore(Arc::new(Mutex::new(EventStore::load(None))));

        let snapshot = import_registry(&registry, &store, Utc::now()).unwrap();

        assert_eq!(snapshot.agents.len(), 1);
        assert_eq!(snapshot.agents[0].project, "Другой проект");
        assert_eq!(snapshot.agents[0].agent_id, "agent-hash");
        fs::remove_dir_all(registry).unwrap();
    }

    #[test]
    fn import_registry_coalesces_persistence_and_keeps_completion_once() {
        let directory = temp_registry("batch-persistence");
        let registry = directory.join("registry");
        fs::create_dir_all(&registry).unwrap();
        let cache_path = directory.join("hub-cache.json");
        let mut baseline = sample_event("batch-replay", 1);
        baseline.occurred_at = Utc::now().to_rfc3339();
        let store = SharedStore(Arc::new(Mutex::new(EventStore::load(Some(
            cache_path.clone(),
        )))));
        store.0.lock().unwrap().apply(baseline.clone()).unwrap();
        store.0.lock().unwrap().persist_write_count = 0;

        let terminal = recent_opencode_completion("batch-terminal", &"9".repeat(64));
        let mut progress = sample_event("batch-progress", 2);
        progress.occurred_at = Utc::now().to_rfc3339();
        for (name, event) in [
            ("replay.json", baseline),
            ("terminal.json", terminal),
            ("progress.json", progress),
        ] {
            fs::write(registry.join(name), serde_json::to_vec(&event).unwrap()).unwrap();
        }

        let imported = import_registry(&registry, &store, Utc::now()).unwrap();
        {
            let guarded = store.0.lock().unwrap();
            assert_eq!(guarded.persist_write_count, 1);
            assert_eq!(guarded.completion_cursor, 1);
            assert_eq!(guarded.completion_inbox(0).completions.len(), 1);
        }

        let reloaded = EventStore::load(Some(cache_path.clone()));
        assert_eq!(
            serde_json::to_value(imported).unwrap(),
            serde_json::to_value(reloaded.snapshot()).unwrap()
        );
        assert_eq!(reloaded.completion_inbox(0).completions.len(), 1);

        assert!(import_registry(&registry, &store, Utc::now()).is_none());
        let guarded = store.0.lock().unwrap();
        assert_eq!(guarded.persist_write_count, 1);
        assert_eq!(guarded.completion_cursor, 1);
        assert_eq!(guarded.completion_inbox(0).completions.len(), 1);
        drop(guarded);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn standalone_apply_and_ack_persist_immediately() {
        let directory = temp_registry("standalone-persistence");
        let cache_path = directory.join("hub-cache.json");
        let mut store = EventStore::load(Some(cache_path.clone()));
        assert_eq!(store.persist_write_count, 0);

        let snapshot = store.apply(sample_event("standalone-persist", 1)).unwrap();
        assert_eq!(store.persist_write_count, 1);
        assert!(cache_path.exists());

        store.acknowledge(&snapshot.agents[0].key).unwrap();
        assert_eq!(store.persist_write_count, 2);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn expires_stale_active_registry_event_and_cached_agent() {
        let registry = temp_registry("expire");
        let mut event = sample_event("stale-registry-event", 1);
        event.occurred_at =
            (Utc::now() - chrono::Duration::hours(ACTIVE_REGISTRY_TTL_HOURS + 1)).to_rfc3339();
        let registry_file = registry.join("stale-agent.json");
        fs::write(&registry_file, serde_json::to_vec(&event).unwrap()).unwrap();
        let mut cached_store = EventStore::load(None);
        cached_store.apply(event).unwrap();
        let store = SharedStore(Arc::new(Mutex::new(cached_store)));

        let snapshot = import_registry(&registry, &store, Utc::now()).unwrap();

        assert!(snapshot.agents.is_empty());
        assert!(!registry_file.exists());
        fs::remove_dir_all(registry).unwrap();
    }

    fn discovery_database(path: &Path) -> Connection {
        let connection = Connection::open(path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE threads (
                    id TEXT PRIMARY KEY,
                    cwd TEXT NOT NULL,
                    rollout_path TEXT NOT NULL DEFAULT '',
                    thread_source TEXT,
                    source TEXT,
                    updated_at INTEGER NOT NULL,
                    updated_at_ms INTEGER,
                    archived INTEGER NOT NULL DEFAULT 0,
                    agent_nickname TEXT
                );
                CREATE TABLE thread_spawn_edges (
                    parent_thread_id TEXT NOT NULL,
                    child_thread_id TEXT PRIMARY KEY,
                    status TEXT NOT NULL
                );",
            )
            .unwrap();
        connection
    }

    fn collect_codex_root_rows(
        connection: &Connection,
        sql: &str,
        cutoff_ms: i64,
    ) -> Result<Vec<(String, String, String, i64)>, rusqlite::Error> {
        let mut statement = connection.prepare(sql)?;
        let rows = statement.query_map(rusqlite::params![cutoff_ms], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        rows.collect()
    }

    #[test]
    fn indexed_codex_roots_preserve_legacy_projection_order_and_cutoff_edges() {
        let directory = temp_registry("codex-roots-indexed-boundaries");
        let database = directory.join("state_5.sqlite");
        let connection = discovery_database(&database);
        connection
            .execute_batch(
                "CREATE INDEX idx_threads_updated_at_ms ON threads(updated_at_ms DESC, id DESC);
                 CREATE INDEX idx_threads_archived ON threads(archived);",
            )
            .unwrap();
        let rows = [
            ("rowid-first-ms", 1, Some(100_501), 0),
            ("rowid-second-seconds", 101, None, 0),
            ("rowid-third-boundary", 1, Some(100_500), 0),
            ("millisecond-below", 1, Some(100_499), 0),
            ("second-below", 100, None, 0),
            ("archived-root", 1, Some(100_700), 1),
            ("child-root", 1, Some(100_800), 0),
            ("negative-ms-boundary", -1000, Some(-999_500), 0),
            ("negative-ms-below", -1000, Some(-999_501), 0),
            ("negative-second-after", -999, None, 0),
            ("negative-second-before", -1000, None, 0),
        ];
        for (id, updated_at, updated_at_ms, archived) in rows {
            connection
                .execute(
                    "INSERT INTO threads (id,cwd,updated_at,updated_at_ms,archived) \
                     VALUES (?1,'C:\\Projects\\PetCrew',?2,?3,?4)",
                    rusqlite::params![id, updated_at, updated_at_ms, archived],
                )
                .unwrap();
        }
        connection
            .execute(
                "INSERT INTO threads (id,cwd,updated_at,updated_at_ms,archived,thread_source,source) \
                 VALUES ('guardian-root','C:\\Projects\\PetCrew',101,100_600,0,'subagent', \
                         '{\"subagent\":{\"other\":\"guardian\"}}')",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO thread_spawn_edges (parent_thread_id,child_thread_id,status) \
                 VALUES ('parent','child-root','closed')",
                [],
            )
            .unwrap();

        let (candidate_rows, used_indexed_query) = {
            let (mut statement, used_indexed_query) =
                prepare_codex_recent_roots(&connection).unwrap();
            let rows = statement
                .query_map(rusqlite::params![100_500_i64], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })
                .unwrap()
                .collect::<Result<Vec<(String, String, String, i64)>, _>>()
                .unwrap();
            (rows, used_indexed_query)
        };
        let legacy_rows =
            collect_codex_root_rows(&connection, CODEX_RECENT_ROOTS_LEGACY_SQL, 100_500).unwrap();
        assert!(used_indexed_query, "fixture must exercise indexed CTE path");
        assert_eq!(candidate_rows, legacy_rows);
        let mut plan_statement = connection
            .prepare(&("EXPLAIN QUERY PLAN ".to_owned() + CODEX_RECENT_ROOTS_INDEXED_SQL))
            .unwrap();
        let plan = plan_statement
            .query_map(rusqlite::params![100_500_i64], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(plan
            .iter()
            .any(|detail| detail.contains("idx_threads_updated_at_ms")));
        drop(plan_statement);
        assert_eq!(
            candidate_rows
                .iter()
                .map(|row| row.0.as_str())
                .collect::<Vec<_>>(),
            [
                "rowid-first-ms",
                "rowid-second-seconds",
                "rowid-third-boundary",
                "guardian-root"
            ]
        );

        let (negative_rows, used_indexed_query) = {
            let (mut statement, used_indexed_query) =
                prepare_codex_recent_roots(&connection).unwrap();
            let rows = statement
                .query_map(rusqlite::params![-999_500_i64], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })
                .unwrap()
                .collect::<Result<Vec<(String, String, String, i64)>, _>>()
                .unwrap();
            (rows, used_indexed_query)
        };
        let negative_legacy =
            collect_codex_root_rows(&connection, CODEX_RECENT_ROOTS_LEGACY_SQL, -999_500).unwrap();
        assert!(used_indexed_query);
        assert_eq!(negative_rows, negative_legacy);
        let negative_ids = negative_rows
            .iter()
            .map(|row| row.0.as_str())
            .collect::<Vec<_>>();
        assert!(negative_ids.contains(&"negative-ms-boundary"));
        assert!(negative_ids.contains(&"negative-second-after"));
        assert!(!negative_ids.contains(&"negative-ms-below"));
        assert!(!negative_ids.contains(&"negative-second-before"));
        assert!(!negative_ids.contains(&"archived-root"));
        assert!(!negative_ids.contains(&"child-root"));

        let index = directory.join("session_index.jsonl");
        drop(connection);
        let now = DateTime::<Utc>::from_timestamp(101, 0).unwrap();
        let scan = discover_codex_tasks(&database, &index, now).unwrap();
        let event_ids = scan
            .events
            .iter()
            .filter_map(|event| event.session_id.strip_prefix("session:"))
            .map(str::to_owned)
            .collect::<HashSet<_>>();
        let expected_ids = [
            "rowid-first-ms",
            "rowid-second-seconds",
            "rowid-third-boundary",
            "millisecond-below",
            "second-below",
        ]
        .into_iter()
        .map(opaque_digest)
        .collect::<HashSet<_>>();
        assert_eq!(event_ids, expected_ids);
        assert!(scan
            .excluded_keys
            .contains(&recover_codex_root_key("guardian-root")));

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn indexed_codex_roots_fall_back_when_timestamp_index_or_rowid_is_unavailable() {
        let without_index = Connection::open_in_memory().unwrap();
        without_index
            .execute_batch(
                "CREATE TABLE threads (
                    id TEXT PRIMARY KEY, cwd TEXT NOT NULL, rollout_path TEXT NOT NULL DEFAULT '',
                    updated_at INTEGER NOT NULL, updated_at_ms INTEGER, archived INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE TABLE thread_spawn_edges (child_thread_id TEXT PRIMARY KEY);",
            )
            .unwrap();
        let (_, used_indexed_query) = prepare_codex_recent_roots(&without_index).unwrap();
        assert!(!used_indexed_query);

        let without_rowid = Connection::open_in_memory().unwrap();
        without_rowid
            .execute_batch(
                "CREATE TABLE threads (
                    id TEXT PRIMARY KEY, cwd TEXT NOT NULL, rollout_path TEXT NOT NULL DEFAULT '',
                    updated_at INTEGER NOT NULL, updated_at_ms INTEGER, archived INTEGER NOT NULL DEFAULT 0
                 ) WITHOUT ROWID;
                 CREATE INDEX idx_threads_updated_at_ms ON threads(updated_at_ms DESC, id DESC);
                 CREATE TABLE thread_spawn_edges (child_thread_id TEXT PRIMARY KEY);",
            )
            .unwrap();
        let (_, used_indexed_query) = prepare_codex_recent_roots(&without_rowid).unwrap();
        assert!(!used_indexed_query);
    }

    fn collect_codex_child_rows(
        connection: &Connection,
        sql: &str,
        cutoff_ms: i64,
    ) -> Result<Vec<(String, String, String, Option<String>, String, i64)>, rusqlite::Error> {
        let mut statement = connection.prepare(sql)?;
        let rows = statement.query_map(rusqlite::params![cutoff_ms], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?;
        rows.collect()
    }

    #[test]
    fn indexed_codex_open_children_preserve_rows_order_and_time_edges() {
        let connection = discovery_database(Path::new(":memory:"));
        connection
            .execute_batch(
                "CREATE INDEX idx_threads_updated_at_ms ON threads(updated_at_ms DESC, id DESC);
             CREATE INDEX idx_threads_archived ON threads(archived);",
            )
            .unwrap();
        // Deliberately insert in an order different from timestamp and id order.
        for (id, updated_at, updated_at_ms, archived) in [
            ("child-z", 1, Some(100_500), 0),
            ("child-a", 101, None, 0),
            ("child-boundary", 1, Some(100_500), 0),
            ("child-old-ms", 1, Some(100_499), 0),
            ("child-old-seconds", 100, None, 0),
            ("child-archived", 1, Some(100_700), 1),
            ("child-closed", 1, Some(100_800), 0),
        ] {
            connection
                .execute(
                    "INSERT INTO threads(id,cwd,updated_at,updated_at_ms,archived,rollout_path) \
                 VALUES(?1,'cwd',?2,?3,?4,?1)",
                    rusqlite::params![id, updated_at, updated_at_ms, archived],
                )
                .unwrap();
        }
        connection
            .execute_batch(
                "INSERT INTO thread_spawn_edges VALUES('p-z','child-z','open');
             INSERT INTO thread_spawn_edges VALUES('p-a','child-a','open');
             INSERT INTO thread_spawn_edges VALUES('p-boundary','child-boundary','open');
             INSERT INTO thread_spawn_edges VALUES('p-old-ms','child-old-ms','open');
             INSERT INTO thread_spawn_edges VALUES('p-old-seconds','child-old-seconds','open');
             INSERT INTO thread_spawn_edges VALUES('p-archived','child-archived','open');
             INSERT INTO thread_spawn_edges VALUES('p-closed','child-closed','closed');",
            )
            .unwrap();

        let (candidate, used_indexed_query) = prepare_codex_open_children(&connection).unwrap();
        drop(candidate);
        assert!(used_indexed_query);
        let indexed =
            collect_codex_child_rows(&connection, CODEX_OPEN_CHILDREN_INDEXED_SQL, 100_500)
                .unwrap();
        let legacy =
            collect_codex_child_rows(&connection, CODEX_OPEN_CHILDREN_LEGACY_SQL, 100_500).unwrap();
        assert_eq!(
            indexed, legacy,
            "candidate must preserve legacy row order for production-like schema"
        );
        let mut indexed_multiset = indexed.clone();
        let mut legacy_multiset = legacy.clone();
        indexed_multiset.sort();
        legacy_multiset.sort();
        assert_eq!(indexed_multiset, legacy_multiset);
        assert_eq!(
            indexed.iter().map(|row| row.1.as_str()).collect::<Vec<_>>(),
            ["child-z", "child-a", "child-boundary"]
        );
        assert!(indexed.iter().any(|row| row.1 == "child-boundary"));
        assert!(!indexed.iter().any(|row| row.1 == "child-old-ms"
            || row.1 == "child-old-seconds"
            || row.1 == "child-archived"
            || row.1 == "child-closed"));
        let plan = connection
            .prepare(&("EXPLAIN QUERY PLAN ".to_owned() + CODEX_OPEN_CHILDREN_INDEXED_SQL))
            .unwrap()
            .query_map(rusqlite::params![100_500_i64], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(plan
            .iter()
            .any(|detail| detail.contains("idx_threads_updated_at_ms")));
        assert!(plan
            .iter()
            .any(|detail| detail.contains("sqlite_autoindex_threads_1")));
    }

    #[test]
    fn indexed_codex_open_children_preserve_completion_order_at_inbox_capacity() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(
            "CREATE TABLE threads(id TEXT PRIMARY KEY,cwd TEXT,rollout_path TEXT,thread_source TEXT,source TEXT,updated_at INTEGER NOT NULL,updated_at_ms INTEGER,archived INTEGER,agent_nickname TEXT);
             CREATE INDEX idx_threads_updated_at_ms ON threads(updated_at_ms DESC,id DESC);
             CREATE INDEX idx_threads_archived ON threads(archived);
             CREATE TABLE thread_spawn_edges(parent_thread_id TEXT,child_thread_id TEXT PRIMARY KEY,status TEXT);",
        ).unwrap();
        for index in 0..5_000 {
            let id = format!("archived-filler-{index:05}");
            connection.execute(
                "INSERT INTO threads(id,cwd,rollout_path,updated_at,updated_at_ms,archived) VALUES(?1,'cwd',?1,1,100501,1)",
                [&id],
            ).unwrap();
        }
        // Reverse insertion makes the natural rowid order visibly different from ID/time order.
        for index in (0..520).rev() {
            let child = format!("child-{index:04}");
            connection.execute(
                "INSERT INTO threads(id,cwd,rollout_path,updated_at,updated_at_ms,archived) VALUES(?1,'cwd',?1,1,100501,0)",
                [&child],
            ).unwrap();
            connection
                .execute(
                    "INSERT INTO thread_spawn_edges VALUES(?1,?2,'open')",
                    rusqlite::params![format!("parent-{index:04}"), child],
                )
                .unwrap();
        }
        connection.execute(
            "INSERT INTO threads(id,cwd,rollout_path,updated_at,updated_at_ms,archived) VALUES('null-archive','cwd','null-archive',1,100501,NULL)",
            [],
        ).unwrap();
        connection.execute(
            "INSERT INTO thread_spawn_edges VALUES('null-archive-parent','null-archive','open')",
            [],
        ).unwrap();

        let (statement, used_indexed_query) = prepare_codex_open_children(&connection).unwrap();
        drop(statement);
        assert!(used_indexed_query);
        let indexed =
            collect_codex_child_rows(&connection, CODEX_OPEN_CHILDREN_INDEXED_SQL, 100_500)
                .unwrap();
        let legacy =
            collect_codex_child_rows(&connection, CODEX_OPEN_CHILDREN_LEGACY_SQL, 100_500).unwrap();
        assert_eq!(
            indexed, legacy,
            "ordered completion feed must match the legacy scan"
        );
        assert_eq!(indexed.len(), 520);
        assert!(!indexed.iter().any(|row| row.1 == "null-archive"));

        let completed_at = Utc::now().to_rfc3339();
        let candidates = |rows: &[(String, String, String, Option<String>, String, i64)]| {
            rows.iter()
                .map(|row| CodexCompletionCandidate {
                    session_id: format!("session:{}", opaque_digest(&row.1)),
                    agent_id: format!("turn:{}", opaque_digest(&row.0)),
                    phase: AgentPhase::Completed,
                    completed_at: completed_at.clone(),
                })
                .collect::<Vec<_>>()
        };
        let mut indexed_store = EventStore::load(None);
        let mut legacy_store = EventStore::load(None);
        for candidate in candidates(&indexed) {
            indexed_store.record_codex_candidate(candidate);
        }
        for candidate in candidates(&legacy) {
            legacy_store.record_codex_candidate(candidate);
        }
        let indexed_inbox = indexed_store.completion_inbox(0);
        let legacy_inbox = legacy_store.completion_inbox(0);
        assert_eq!(
            indexed_inbox.protocol_version,
            legacy_inbox.protocol_version
        );
        assert_eq!(indexed_inbox.oldest_cursor, legacy_inbox.oldest_cursor);
        assert_eq!(indexed_inbox.latest_cursor, legacy_inbox.latest_cursor);
        assert_eq!(indexed_inbox.truncated, legacy_inbox.truncated);
        assert_eq!(indexed_inbox.completions, legacy_inbox.completions);
        assert_eq!(indexed_inbox.completions.len(), MAX_COMPLETION_RECORDS);
        assert_eq!(indexed_inbox.oldest_cursor, 9);
        assert_eq!(indexed_inbox.latest_cursor, 520);
        assert!(indexed_inbox.truncated);
        assert_eq!(
            indexed_inbox.completions.first().unwrap().session_id,
            format!("session:{}", opaque_digest("child-0511"))
        );
        assert_eq!(
            indexed_inbox.completions.last().unwrap().session_id,
            format!("session:{}", opaque_digest("child-0000"))
        );
    }

    #[test]
    fn indexed_codex_open_children_fall_back_on_incompatible_schema() {
        let without_index = discovery_database(Path::new(":memory:"));
        let (_, used_indexed_query) = prepare_codex_open_children(&without_index).unwrap();
        assert!(!used_indexed_query);
        without_index.execute_batch(
            "INSERT INTO threads(id,cwd,updated_at,updated_at_ms,archived,rollout_path) VALUES('fallback-child','cwd',101,100500,0,'rollout');
             INSERT INTO thread_spawn_edges VALUES('fallback-parent','fallback-child','open');",
        ).unwrap();
        let fallback =
            collect_codex_child_rows(&without_index, CODEX_OPEN_CHILDREN_LEGACY_SQL, 100_500)
                .unwrap();
        assert_eq!(
            fallback
                .iter()
                .map(|row| row.1.as_str())
                .collect::<Vec<_>>(),
            ["fallback-child"]
        );

        let missing_archive_index = Connection::open_in_memory().unwrap();
        missing_archive_index.execute_batch(
            "CREATE TABLE threads(id TEXT PRIMARY KEY,cwd TEXT,updated_at INTEGER,updated_at_ms INTEGER,archived INTEGER,rollout_path TEXT,agent_nickname TEXT);
             CREATE INDEX idx_threads_updated_at_ms ON threads(updated_at_ms DESC,id DESC);
             CREATE TABLE thread_spawn_edges(parent_thread_id TEXT,child_thread_id TEXT,status TEXT);",
        ).unwrap();
        let (_, used_indexed_query) = prepare_codex_open_children(&missing_archive_index).unwrap();
        assert!(!used_indexed_query);

        let shadowed = Connection::open_in_memory().unwrap();
        shadowed.execute_batch(
            "CREATE TABLE threads(id TEXT PRIMARY KEY, rowid TEXT, cwd TEXT, updated_at INTEGER, updated_at_ms INTEGER, archived INTEGER, rollout_path TEXT, agent_nickname TEXT);
             CREATE INDEX idx_threads_updated_at_ms ON threads(updated_at_ms DESC,id DESC);
             CREATE TABLE thread_spawn_edges(parent_thread_id TEXT,child_thread_id TEXT,status TEXT);",
        ).unwrap();
        let (_, used_indexed_query) = prepare_codex_open_children(&shadowed).unwrap();
        assert!(!used_indexed_query);

        let without_rowid = Connection::open_in_memory().unwrap();
        without_rowid.execute_batch(
            "CREATE TABLE threads(id TEXT PRIMARY KEY,cwd TEXT,updated_at INTEGER,updated_at_ms INTEGER,archived INTEGER,rollout_path TEXT,agent_nickname TEXT) WITHOUT ROWID;
             CREATE INDEX idx_threads_updated_at_ms ON threads(updated_at_ms DESC,id DESC);
             CREATE TABLE thread_spawn_edges(parent_thread_id TEXT,child_thread_id TEXT,status TEXT);",
        ).unwrap();
        let (_, used_indexed_query) = prepare_codex_open_children(&without_rowid).unwrap();
        assert!(!used_indexed_query);

        let view = Connection::open_in_memory().unwrap();
        view.execute_batch(
            "CREATE TABLE thread_data(id TEXT PRIMARY KEY,cwd TEXT,updated_at INTEGER,updated_at_ms INTEGER,archived INTEGER,rollout_path TEXT,agent_nickname TEXT);
             CREATE VIEW threads AS SELECT * FROM thread_data;
             CREATE TABLE thread_spawn_edges(parent_thread_id TEXT,child_thread_id TEXT,status TEXT);",
        ).unwrap();
        let (_, used_indexed_query) = prepare_codex_open_children(&view).unwrap();
        assert!(!used_indexed_query);

        let non_unique_id = Connection::open_in_memory().unwrap();
        non_unique_id.execute_batch(
            "CREATE TABLE threads(id TEXT,cwd TEXT,updated_at INTEGER,updated_at_ms INTEGER,archived INTEGER,rollout_path TEXT,agent_nickname TEXT);
             CREATE INDEX idx_threads_updated_at_ms ON threads(updated_at_ms DESC,id DESC);
             CREATE TABLE thread_spawn_edges(parent_thread_id TEXT,child_thread_id TEXT,status TEXT);",
        ).unwrap();
        let (_, used_indexed_query) = prepare_codex_open_children(&non_unique_id).unwrap();
        assert!(!used_indexed_query);

        let composite_pk = Connection::open_in_memory().unwrap();
        composite_pk.execute_batch(
            "CREATE TABLE threads(id TEXT,other TEXT,cwd TEXT,updated_at INTEGER,updated_at_ms INTEGER,archived INTEGER,rollout_path TEXT,agent_nickname TEXT,PRIMARY KEY(id,other));
             CREATE INDEX idx_threads_updated_at_ms ON threads(updated_at_ms DESC,id DESC);
             CREATE INDEX idx_threads_archived ON threads(archived);
             CREATE TABLE thread_spawn_edges(parent_thread_id TEXT,child_thread_id TEXT,status TEXT);",
        ).unwrap();
        let (_, used_indexed_query) = prepare_codex_open_children(&composite_pk).unwrap();
        assert!(!used_indexed_query);

        let nullable_primary_key = Connection::open_in_memory().unwrap();
        nullable_primary_key.execute_batch(
            "CREATE TABLE threads(id TEXT PRIMARY KEY,cwd TEXT,updated_at INTEGER,updated_at_ms INTEGER,archived INTEGER,rollout_path TEXT,agent_nickname TEXT);
             CREATE INDEX idx_threads_updated_at_ms ON threads(updated_at_ms DESC,id DESC);
             CREATE INDEX idx_threads_archived ON threads(archived);
             CREATE TABLE thread_spawn_edges(parent_thread_id TEXT,child_thread_id TEXT,status TEXT);
             INSERT INTO threads(id,cwd,updated_at,updated_at_ms,archived,rollout_path) VALUES(NULL,'cwd',1,100500,0,'r');",
        ).unwrap();
        let (_, used_indexed_query) = prepare_codex_open_children(&nullable_primary_key).unwrap();
        assert!(!used_indexed_query);

        let custom_archive_order = Connection::open_in_memory().unwrap();
        custom_archive_order.execute_batch(
            "CREATE TABLE threads(id TEXT PRIMARY KEY,cwd TEXT,updated_at INTEGER,updated_at_ms INTEGER,archived INTEGER,rollout_path TEXT,agent_nickname TEXT);
             CREATE INDEX idx_threads_updated_at_ms ON threads(updated_at_ms DESC,id DESC);
             CREATE INDEX idx_threads_archived ON threads(archived DESC);
             CREATE TABLE thread_spawn_edges(parent_thread_id TEXT,child_thread_id TEXT,status TEXT);",
        ).unwrap();
        let (_, used_indexed_query) = prepare_codex_open_children(&custom_archive_order).unwrap();
        assert!(!used_indexed_query);

        let reversed = discovery_database(Path::new(":memory:"));
        reversed
            .execute_batch(
                "CREATE INDEX idx_threads_updated_at_ms ON threads(updated_at_ms DESC,id DESC);
             CREATE INDEX idx_threads_archived ON threads(archived);
             PRAGMA reverse_unordered_selects=ON;",
            )
            .unwrap();
        let (_, used_indexed_query) = prepare_codex_open_children(&reversed).unwrap();
        assert!(!used_indexed_query);
    }

    #[test]
    fn indexed_codex_open_children_fall_back_when_edge_rows_can_duplicate() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(
            "CREATE TABLE threads(id TEXT PRIMARY KEY,cwd TEXT,updated_at INTEGER,updated_at_ms INTEGER,archived INTEGER,rollout_path TEXT,agent_nickname TEXT);
             CREATE INDEX idx_threads_updated_at_ms ON threads(updated_at_ms DESC,id DESC);
             CREATE INDEX idx_threads_archived ON threads(archived);
             CREATE TABLE thread_spawn_edges(parent_thread_id TEXT,child_thread_id TEXT,status TEXT);
             INSERT INTO threads VALUES('child','cwd',101,100501,0,'rollout',NULL);
             INSERT INTO thread_spawn_edges VALUES('parent-a','child','open');
             INSERT INTO thread_spawn_edges VALUES('parent-b','child','open');",
        ).unwrap();
        let (statement, used_indexed_query) = prepare_codex_open_children(&connection).unwrap();
        drop(statement);
        assert!(!used_indexed_query);
        let rows =
            collect_codex_child_rows(&connection, CODEX_OPEN_CHILDREN_LEGACY_SQL, 100_500).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.1 == "child"));
    }

    #[test]
    fn historical_completed_child_turn_resolves_parent_session_waiting_card() {
        let directory = temp_registry("codex-historical-waiting-child");
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let history = directory.join("thread_history_1.sqlite");
        let parent_id = "parent-thread";
        let child_id = "child-thread";
        let turn_id = "child-turn";
        let requested_at = "2026-10-12T19:59:00Z";
        let completed_at = "2026-10-12T20:00:00Z";
        let connection = discovery_database(&database);
        let now = Utc::now();
        let sessions_root = directory.join("sessions");
        fs::create_dir_all(&sessions_root).unwrap();
        let child_rollout = sessions_root.join("child-rollout.jsonl");
        fs::write(
            &child_rollout,
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{child_id}\",\"rollout_id\":\"projected-child\"}}}}\n"
            ),
        )
        .unwrap();
        connection
            .execute(
                "INSERT INTO threads (id, cwd, updated_at, updated_at_ms, archived) \
                 VALUES (?1, ?2, ?3, ?4, 0)",
                rusqlite::params![
                    parent_id,
                    r"C:\Projects\PetCrew",
                    now.timestamp(),
                    now.timestamp_millis()
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO thread_spawn_edges \
                 (parent_thread_id, child_thread_id, status) VALUES (?1, ?2, 'closed')",
                rusqlite::params![parent_id, child_id],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO threads \
                 (id, cwd, rollout_path, updated_at, updated_at_ms, archived) \
                 VALUES (?1, ?2, ?3, ?4, ?5, 0)",
                rusqlite::params![
                    child_id,
                    r"C:\Projects\PetCrew",
                    child_rollout.to_string_lossy(),
                    now.timestamp(),
                    now.timestamp_millis()
                ],
            )
            .unwrap();
        let history_connection = Connection::open(&history).unwrap();
        history_connection
            .execute_batch(
                "CREATE TABLE thread_turns (
                    thread_id TEXT NOT NULL,
                    turn_id TEXT NOT NULL,
                    rollout_ordinal INTEGER NOT NULL,
                    status TEXT NOT NULL,
                    completed_at INTEGER
                );",
            )
            .unwrap();
        history_connection
            .execute(
                "INSERT INTO thread_turns \
                 (thread_id, turn_id, rollout_ordinal, status, completed_at) \
                 VALUES (?1, ?2, 1, 'completed', ?3)",
                rusqlite::params![
                    "projected-child",
                    turn_id,
                    DateTime::parse_from_rfc3339(completed_at)
                        .unwrap()
                        .timestamp()
                ],
            )
            .unwrap();
        drop(history_connection);

        let mut request = sample_event("historical-waiting-request", 1);
        request.occurred_at = requested_at.to_string();
        request.provider = Provider::Codex;
        request.session_id = format!("session:{}", opaque_digest(parent_id));
        request.agent_id = format!("turn:{}", opaque_digest(turn_id));
        request.event_type = EventType::AttentionRequested;
        request.payload.phase = Some(AgentPhase::WaitingApproval);
        request.payload.attention = Some(AttentionPayload {
            kind: AttentionKind::Approval,
            summary: "Ждёт подтверждения".to_string(),
            requested_at: requested_at.to_string(),
        });
        request.payload.navigation = Some(NavigationPayload {
            kind: "task".to_string(),
            label: "Открыть в Codex".to_string(),
            target: parent_id.to_string(),
        });
        let cache_path = directory.join("hub-cache.json");
        let mut initial_store = EventStore::load(Some(cache_path));
        let before_import = initial_store.apply(request).unwrap();
        assert_eq!(before_import.agents[0].phase, AgentPhase::WaitingApproval);
        let store = SharedStore(Arc::new(Mutex::new(initial_store)));

        let snapshot = import_codex_tasks(&database, &index, &store, now).unwrap();
        let waiting = snapshot
            .agents
            .iter()
            .find(|agent| agent.agent_id == format!("turn:{}", opaque_digest(turn_id)))
            .unwrap();

        assert_eq!(waiting.phase, AgentPhase::Completed);
        assert_eq!(waiting.updated_at, completed_at);
        assert_eq!(waiting.current_action, "Завершил ход в Codex");
        assert_eq!(waiting.result.as_deref(), Some("Ход Codex завершён"));
        assert!(waiting.unread);
        drop(connection);
        fs::remove_dir_all(directory).unwrap();
    }

    fn codex_waiting_event(
        event_id: &str,
        sequence: u64,
        owner_id: &str,
        turn_id: &str,
        updated_at: &str,
    ) -> AgentEvent {
        let mut event = sample_event(event_id, sequence);
        event.occurred_at = updated_at.to_string();
        event.provider = Provider::Codex;
        event.session_id = format!("session:{}", opaque_digest(owner_id));
        event.agent_id = format!("turn:{}", opaque_digest(turn_id));
        event.event_type = EventType::AttentionRequested;
        event.payload.phase = Some(AgentPhase::WaitingApproval);
        event.payload.attention = Some(AttentionPayload {
            kind: AttentionKind::Approval,
            summary: "Ждёт подтверждения".to_string(),
            requested_at: updated_at.to_string(),
        });
        event.payload.navigation = Some(NavigationPayload {
            kind: "task".to_string(),
            label: "Открыть в Codex".to_string(),
            target: owner_id.to_string(),
        });
        event
    }

    #[test]
    fn historical_reconciliation_is_scoped_idempotent_and_preserves_uncertain_cards() {
        let directory = temp_registry("codex-historical-waiting-boundaries");
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let history = directory.join("thread_history_1.sqlite");
        let cache_path = directory.join("hub-cache.json");
        let parent_id = "parent-thread";
        let child_id = "child-thread";
        let unrelated_id = "unrelated-thread";
        let connection = discovery_database(&database);
        let now = Utc::now();
        let history_at = |minutes: i64| (now + chrono::Duration::minutes(minutes)).to_rfc3339();
        let t0 = history_at(0);
        let t_minus_1 = history_at(-1);
        let t_plus_1 = history_at(1);
        for id in [parent_id, unrelated_id] {
            connection
                .execute(
                    "INSERT INTO threads (id, cwd, updated_at, updated_at_ms, archived) \
                     VALUES (?1, ?2, ?3, ?4, 0)",
                    rusqlite::params![
                        id,
                        r"C:\Projects\PetCrew",
                        now.timestamp(),
                        now.timestamp_millis()
                    ],
                )
                .unwrap();
        }
        connection
            .execute(
                "INSERT INTO threads (id, cwd, updated_at, updated_at_ms, archived) \
                 VALUES (?1, ?2, ?3, ?4, 0)",
                rusqlite::params![
                    child_id,
                    r"C:\Projects\PetCrew",
                    now.timestamp(),
                    now.timestamp_millis()
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO thread_spawn_edges \
                 (parent_thread_id, child_thread_id, status) VALUES (?1, ?2, 'closed')",
                rusqlite::params![parent_id, child_id],
            )
            .unwrap();
        let history_connection = Connection::open(&history).unwrap();
        history_connection
            .execute_batch(
                "CREATE TABLE thread_turns (
                    thread_id TEXT NOT NULL,
                    turn_id TEXT NOT NULL,
                    rollout_ordinal INTEGER NOT NULL,
                    status TEXT NOT NULL,
                    completed_at INTEGER
                );",
            )
            .unwrap();
        for (thread_id, turn_id, status, completed_at, ordinal) in [
            (
                child_id,
                "child-terminal",
                "completed",
                Some(t0.as_str()),
                1,
            ),
            (
                child_id,
                "older-terminal",
                "completed",
                Some(t0.as_str()),
                2,
            ),
            (child_id, "still-active", "inProgress", None, 3),
            (
                unrelated_id,
                "unrelated-only",
                "completed",
                Some(t0.as_str()),
                4,
            ),
            (child_id, "newer-active", "inProgress", None, 5),
        ] {
            history_connection
                .execute(
                    "INSERT INTO thread_turns \
                     (thread_id, turn_id, rollout_ordinal, status, completed_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    rusqlite::params![
                        thread_id,
                        turn_id,
                        ordinal,
                        status,
                        completed_at
                            .map(|value| DateTime::parse_from_rfc3339(value).unwrap().timestamp())
                    ],
                )
                .unwrap();
        }
        drop(history_connection);

        let stale_request = codex_waiting_event(
            "historical-boundary-primary",
            1,
            parent_id,
            "child-terminal",
            &t_minus_1,
        );
        let mut initial_store = EventStore::load(Some(cache_path.clone()));
        initial_store.apply(stale_request.clone()).unwrap();
        for (event_id, turn_id, requested_at) in [
            (
                "historical-boundary-old",
                "older-terminal",
                t_plus_1.as_str(),
            ),
            (
                "historical-boundary-active",
                "still-active",
                t_minus_1.as_str(),
            ),
            (
                "historical-boundary-unrelated",
                "unrelated-only",
                t_minus_1.as_str(),
            ),
            (
                "historical-boundary-newer",
                "newer-active",
                t_plus_1.as_str(),
            ),
        ] {
            initial_store
                .apply(codex_waiting_event(
                    event_id,
                    1,
                    parent_id,
                    turn_id,
                    requested_at,
                ))
                .unwrap();
        }
        let store = SharedStore(Arc::new(Mutex::new(initial_store)));
        let (cursor_before, completions_before) = {
            let mut guard = store.0.lock().unwrap();
            guard.persist_write_count = 0;
            (guard.completion_cursor, guard.completions.clone())
        };

        let snapshot = import_codex_tasks(&database, &index, &store, now).unwrap();
        let find_turn = |turn_id: &str| {
            snapshot
                .agents
                .iter()
                .find(|agent| agent.agent_id == format!("turn:{}", opaque_digest(turn_id)))
                .unwrap()
        };
        assert_eq!(find_turn("child-terminal").phase, AgentPhase::Completed);
        assert_eq!(
            find_turn("older-terminal").phase,
            AgentPhase::WaitingApproval
        );
        assert_eq!(find_turn("still-active").phase, AgentPhase::WaitingApproval);
        assert_eq!(
            find_turn("unrelated-only").phase,
            AgentPhase::WaitingApproval
        );
        assert_eq!(find_turn("newer-active").phase, AgentPhase::WaitingApproval);
        {
            let guard = store.0.lock().unwrap();
            assert_eq!(guard.completion_cursor, cursor_before);
            assert_eq!(guard.completions, completions_before);
            assert_eq!(guard.persist_write_count, 1);
        }

        let reloaded = EventStore::load(Some(cache_path));
        let primary_key = stale_request.key();
        assert_eq!(reloaded.agents[&primary_key].phase, AgentPhase::Completed);
        let reloaded_store = SharedStore(Arc::new(Mutex::new(reloaded)));
        let repeated = import_codex_tasks(&database, &index, &reloaded_store, now).unwrap();
        assert_eq!(
            repeated
                .agents
                .iter()
                .find(|agent| agent.key == primary_key)
                .unwrap()
                .phase,
            AgentPhase::Completed
        );
        let registry = directory.join("registry");
        fs::create_dir_all(&registry).unwrap();
        fs::write(
            registry.join("stale-request.json"),
            serde_json::to_vec(&stale_request).unwrap(),
        )
        .unwrap();
        let _ = import_registry(&registry, &reloaded_store, now);
        assert_eq!(
            reloaded_store.0.lock().unwrap().agents[&primary_key].phase,
            AgentPhase::Completed
        );
        assert_eq!(
            reloaded_store.0.lock().unwrap().completion_cursor,
            cursor_before
        );
        drop(connection);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn historical_reconciliation_preserves_waiting_when_history_schema_is_missing() {
        let directory = temp_registry("codex-historical-waiting-missing-schema");
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let history = directory.join("thread_history_1.sqlite");
        let connection = discovery_database(&database);
        let now = Utc::now();
        connection
            .execute(
                "INSERT INTO threads (id, cwd, updated_at, updated_at_ms, archived) \
                 VALUES (?1, ?2, ?3, ?4, 0)",
                rusqlite::params![
                    "parent-thread",
                    r"C:\Projects\PetCrew",
                    now.timestamp(),
                    now.timestamp_millis()
                ],
            )
            .unwrap();
        Connection::open(&history)
            .unwrap()
            .execute_batch("CREATE TABLE unrelated_metadata (id TEXT);")
            .unwrap();
        let request = codex_waiting_event(
            "historical-missing-schema",
            1,
            "parent-thread",
            "turn-without-schema",
            "2026-10-12T19:59:00Z",
        );
        let mut initial_store = EventStore::load(None);
        initial_store.apply(request.clone()).unwrap();
        let store = SharedStore(Arc::new(Mutex::new(initial_store)));

        let _ = import_codex_tasks(&database, &index, &store, now);
        let guard = store.0.lock().unwrap();
        let card = guard
            .agents
            .values()
            .find(|agent| agent.agent_id == request.agent_id)
            .unwrap();
        assert_eq!(card.phase, AgentPhase::WaitingApproval);
        drop(guard);
        fs::remove_file(&history).unwrap();
        let _ = import_codex_tasks(&database, &index, &store, now);
        let guard = store.0.lock().unwrap();
        let card = guard
            .agents
            .values()
            .find(|agent| agent.agent_id == request.agent_id)
            .unwrap();
        assert_eq!(card.phase, AgentPhase::WaitingApproval);
        drop(guard);
        drop(connection);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn historical_reconciliation_rejects_rollout_path_outside_sessions_root() {
        let directory = temp_registry("codex-historical-waiting-outside-rollout");
        let database = directory.join("state_5.sqlite");
        let codex_home = directory.join("codex");
        let sessions_root = codex_home.join("sessions");
        fs::create_dir_all(&sessions_root).unwrap();
        let outside_rollout = directory.join("outside-rollout.jsonl");
        fs::write(
            &outside_rollout,
            r#"{"type":"session_meta","payload":{"id":"parent-thread","rollout_id":"projected-thread"}}"#,
        )
        .unwrap();
        let index = codex_home.join("session_index.jsonl");
        let history = codex_home.join("thread_history_1.sqlite");
        let connection = discovery_database(&database);
        let now = Utc::now();
        connection
            .execute(
                "INSERT INTO threads \
                 (id, cwd, rollout_path, updated_at, updated_at_ms, archived) \
                 VALUES (?1, ?2, ?3, ?4, ?5, 0)",
                rusqlite::params![
                    "parent-thread",
                    r"C:\Projects\PetCrew",
                    outside_rollout.to_string_lossy(),
                    now.timestamp(),
                    now.timestamp_millis()
                ],
            )
            .unwrap();
        let history_connection = Connection::open(&history).unwrap();
        history_connection
            .execute_batch(
                "CREATE TABLE thread_turns (
                    thread_id TEXT NOT NULL,
                    turn_id TEXT NOT NULL,
                    rollout_ordinal INTEGER NOT NULL,
                    status TEXT NOT NULL,
                    completed_at INTEGER
                );",
            )
            .unwrap();
        history_connection
            .execute(
                "INSERT INTO thread_turns \
                 (thread_id, turn_id, rollout_ordinal, status, completed_at) \
                 VALUES (?1, ?2, 1, 'completed', ?3)",
                rusqlite::params![
                    "projected-thread",
                    "turn-1",
                    DateTime::parse_from_rfc3339("2026-10-12T20:00:00Z")
                        .unwrap()
                        .timestamp()
                ],
            )
            .unwrap();
        drop(history_connection);
        let request = codex_waiting_event(
            "historical-outside-rollout",
            1,
            "parent-thread",
            "turn-1",
            "2026-10-12T19:59:00Z",
        );
        let mut initial_store = EventStore::load(None);
        initial_store.apply(request.clone()).unwrap();
        let resolutions = historical_codex_waiting_resolutions(
            &database,
            &index,
            vec![WaitingCodexCardMetadata {
                agent_key: request.key(),
                session_id: request.session_id.clone(),
                agent_id: request.agent_id.clone(),
                updated_at: request.occurred_at.clone(),
            }],
        );
        assert!(resolutions.is_empty());
        assert_eq!(
            initial_store.agents[&request.key()].phase,
            AgentPhase::WaitingApproval
        );
        drop(connection);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn discovers_existing_root_without_reading_database_title_or_full_path() {
        let directory = temp_registry("codex-root");
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let connection = discovery_database(&database);
        let now = Utc::now();
        connection
            .execute(
                "INSERT INTO threads (id, cwd, updated_at, updated_at_ms, archived) \
                 VALUES (?1, ?2, ?3, ?4, 0)",
                rusqlite::params![
                    "thread-existing",
                    r"C:\Projects\SampleProject\SampleWorkspace",
                    now.timestamp(),
                    now.timestamp_millis()
                ],
            )
            .unwrap();
        fs::write(
            &index,
            r#"{"id":"thread-existing","thread_name":"Живая задача","updated_at":1}"#,
        )
        .unwrap();

        let scan = discover_codex_tasks(&database, &index, now).unwrap();

        assert_eq!(scan.events.len(), 1);
        let event = &scan.events[0];
        assert_eq!(
            event.payload.project.as_ref().unwrap().name,
            "SampleWorkspace"
        );
        assert_eq!(event.payload.project.as_ref().unwrap().path, None);
        assert_eq!(event.payload.task.as_ref().unwrap().title, "Живая задача");
        assert_eq!(
            event.payload.navigation.as_ref().unwrap().target,
            "thread-existing"
        );
        assert!(!serde_json::to_string(event)
            .unwrap()
            .contains(r"C:\Projects"));
        assert!(event.agent_id.starts_with("bootstrap-root:"));
        drop(connection);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn excludes_codex_children_at_every_age_and_phase() {
        let directory = temp_registry("codex-child");
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let connection = discovery_database(&database);
        let now = Utc::now();
        for (id, nickname, updated_at_ms) in [
            ("child-live", Some("Ada"), now.timestamp_millis()),
            (
                "child-stale",
                Some("Old"),
                (now - chrono::Duration::minutes(CODEX_DISCOVERY_TTL_MINUTES + 1))
                    .timestamp_millis(),
            ),
        ] {
            connection
                .execute(
                    "INSERT INTO threads \
                     (id, cwd, updated_at, updated_at_ms, archived, agent_nickname) \
                     VALUES (?1, ?2, ?3, ?4, 0, ?5)",
                    rusqlite::params![
                        id,
                        r"C:\Projects\PetCrew",
                        updated_at_ms / 1000,
                        updated_at_ms,
                        nickname
                    ],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO thread_spawn_edges \
                     (parent_thread_id, child_thread_id, status) VALUES (?1, ?2, 'open')",
                    rusqlite::params!["parent-thread", id],
                )
                .unwrap();
        }

        let scan = discover_codex_tasks(&database, &index, now).unwrap();

        assert!(scan.events.is_empty());
        assert!(scan
            .excluded_keys
            .contains(&recover_codex_child_key("parent-thread", "child-live")));
        assert!(scan
            .excluded_keys
            .contains(&recover_codex_child_key("parent-thread", "child-stale")));
        drop(connection);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn keeps_typed_active_root_after_recent_visibility_cutoff() {
        let directory = temp_registry("codex-active-beyond-visible-cutoff");
        let sessions = directory.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let active_rollout = sessions.join("active.jsonl");
        let completed_rollout = sessions.join("completed.jsonl");
        fs::write(
            &active_rollout,
            "{\"timestamp\":\"2026-07-19T12:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"active-turn\"}}\n",
        )
        .unwrap();
        fs::write(
            &completed_rollout,
            concat!(
                "{\"timestamp\":\"2026-07-19T12:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"completed-turn\"}}\n",
                "{\"timestamp\":\"2026-07-19T12:10:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"completed-turn\"}}\n"
            ),
        )
        .unwrap();
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let connection = discovery_database(&database);
        let now = Utc::now();
        let stale_update =
            (now - chrono::Duration::minutes(CODEX_DISCOVERY_TTL_MINUTES + 1)).timestamp_millis();
        for (id, rollout) in [
            ("active-root", &active_rollout),
            ("completed-root", &completed_rollout),
        ] {
            connection
                .execute(
                    "INSERT INTO threads \
                     (id, cwd, rollout_path, updated_at, updated_at_ms, archived) \
                     VALUES (?1, ?2, ?3, ?4, ?5, 0)",
                    rusqlite::params![
                        id,
                        r"C:\Projects\PetCrew",
                        rollout.to_string_lossy(),
                        stale_update / 1000,
                        stale_update
                    ],
                )
                .unwrap();
        }

        let scan = discover_codex_tasks(&database, &index, now).unwrap();

        assert_eq!(scan.events.len(), 1);
        assert_eq!(scan.events[0].payload.phase, Some(AgentPhase::Working));
        assert!(scan.events[0]
            .payload
            .navigation
            .as_ref()
            .is_some_and(|navigation| navigation.target == "active-root"));
        drop(connection);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn completed_root_uses_last_assistant_status_as_unread_result() {
        let directory = temp_registry("codex-rollout");
        let sessions = directory
            .join("sessions")
            .join("2026")
            .join("07")
            .join("19");
        fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("rollout.jsonl");
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let connection = discovery_database(&database);
        let now = Utc::now();
        fs::write(
            &rollout,
            concat!(
                "{\"timestamp\":\"2026-07-19T12:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-1\"}}\n",
                "{\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"PRIVATE USER TEXT\"}}\n",
                "{\"type\":\"event_msg\",\"payload\":{\"type\":\"agent_message\",\"message\":\"Проверила данные\",\"phase\":\"commentary\"}}\n",
                "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"turn-1\"}}\n"
            ),
        )
        .unwrap();
        connection
            .execute(
                "INSERT INTO threads \
                 (id, cwd, rollout_path, updated_at, updated_at_ms, archived) \
                 VALUES (?1, ?2, ?3, ?4, ?5, 0)",
                rusqlite::params![
                    "thread-waiting",
                    r"C:\Projects\PetCrew",
                    rollout.to_string_lossy(),
                    now.timestamp(),
                    now.timestamp_millis()
                ],
            )
            .unwrap();

        let scan = discover_codex_tasks(&database, &index, now).unwrap();

        assert_eq!(scan.events.len(), 1);
        assert_eq!(scan.events[0].payload.phase, Some(AgentPhase::Completed));
        assert_eq!(
            scan.events[0].payload.current_action.as_deref(),
            Some("Проверила данные")
        );
        let result = scan.events[0].payload.result.as_ref().unwrap();
        assert_eq!(result.summary, "Проверила данные");
        assert!(result.unread);
        assert_eq!(
            scan.events[0].payload.started_at.as_deref(),
            Some("2026-07-19T12:00:00Z")
        );
        assert!(!serde_json::to_string(&scan.events[0])
            .unwrap()
            .contains("PRIVATE USER TEXT"));
        drop(connection);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn unmatched_request_user_input_is_exact_waiting_state() {
        use std::io::Write as _;

        let directory = temp_registry("codex-waiting-input");
        let sessions = directory
            .join("sessions")
            .join("2026")
            .join("07")
            .join("19");
        fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("rollout.jsonl");
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let connection = discovery_database(&database);
        let now = Utc::now();
        fs::write(
            &rollout,
            concat!(
                "{\"timestamp\":\"2026-07-19T12:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-1\"}}\n",
                "{\"timestamp\":\"2026-07-19T12:00:01Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"name\":\"request_user_input\",\"arguments\":\"PRIVATE QUESTION AND CHOICES\",\"call_id\":\"call-1\"}}\n"
            ),
        )
        .unwrap();
        connection
            .execute(
                "INSERT INTO threads \
                 (id, cwd, rollout_path, updated_at, updated_at_ms, archived) \
                 VALUES (?1, ?2, ?3, ?4, ?5, 0)",
                rusqlite::params![
                    "thread-waiting-input",
                    r"C:\Projects\PetCrew",
                    rollout.to_string_lossy(),
                    now.timestamp(),
                    now.timestamp_millis()
                ],
            )
            .unwrap();

        let waiting = discover_codex_tasks(&database, &index, now).unwrap();
        assert_eq!(waiting.events.len(), 1);
        assert_eq!(
            waiting.events[0].payload.phase,
            Some(AgentPhase::WaitingInput)
        );
        assert_eq!(
            waiting.events[0].payload.current_action.as_deref(),
            Some("Ждёт ответа")
        );
        assert!(!serde_json::to_string(&waiting.events[0])
            .unwrap()
            .contains("PRIVATE QUESTION"));

        fs::OpenOptions::new()
            .append(true)
            .open(&rollout)
            .unwrap()
            .write_all(
                b"{\"timestamp\":\"2026-07-19T12:00:02Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"function_call_output\",\"call_id\":\"call-1\",\"output\":\"PRIVATE ANSWER\"}}\n",
            )
            .unwrap();

        let resumed = discover_codex_tasks(&database, &index, now).unwrap();
        assert_eq!(resumed.events.len(), 1);
        assert_eq!(resumed.events[0].payload.phase, Some(AgentPhase::Working));
        assert_eq!(
            resumed.events[0].payload.current_action.as_deref(),
            Some("Работает в Codex")
        );
        assert!(!serde_json::to_string(&resumed.events[0])
            .unwrap()
            .contains("PRIVATE ANSWER"));
        drop(connection);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn async_attention_discovery_clears_after_reply_and_preserves_terminal_receipt() {
        use std::io::Write as _;
        let directory = temp_registry("async-attention-discovery");
        let sessions = directory.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("rollout.jsonl");
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let connection = discovery_database(&database);
        let now = Utc::now();
        let call = |id: &str| {
            serde_json::json!({"type":"response_item","payload":{
            "type":"function_call","name":"request_user_input_async","call_id":id,
            "arguments":"{\"questions\":[{}]}"}})
            .to_string()
                + "\n"
        };
        let ack = |id: &str| {
            serde_json::json!({"type":"response_item","payload":{
            "type":"function_call_output","call_id":id,"output":"{\"accepted\":true}"}})
            .to_string()
                + "\n"
        };
        let reply = |id: &str| {
            let items = serde_json::json!([{"questionItemId":serde_json::json!(["request_user_input_async",id,0]).to_string(),
                "question":"PRIVATE QUESTION","answer":"PRIVATE ANSWER"}]);
            serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user",
                "content":[{"type":"input_text","text":format!("<send_user_message_question_reply>\n{items}\n</send_user_message_question_reply>")}]}}).to_string() + "\n"
        };
        let append = |text: &str| {
            fs::OpenOptions::new()
                .append(true)
                .open(&rollout)
                .unwrap()
                .write_all(text.as_bytes())
                .unwrap();
        };
        fs::write(
            &rollout,
            serde_json::json!({"timestamp":now.to_rfc3339(),"type":"event_msg",
            "payload":{"type":"task_started","turn_id":"async-turn"}})
            .to_string()
                + "\n"
                + &call("first")
                + &ack("first"),
        )
        .unwrap();
        connection.execute("INSERT INTO threads (id,cwd,rollout_path,updated_at,updated_at_ms,archived) VALUES (?1,?2,?3,?4,?5,0)",
            rusqlite::params!["thread-async", r"C:\Projects\PetCrew", rollout.to_string_lossy(), now.timestamp(), now.timestamp_millis()]).unwrap();
        let waiting = discover_codex_tasks(&database, &index, now).unwrap();
        // Original regression: async attention masked the active lifecycle.
        assert_eq!(waiting.events[0].payload.phase, Some(AgentPhase::Working));
        assert_eq!(
            waiting.events[0]
                .payload
                .input_attention
                .unwrap()
                .pending_count,
            1
        );
        assert_eq!(
            waiting.events[0]
                .payload
                .navigation
                .as_ref()
                .unwrap()
                .target,
            "thread-async"
        );
        assert!(waiting.completions.is_empty());
        let mut stored_event = waiting.events[0].clone();
        let cache_dir = temp_registry("async-attention-cache");
        let cache_path = cache_dir.join("hub-cache.json");
        let mut store = EventStore::load(Some(cache_path.clone()));
        let stored = store.apply(stored_event.clone()).unwrap();
        assert_eq!(stored.agents[0].phase, AgentPhase::Working);
        assert_eq!(stored.agents[0].input_attention.unwrap().pending_count, 1);
        let reloaded = EventStore::load(Some(cache_path.clone()));
        assert_eq!(
            reloaded.snapshot().agents[0]
                .input_attention
                .unwrap()
                .pending_count,
            1
        );
        assert!(!fs::read_to_string(&cache_path)
            .unwrap()
            .contains("PRIVATE QUESTION"));
        append(&reply("first"));
        let answered = discover_codex_tasks(&database, &index, now).unwrap();
        assert_eq!(answered.events[0].payload.phase, Some(AgentPhase::Working));
        assert_eq!(answered.events[0].payload.input_attention, None);
        stored_event = answered.events[0].clone();
        assert_ne!(stored_event.event_id, waiting.events[0].event_id);
        assert_eq!(stored_event.sequence, waiting.events[0].sequence);
        let stored = store.apply(stored_event.clone()).unwrap();
        assert_eq!(stored.agents[0].input_attention, None);
        assert!(answered.completions.is_empty());
        append(&(call("second") + &ack("second")));
        append(
            &(serde_json::json!({"timestamp":now.to_rfc3339(),"type":"event_msg",
            "payload":{"type":"task_complete","turn_id":"async-turn"}})
            .to_string()
                + "\n"),
        );
        let completed_waiting = discover_codex_tasks(&database, &index, now).unwrap();
        assert_eq!(
            completed_waiting.events[0].payload.phase,
            Some(AgentPhase::Completed)
        );
        assert_eq!(
            completed_waiting.events[0]
                .payload
                .input_attention
                .unwrap()
                .pending_count,
            1
        );
        stored_event = completed_waiting.events[0].clone();
        let stored = store.apply(stored_event.clone()).unwrap();
        assert_eq!(stored.agents[0].phase, AgentPhase::Completed);
        assert_eq!(stored.agents[0].input_attention.unwrap().pending_count, 1);
        assert_eq!(completed_waiting.completions.len(), 1);
        assert_eq!(
            completed_waiting.completions[0].phase,
            AgentPhase::Completed
        );
        let terminal_agent = completed_waiting.completions[0].agent_id.clone();
        append(&reply("second"));
        let completed_answered = discover_codex_tasks(&database, &index, now).unwrap();
        assert_eq!(
            completed_answered.events[0].payload.phase,
            Some(AgentPhase::Completed)
        );
        assert_eq!(completed_answered.events[0].payload.input_attention, None);
        stored_event = completed_answered.events[0].clone();
        assert_ne!(stored_event.event_id, completed_waiting.events[0].event_id);
        let stored = store.apply(stored_event).unwrap();
        assert_eq!(stored.agents[0].phase, AgentPhase::Completed);
        assert_eq!(stored.agents[0].input_attention, None);
        assert_eq!(completed_answered.completions.len(), 1);
        assert_eq!(completed_answered.completions[0].agent_id, terminal_agent);
        let saved = serde_json::to_string(&completed_waiting.events).unwrap();
        assert!(!saved.contains("PRIVATE QUESTION"));
        assert!(!saved.contains("PRIVATE ANSWER"));
        drop(connection);
        fs::remove_dir_all(cache_dir).unwrap();
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn cold_bootstrap_checkpoint_retains_old_exact_question_and_incremental_reply() {
        use std::io::Write as _;
        let directory = temp_registry("async-attention-cold-checkpoint");
        let sessions = directory.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("large-rollout.jsonl");
        let call = serde_json::json!({"type":"response_item","payload":{
            "type":"function_call","name":"request_user_input_async","call_id":"old-confirmed-call",
            "arguments":"{\"questions\":[{}]}"}})
        .to_string()
            + "\n";
        let ack = serde_json::json!({"type":"response_item","payload":{
            "type":"function_call_output","call_id":"old-confirmed-call","output":"{\"accepted\":true}"}}).to_string() + "\n";
        let start = serde_json::json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"newer-active-turn"}}).to_string() + "\n";
        fs::write(
            &rollout,
            format!(
                "{}\n{}{}{}\n{}",
                "x".repeat(18 * 1024 * 1024),
                call,
                ack,
                "x".repeat(17 * 1024 * 1024),
                start
            ),
        )
        .unwrap();
        let first = rollout_state(&rollout, &sessions).unwrap();
        assert_eq!(first.is_working(), Some(true));
        assert_eq!(first.input_attention().unwrap().pending_count, 1);

        let cache_path = directory.join("hub-cache.json");
        let mut store = EventStore::load(Some(cache_path.clone()));
        store.apply(sample_event("checkpoint-persist", 1)).unwrap();
        store.persist();
        drop(store);
        assert!(!fs::read_to_string(&cache_path).unwrap().contains("PRIVATE"));

        let canonical = fs::canonicalize(&rollout).unwrap();
        CODEX_ROLLOUT_STATES
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .remove(&canonical);
        CODEX_ROLLOUT_CHECKPOINTS
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .remove(&rollout_checkpoint_key(&canonical));
        let _reloaded = EventStore::load(Some(cache_path));
        let resumed = rollout_state(&rollout, &sessions).unwrap();
        assert_eq!(resumed.is_working(), Some(true));
        assert_eq!(resumed.input_attention().unwrap().pending_count, 1);
        assert!(resumed
            .pending_async_input
            .pending()
            .iter()
            .any(|item| item.call_id == "old-confirmed-call" && item.index == 0 && item.confirmed));

        let reply_items = serde_json::json!([{"questionItemId":serde_json::json!(
            ["request_user_input_async","old-confirmed-call",0]).to_string(),
            "question":"PRIVATE QUESTION","answer":"PRIVATE ANSWER"}]);
        let reply = serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user",
            "content":[{"type":"input_text","text":format!("<send_user_message_question_reply>{reply_items}</send_user_message_question_reply>")}]}}).to_string() + "\n";
        fs::OpenOptions::new()
            .append(true)
            .open(&rollout)
            .unwrap()
            .write_all(reply.as_bytes())
            .unwrap();
        let answered = rollout_state(&rollout, &sessions).unwrap();
        assert_eq!(answered.input_attention(), None);
        assert_eq!(answered.is_working(), Some(true));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn recent_seed_finds_off_tail_question_and_exact_append_reply_while_history_is_incomplete() {
        use std::io::Write as _;
        let directory = temp_registry("async-attention-recent-seed");
        let sessions = directory.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("recent-seed.jsonl");
        let noise = format!("{}\n", "x".repeat(64 * 1024));
        let prefix = noise.repeat(32);
        let suffix = noise.repeat(512);
        let call_id = "off-tail-confirmed-call";
        let call = serde_json::json!({"type":"response_item","payload":{
            "type":"function_call","name":"request_user_input_async","call_id":call_id,
            "arguments":"{\"questions\":[{}]}"}})
        .to_string()
            + "\n";
        let ack = serde_json::json!({"type":"response_item","payload":{
            "type":"function_call_output","call_id":call_id,"output":"{\"accepted\":true}"}})
        .to_string()
            + "\n";
        let contents = format!("{prefix}{call}{ack}{suffix}");
        assert!(contents.len() >= 34 * 1024 * 1024);
        assert!(suffix.len() + ack.len() > MAX_ROLLOUT_TAIL_BYTES as usize);
        assert!(
            suffix.len() + ack.len()
                < (MAX_ROLLOUT_TAIL_BYTES + MAX_ROLLOUT_EXTRA_CHUNK_BYTES) as usize
        );
        fs::write(&rollout, contents).unwrap();

        let updated_at = Utc::now().timestamp_millis();
        let mut seed_budget =
            RolloutPassBudget::for_paths(&[(rollout.clone(), updated_at)], &sessions);
        let state = rollout_state_with_budget(&rollout, &sessions, &mut seed_budget).unwrap();
        assert_eq!(state.input_attention().unwrap().pending_count, 1);
        assert!(!rollout_recovery_complete(&rollout, &sessions));
        let key = rollout_checkpoint_key(&fs::canonicalize(&rollout).unwrap());
        {
            let checkpoints = CODEX_ROLLOUT_CHECKPOINTS.get().unwrap().lock().unwrap();
            let checkpoint = checkpoints.get(&key).unwrap();
            assert!(checkpoint.recent_seed_complete);
            assert_eq!(checkpoint.catchup_cursor, 0);
            assert!(checkpoint
                .attention
                .pending()
                .iter()
                .any(|item| item.call_id == call_id && item.index == 0 && item.confirmed));
        }

        let mut no_extra = RolloutPassBudget::allocate(HashMap::new(), HashMap::new(), None, None);
        reset_rollout_scan_bytes();
        let unchanged = rollout_state_with_budget(&rollout, &sessions, &mut no_extra).unwrap();
        assert_eq!(unchanged.input_attention().unwrap().pending_count, 1);
        assert_eq!(rollout_scan_bytes(), 0);

        let reply_items = serde_json::json!([{"questionItemId":serde_json::json!(
            ["request_user_input_async",call_id,0]).to_string(),
            "question":"PRIVATE QUESTION","answer":"PRIVATE ANSWER"}]);
        let reply = serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user",
            "content":[{"type":"input_text","text":format!("<send_user_message_question_reply>{reply_items}</send_user_message_question_reply>")}]}}).to_string() + "\n";
        fs::OpenOptions::new()
            .append(true)
            .open(&rollout)
            .unwrap()
            .write_all(reply.as_bytes())
            .unwrap();
        let mut no_extra = RolloutPassBudget::allocate(HashMap::new(), HashMap::new(), None, None);
        reset_rollout_scan_bytes();
        let answered = rollout_state_with_budget(&rollout, &sessions, &mut no_extra).unwrap();
        assert_eq!(answered.input_attention(), None);
        assert!(answered
            .resolved_async_items
            .contains(&(call_id.to_string(), 0)));
        assert!(rollout_scan_bytes() <= MAX_ROLLOUT_TAIL_BYTES);
        assert!(!rollout_recovery_complete(&rollout, &sessions));
        {
            let mut checkpoints = CODEX_ROLLOUT_CHECKPOINTS.get().unwrap().lock().unwrap();
            let checkpoint = checkpoints.get_mut(&key).unwrap();
            let repeated = HashSet::from([(call_id.to_string(), 0)]);
            assert!(record_resolved_attention_items(checkpoint, &repeated).is_empty());
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn complete_checkpoint_warm_append_clears_exact_reply_without_resurrection() {
        use std::io::Write as _;
        let directory = temp_registry("async-attention-complete-warm-append");
        let sessions = directory.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("warm.jsonl");
        let call = serde_json::json!({"type":"response_item","payload":{
            "type":"function_call","name":"request_user_input_async","call_id":"warm-call",
            "arguments":"{\"questions\":[{}]}"}})
        .to_string()
            + "\n";
        let ack = serde_json::json!({"type":"response_item","payload":{
            "type":"function_call_output","call_id":"warm-call","output":"{\"accepted\":true}"}})
        .to_string()
            + "\n";
        fs::write(&rollout, call + &ack).unwrap();
        assert_eq!(
            rollout_state(&rollout, &sessions)
                .unwrap()
                .input_attention()
                .unwrap()
                .pending_count,
            1
        );
        let _caught_up = rollout_state(&rollout, &sessions).unwrap();
        assert!(rollout_recovery_complete(&rollout, &sessions));

        let items = serde_json::json!([{"questionItemId":serde_json::json!(
            ["request_user_input_async","warm-call",0]).to_string(),"question":"q","answer":"a"}]);
        let reply = serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user",
            "content":[{"type":"input_text","text":format!("<send_user_message_question_reply>{items}</send_user_message_question_reply>")}]}}).to_string() + "\n";
        let mut appended = fs::OpenOptions::new().append(true).open(&rollout).unwrap();
        appended.write_all(reply.as_bytes()).unwrap();
        appended
            .write_all(
                format!("{}\n", "x".repeat((MAX_ROLLOUT_TAIL_BYTES + 4096) as usize)).as_bytes(),
            )
            .unwrap();
        drop(appended);
        let answered = rollout_state(&rollout, &sessions).unwrap();
        assert_eq!(answered.input_attention(), None);
        assert!(rollout_recovery_complete(&rollout, &sessions));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn cold_complete_checkpoint_processes_reply_between_tail_and_saved_cursor() {
        use std::io::Write as _;
        let directory = temp_registry("async-attention-cold-delta");
        let sessions = directory.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("cold-delta.jsonl");
        let call = serde_json::json!({"type":"response_item","payload":{
            "type":"function_call","name":"request_user_input_async","call_id":"cold-delta-call",
            "arguments":"{\"questions\":[{}]}"}})
        .to_string()
            + "\n";
        let ack = serde_json::json!({"type":"response_item","payload":{
            "type":"function_call_output","call_id":"cold-delta-call","output":"{\"accepted\":true}"}}).to_string() + "\n";
        fs::write(&rollout, call + &ack).unwrap();
        assert_eq!(
            rollout_state(&rollout, &sessions)
                .unwrap()
                .input_attention()
                .unwrap()
                .pending_count,
            1
        );
        let _caught_up = rollout_state(&rollout, &sessions).unwrap();
        assert!(rollout_recovery_complete(&rollout, &sessions));

        let cache_path = directory.join("hub-cache.json");
        let mut store = EventStore::load(Some(cache_path.clone()));
        store
            .apply(sample_event("cold-checkpoint-persist", 1))
            .unwrap();
        store.persist();
        drop(store);
        let canonical = fs::canonicalize(&rollout).unwrap();
        CODEX_ROLLOUT_STATES
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .remove(&canonical);
        CODEX_ROLLOUT_CHECKPOINTS
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .remove(&rollout_checkpoint_key(&canonical));
        let _reloaded = EventStore::load(Some(cache_path));

        let items = serde_json::json!([{"questionItemId":serde_json::json!(
            ["request_user_input_async","cold-delta-call",0]).to_string(),"question":"q","answer":"a"}]);
        let reply = serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user",
            "content":[{"type":"input_text","text":format!("<send_user_message_question_reply>{items}</send_user_message_question_reply>")}]}}).to_string() + "\n";
        let mut file = fs::OpenOptions::new().append(true).open(&rollout).unwrap();
        file.write_all(reply.as_bytes()).unwrap();
        file.write_all(
            format!("{}\n", "x".repeat((MAX_ROLLOUT_TAIL_BYTES + 4096) as usize)).as_bytes(),
        )
        .unwrap();
        let after_restart = rollout_state(&rollout, &sessions).unwrap();
        assert_eq!(after_restart.input_attention(), None);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn partial_async_reply_retries_from_last_safe_line_and_resolves_once_complete() {
        use std::io::Write as _;
        let directory = temp_registry("async-attention-partial-reply");
        let sessions = directory.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("partial-reply.jsonl");
        let call = serde_json::json!({"type":"response_item","payload":{
            "type":"function_call","name":"request_user_input_async","call_id":"partial-call",
            "arguments":"{\"questions\":[{}]}"}})
        .to_string()
            + "\n";
        let ack = serde_json::json!({"type":"response_item","payload":{
            "type":"function_call_output","call_id":"partial-call","output":"{\"accepted\":true}"}})
        .to_string()
            + "\n";
        fs::write(&rollout, call + &ack).unwrap();
        assert_eq!(
            rollout_state(&rollout, &sessions)
                .unwrap()
                .input_attention()
                .unwrap()
                .pending_count,
            1
        );
        let _caught_up = rollout_state(&rollout, &sessions).unwrap();
        assert!(rollout_recovery_complete(&rollout, &sessions));
        let items = serde_json::json!([{"questionItemId":serde_json::json!(
            ["request_user_input_async","partial-call",0]).to_string(),"question":"q","answer":"a"}]);
        let reply = serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user",
            "content":[{"type":"input_text","text":format!("<send_user_message_question_reply>{items}</send_user_message_question_reply>")}]}}).to_string() + "\n";
        let split = reply.len() / 2;
        let mut file = fs::OpenOptions::new().append(true).open(&rollout).unwrap();
        file.write_all(&reply.as_bytes()[..split]).unwrap();
        assert_eq!(
            rollout_state(&rollout, &sessions)
                .unwrap()
                .input_attention()
                .unwrap()
                .pending_count,
            1
        );
        file.write_all(&reply.as_bytes()[split..]).unwrap();
        assert_eq!(
            rollout_state(&rollout, &sessions)
                .unwrap()
                .input_attention(),
            None
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn complete_no_growth_import_has_zero_rollout_scan_bytes_and_cache_writes() {
        let directory = temp_registry("rollout-checkpoint-no-growth");
        let sessions = directory.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("stable.jsonl");
        let now = Utc::now();
        fs::write(
            &rollout,
            interruption_record("task_started", "stable-turn", &now.to_rfc3339()),
        )
        .unwrap();
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let connection = discovery_database(&database);
        connection.execute(
            "INSERT INTO threads (id,cwd,rollout_path,updated_at,updated_at_ms,archived) VALUES (?1,?2,?3,?4,?5,0)",
            rusqlite::params!["stable-thread", r"C:\Projects\PetCrew", rollout.to_string_lossy(), now.timestamp(), now.timestamp_millis()],
        ).unwrap();
        let cache_path = directory.join("hub-cache.json");
        let store = SharedStore(Arc::new(Mutex::new(EventStore::load(Some(cache_path)))));
        assert!(import_codex_tasks(&database, &index, &store, now).is_some());
        {
            let mut state = store.0.lock().unwrap();
            state.persist_write_count = 0;
        }
        // Catch-up checkpoint persistence is metadata-only: no public snapshot.
        assert!(import_codex_tasks(&database, &index, &store, now).is_none());
        {
            let mut state = store.0.lock().unwrap();
            assert_eq!(state.persist_write_count, 1);
            state.persist_write_count = 0;
        }
        assert!(rollout_recovery_complete(&rollout, &sessions));
        reset_rollout_scan_bytes();
        assert!(import_codex_tasks(&database, &index, &store, now).is_none());
        assert_eq!(rollout_scan_bytes(), 0);
        assert_eq!(store.0.lock().unwrap().persist_write_count, 0);
        drop(connection);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn oversized_rollout_line_advances_in_chunks_and_stays_conservatively_incomplete() {
        let directory = temp_registry("rollout-oversized-line");
        let sessions = directory.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("oversized.jsonl");
        let start = interruption_record(
            "task_started",
            "after-oversized-line",
            "2026-10-17T01:00:00Z",
        );
        fs::write(
            &rollout,
            format!(
                "{}\n{}",
                "x".repeat((MAX_ROLLOUT_EXTRA_CHUNK_BYTES + 1024) as usize),
                start
            ),
        )
        .unwrap();

        let _bootstrap = rollout_state(&rollout, &sessions).unwrap();
        reset_rollout_scan_bytes();
        let first_chunk = rollout_state(&rollout, &sessions).unwrap();
        assert_eq!(first_chunk.is_working(), Some(true));
        assert_eq!(rollout_scan_bytes(), MAX_ROLLOUT_EXTRA_CHUNK_BYTES);
        assert!(!rollout_recovery_complete(&rollout, &sessions));

        reset_rollout_scan_bytes();
        let continuation = rollout_state(&rollout, &sessions).unwrap();
        assert!(rollout_scan_bytes() < MAX_ROLLOUT_EXTRA_CHUNK_BYTES);
        assert_eq!(
            continuation.active_turn.as_deref(),
            Some("after-oversized-line")
        );
        assert!(!rollout_recovery_complete(&rollout, &sessions));

        reset_rollout_scan_bytes();
        let unchanged = rollout_state(&rollout, &sessions).unwrap();
        assert_eq!(rollout_scan_bytes(), 0);
        assert_eq!(
            unchanged.active_turn.as_deref(),
            Some("after-oversized-line")
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn ordinary_async_record_split_at_chunk_boundary_is_reparsed_and_resolved() {
        let directory = temp_registry("rollout-ordinary-boundary");
        fs::create_dir_all(&directory).unwrap();
        let call_id = "boundary-call";
        let call = serde_json::json!({"type":"response_item","payload":{
            "type":"function_call","name":"request_user_input_async","call_id":call_id,
            "arguments":"{\"questions\":[{}]}"}})
        .to_string()
            + "\n";
        let ack = serde_json::json!({"type":"response_item","payload":{
            "type":"function_call_output","call_id":call_id,"output":"{\"accepted\":true}"}})
        .to_string()
            + "\n";
        let items = serde_json::json!([{"questionItemId":serde_json::json!(
            ["request_user_input_async",call_id,0]).to_string(),
            "question":"PRIVATE QUESTION","answer":"PRIVATE ANSWER"}]);
        let reply = serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user",
            "content":[{"type":"input_text","text":format!("<send_user_message_question_reply>{items}</send_user_message_question_reply>")}]}}).to_string() + "\n";
        let prefix_len = MAX_ROLLOUT_EXTRA_CHUNK_BYTES as usize - 64;
        let prefix = format!("{}\n", "x".repeat(prefix_len - 1));
        assert_eq!(prefix.len(), prefix_len);
        assert!(call.len() > 64);
        let mut bytes = prefix.as_bytes().to_vec();
        bytes.extend_from_slice(call.as_bytes());
        bytes.extend_from_slice(ack.as_bytes());
        bytes.extend_from_slice(reply.as_bytes());
        let rollout = directory.join("boundary.jsonl");
        fs::write(&rollout, &bytes).unwrap();

        let mut checkpoint = RolloutAttentionCheckpoint {
            generation: "a".repeat(64),
            observed_length: bytes.len() as u64,
            safe_cursor: 0,
            attention: AsyncInputAttention::default(),
            catchup_cursor: 0,
            catchup_attention: AsyncInputAttention::default(),
            catchup_skip_line: false,
            catchup_skipped_unknown: false,
            catchup_stalled_length: None,
            recent_seed_complete: false,
            resolved_attention_items: Vec::new(),
            recovery_complete: false,
        };
        let mut file = fs::File::open(&rollout).unwrap();
        advance_attention_catchup(
            &mut file,
            &mut checkpoint,
            bytes.len() as u64,
            MAX_ROLLOUT_EXTRA_CHUNK_BYTES,
        );
        assert_eq!(checkpoint.catchup_cursor, prefix_len as u64);
        assert!(!checkpoint.catchup_skip_line);
        assert!(!checkpoint.catchup_skipped_unknown);
        assert!(!checkpoint.recovery_complete);

        let remaining = bytes.len() as u64 - checkpoint.catchup_cursor;
        advance_attention_catchup(&mut file, &mut checkpoint, bytes.len() as u64, remaining);
        assert!(checkpoint.recovery_complete);
        assert!(checkpoint.attention.is_empty());
        drop(file);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn async_input_ack_and_exact_human_reply_clear_only_returned_question_items() {
        let mut state = RolloutState::default();
        let apply = |state: &mut RolloutState, record: serde_json::Value| {
            apply_rollout_record(&record.to_string(), state)
        };
        let start = serde_json::json!({
            "timestamp": "2026-11-10T00:37:00Z", "type": "event_msg",
            "payload": {"type": "task_started", "turn_id": "turn-a"}
        });
        assert!(apply(&mut state, start));

        let async_call = |call_id: &str, count: usize| {
            serde_json::json!({
                "timestamp": "2026-11-10T00:37:01Z", "type": "response_item",
                "payload": {"type": "function_call", "name": "request_user_input_async", "call_id": call_id,
                    "arguments": serde_json::json!({"questions": (0..count).map(|_| serde_json::json!({})).collect::<Vec<_>>()}).to_string()}
            })
        };
        let call_a = async_call("call-a", 2);
        assert!(apply(&mut state, call_a.clone()));
        assert!(!state.is_waiting_input());
        let accepted = serde_json::json!({"accepted": true}).to_string();
        let ack_a = serde_json::json!({
            "timestamp": "2026-11-10T00:37:02Z", "type": "response_item",
            "payload": {"type": "function_call_output", "call_id": "call-a", "output": accepted}
        });
        assert!(apply(&mut state, ack_a));
        assert!(!state.is_waiting_input());
        assert_eq!(state.pending_async_input.pending().len(), 2);

        let reply_item = |call_id: &str, index: usize| {
            serde_json::json!({
                "questionItemId": serde_json::json!(["request_user_input_async", call_id, index]).to_string(),
                "question": "private-question", "answer": "private-answer"
            })
        };
        let reply = |items: Vec<serde_json::Value>, role: &str, prefix: &str| {
            let text = format!("{prefix}<send_user_message_question_reply>\n{}\n</send_user_message_question_reply>", serde_json::Value::Array(items));
            serde_json::json!({
                "timestamp": "2026-11-10T00:37:03Z", "type": "response_item",
                "payload": {"type": "message", "role": role, "content": [{"type":"input_text", "text": text}]}
            })
        };
        assert!(!apply(
            &mut state,
            reply(vec![reply_item("call-a", 0)], "assistant", "")
        ));
        assert!(!apply(
            &mut state,
            reply(vec![reply_item("other-call", 0)], "user", "")
        ));
        assert!(!apply(
            &mut state,
            reply(vec![reply_item("call-a", 32)], "user", "")
        ));
        assert!(!apply(
            &mut state,
            reply(
                vec![serde_json::json!({"questionItemId":"not-json"})],
                "user",
                ""
            )
        ));
        assert!(!apply(
            &mut state,
            reply(
                vec![
                    serde_json::json!({"questionItemId":serde_json::json!(["request_user_input_async", "call-a", 0]).to_string()})
                ],
                "user",
                ""
            )
        ));
        assert!(!apply(
            &mut state,
            reply(vec![reply_item("call-a", 0)], "user", "quoted: ")
        ));
        let mut unwrapped = reply(vec![reply_item("call-a", 0)], "user", "");
        unwrapped["payload"]["content"][0]["text"] =
            serde_json::Value::Array(vec![reply_item("call-a", 0)])
                .to_string()
                .into();
        assert!(!apply(&mut state, unwrapped));
        let mut trailing = reply(vec![reply_item("call-a", 0)], "user", "");
        let text = trailing["payload"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned()
            + " quoted";
        trailing["payload"]["content"][0]["text"] = text.into();
        assert!(!apply(&mut state, trailing));
        assert_eq!(state.pending_async_input.pending().len(), 2);
        assert!(apply(
            &mut state,
            reply(vec![reply_item("call-a", 0)], "user", "")
        ));
        assert_eq!(state.pending_async_input.pending().len(), 1);
        assert!(!state.is_waiting_input());

        // Replaying a function-call record cannot restore the already answered item.
        assert!(apply(&mut state, call_a));
        assert_eq!(state.pending_async_input.pending().len(), 1);

        let call_b = async_call("call-b", 2);
        assert!(apply(&mut state, call_b));
        let ack_b = serde_json::json!({
            "timestamp": "2026-11-10T00:37:04Z", "type": "response_item",
            "payload": {"type": "function_call_output", "call_id": "call-b", "output": "{\"accepted\":true}"}
        });
        assert!(apply(&mut state, ack_b));
        assert_eq!(state.pending_async_input.pending().len(), 3);

        let missing_ack_call = async_call("call-c-missing", 1);
        assert!(apply(&mut state, missing_ack_call));
        let missing_ack = serde_json::json!({
            "timestamp": "2026-11-10T00:37:05Z", "type": "response_item",
            "payload": {"type": "function_call_output", "call_id": "call-c-missing"}
        });
        assert!(apply(&mut state, missing_ack));
        let false_ack_call = async_call("call-d-false", 1);
        assert!(apply(&mut state, false_ack_call));
        let false_ack = serde_json::json!({
            "timestamp": "2026-11-10T00:37:06Z", "type": "response_item",
            "payload": {"type": "function_call_output", "call_id": "call-d-false", "output": "{\"accepted\":false}"}
        });
        assert!(apply(&mut state, false_ack));
        let malformed_ack_call = async_call("call-e-malformed", 1);
        assert!(apply(&mut state, malformed_ack_call));
        let malformed_ack = serde_json::json!({
            "timestamp": "2026-11-10T00:37:06Z", "type": "response_item",
            "payload": {"type": "function_call_output", "call_id": "call-e-malformed", "output": "not-json"}
        });
        assert!(apply(&mut state, malformed_ack));
        assert_eq!(state.pending_async_input.pending().len(), 3);

        let complete = serde_json::json!({
            "timestamp": "2026-11-10T00:37:07Z", "type": "event_msg",
            "payload": {"type": "task_complete", "turn_id": "turn-a"}
        });
        assert!(apply(&mut state, complete));
        assert_eq!(state.pending_async_input.pending().len(), 3);
        assert!(!state.is_waiting_input());
        let next_turn = serde_json::json!({
            "timestamp": "2026-11-10T00:38:00Z", "type": "event_msg",
            "payload": {"type": "task_started", "turn_id": "turn-b"}
        });
        assert!(apply(&mut state, next_turn));
        assert!(!state.is_waiting_input());

        assert!(apply(
            &mut state,
            reply(
                vec![reply_item("call-b", 0), reply_item("call-a", 1)],
                "user",
                ""
            )
        ));
        assert_eq!(state.pending_async_input.pending().len(), 1);
        assert!(!state.is_waiting_input());
        assert!(apply(
            &mut state,
            reply(vec![reply_item("call-b", 1)], "user", "")
        ));
        assert!(state.pending_async_input.is_empty());
        assert!(!state.is_waiting_input());
        let retained = format!("{:?}", state.pending_async_input);
        assert!(!retained.contains("private-question"));
        assert!(!retained.contains("private-answer"));
    }

    #[test]
    fn incomplete_rollout_migration_retains_cached_waiting_and_count_hints() {
        let mut event = sample_event("recovered-working", 2);
        event.payload.phase = Some(AgentPhase::Working);
        let mut cached = EventStore::load(None)
            .apply(sample_event("cached-waiting", 1))
            .unwrap()
            .agents
            .remove(0);
        cached.key = event.key();
        cached.phase = AgentPhase::WaitingInput;
        preserve_cached_attention_hint(&mut event, Some(&cached), 0);
        assert_eq!(event.payload.phase, Some(AgentPhase::Working));
        assert_eq!(event.payload.input_attention.unwrap().pending_count, 1);

        let mut event_with_count = sample_event("recovered-count", 3);
        let mut cached_count = cached;
        cached_count.input_attention = Some(InputAttentionPayload { pending_count: 35 });
        cached_count.phase = AgentPhase::Working;
        preserve_cached_attention_hint(&mut event_with_count, Some(&cached_count), 0);
        assert_eq!(
            event_with_count
                .payload
                .input_attention
                .unwrap()
                .pending_count,
            35
        );

        let mut event_with_residual = sample_event("recovered-count-with-residual", 4);
        preserve_cached_attention_hint(&mut event_with_residual, Some(&cached_count), 2);
        assert_eq!(
            event_with_residual
                .payload
                .input_attention
                .unwrap()
                .pending_count,
            33
        );

        let mut exact_answered = sample_event("recovered-exact-answer", 5);
        let mut exact_cache = cached_count.clone();
        exact_cache.input_attention = Some(InputAttentionPayload { pending_count: 2 });
        preserve_cached_attention_hint(&mut exact_answered, Some(&exact_cache), 2);
        assert_eq!(exact_answered.payload.input_attention, None);

        let mut synchronous_wait = sample_event("recovered-sync-wait", 6);
        let mut sync_cache = cached_count.clone();
        sync_cache.input_attention = None;
        sync_cache.phase = AgentPhase::WaitingInput;
        preserve_cached_attention_hint(&mut synchronous_wait, Some(&sync_cache), 2);
        assert_eq!(
            synchronous_wait
                .payload
                .input_attention
                .unwrap()
                .pending_count,
            1
        );

        let mut unconfirmed = RolloutState::default();
        let call = serde_json::json!({"type":"response_item","payload":{
            "type":"function_call","name":"request_user_input_async","call_id":"unconfirmed-hint-call",
            "arguments":"{\"questions\":[{}]}"}});
        apply_rollout_record(&call.to_string(), &mut unconfirmed);
        let items = serde_json::json!([{"questionItemId":serde_json::json!(
            ["request_user_input_async","unconfirmed-hint-call",0]).to_string(),
            "question":"q","answer":"a"}]);
        let reply = serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user",
            "content":[{"type":"input_text","text":format!("<send_user_message_question_reply>{items}</send_user_message_question_reply>")}]}});
        apply_rollout_record(&reply.to_string(), &mut unconfirmed);
        assert!(unconfirmed.resolved_async_items.is_empty());
        let mut unconfirmed_hint = sample_event("unconfirmed-hint-remains", 7);
        preserve_cached_attention_hint(
            &mut unconfirmed_hint,
            Some(&cached_count),
            unconfirmed.resolved_async_items.len(),
        );
        assert_eq!(
            unconfirmed_hint
                .payload
                .input_attention
                .unwrap()
                .pending_count,
            35
        );
    }

    #[test]
    fn working_root_uses_typed_task_started_timestamp() {
        let directory = temp_registry("codex-working-start");
        let sessions = directory
            .join("sessions")
            .join("2026")
            .join("07")
            .join("19");
        fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("rollout.jsonl");
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let connection = discovery_database(&database);
        let now = Utc::now();
        let started_at = (now - chrono::Duration::minutes(17)).to_rfc3339();
        fs::write(
            &rollout,
            format!(
                "{{\"timestamp\":\"{started_at}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"task_started\",\"turn_id\":\"turn-1\"}}}}\n"
            ),
        )
        .unwrap();
        connection
            .execute(
                "INSERT INTO threads \
                 (id, cwd, rollout_path, updated_at, updated_at_ms, archived) \
                 VALUES (?1, ?2, ?3, ?4, ?5, 0)",
                rusqlite::params![
                    "thread-working-start",
                    r"C:\Projects\PetCrew",
                    rollout.to_string_lossy(),
                    now.timestamp(),
                    now.timestamp_millis()
                ],
            )
            .unwrap();

        let scan = discover_codex_tasks(&database, &index, now).unwrap();

        assert_eq!(scan.events.len(), 1);
        assert_eq!(scan.events[0].payload.phase, Some(AgentPhase::Working));
        assert_eq!(
            scan.events[0].payload.started_at.as_deref(),
            Some(started_at.as_str())
        );
        drop(connection);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn activity_updates_preserve_turn_start() {
        let mut store = EventStore::load(None);
        let mut started = sample_event("started-with-clock", 1);
        started.event_type = EventType::Started;
        started.payload.progress = None;
        started.payload.started_at = None;
        let first = store.apply(started).unwrap();
        let started_at = first.agents[0].started_at.clone();

        let mut activity = sample_event("later-activity", 2);
        activity.occurred_at = "2026-07-17T16:05:00+03:00".to_string();
        activity.payload.started_at = None;
        let updated = store.apply(activity).unwrap();

        assert_eq!(updated.agents[0].started_at, started_at);
    }

    #[test]
    fn recovered_placeholder_can_refresh_at_same_database_sequence() {
        let mut store = EventStore::load(None);
        let updated_at_ms = Utc::now().timestamp_millis();
        let waiting = discovered_event(
            "thread-refresh",
            "thread-refresh",
            None,
            r"C:\Projects\PetCrew",
            "PetCrew",
            "Ждёт ответа",
            AgentPhase::WaitingInput,
            updated_at_ms,
            false,
        )
        .unwrap();
        store.apply(waiting).unwrap();
        let working = discovered_event(
            "thread-refresh",
            "thread-refresh",
            None,
            r"C:\Projects\PetCrew",
            "PetCrew",
            "Продолжает работу",
            AgentPhase::Working,
            updated_at_ms,
            false,
        )
        .unwrap();

        let snapshot = store.apply(working).unwrap();

        assert_eq!(snapshot.agents[0].phase, AgentPhase::Working);
        assert_eq!(snapshot.agents[0].current_action, "Продолжает работу");
    }

    #[test]
    fn recovered_completed_refresh_preserves_acknowledgement() {
        let mut store = EventStore::load(None);
        let updated_at_ms = Utc::now().timestamp_millis();
        let completed = discovered_event(
            "thread-completed",
            "thread-completed",
            None,
            r"C:\Projects\PetCrew",
            "PetCrew",
            "Работа закончена",
            AgentPhase::Completed,
            updated_at_ms,
            false,
        )
        .unwrap();
        let same_turn_started_at = (DateTime::<Utc>::from_timestamp_millis(updated_at_ms).unwrap()
            - chrono::Duration::minutes(1))
        .to_rfc3339();
        let mut completed = completed;
        completed.payload.started_at = Some(same_turn_started_at.clone());
        let key = completed.key();
        let initial = store.apply(completed).unwrap();
        assert!(initial.agents[0].unread);
        store.acknowledge(&key).unwrap();

        let refreshed = discovered_event(
            "thread-completed",
            "thread-completed",
            None,
            r"C:\Projects\PetCrew",
            "PetCrew",
            "Уточнённый результат",
            AgentPhase::Completed,
            updated_at_ms,
            false,
        )
        .unwrap();
        let mut refreshed = refreshed;
        refreshed.payload.started_at = Some(same_turn_started_at);
        let snapshot = store.apply(refreshed).unwrap();

        assert!(!snapshot.agents[0].unread);
        assert_eq!(snapshot.agents[0].current_action, "Уточнённый результат");
    }

    #[test]
    fn recovered_new_completion_becomes_unread_when_working_sample_was_missed() {
        let mut store = EventStore::load(None);
        let older_completed_at = DateTime::parse_from_rfc3339("2026-07-19T12:00:00Z")
            .unwrap()
            .timestamp_millis();
        let mut older = discovered_event(
            "thread-missed-working",
            "thread-missed-working",
            None,
            r"C:\Projects\PetCrew",
            "PetCrew",
            "Старый результат",
            AgentPhase::Completed,
            older_completed_at,
            false,
        )
        .unwrap();
        older.payload.started_at = Some("2026-07-19T11:55:00Z".to_string());
        let key = older.key();
        store.apply(older).unwrap();
        store.acknowledge(&key).unwrap();

        let newer_completed_at = DateTime::parse_from_rfc3339("2026-07-19T12:10:00Z")
            .unwrap()
            .timestamp_millis();
        let mut newer = discovered_event(
            "thread-missed-working",
            "thread-missed-working",
            None,
            r"C:\Projects\PetCrew",
            "PetCrew",
            "Новый результат",
            AgentPhase::Completed,
            newer_completed_at,
            false,
        )
        .unwrap();
        newer.payload.started_at = None;

        let snapshot = store.apply(newer).unwrap();

        assert_eq!(snapshot.agents.len(), 1);
        assert_eq!(snapshot.agents[0].phase, AgentPhase::Completed);
        assert!(snapshot.agents[0].unread);
        assert_eq!(
            snapshot.agents[0].result.as_deref(),
            Some("Новый результат")
        );
        assert_eq!(
            snapshot.agents[0].started_at.as_deref(),
            Some("2026-07-19T12:10:00+00:00")
        );
    }

    #[test]
    fn recovered_working_refresh_cannot_move_the_turn_start_backwards() {
        let mut store = EventStore::load(None);
        let first_updated_at = DateTime::parse_from_rfc3339("2026-07-19T12:06:00Z")
            .unwrap()
            .timestamp_millis();
        let mut first = discovered_event(
            "thread-stable-clock",
            "thread-stable-clock",
            None,
            r"C:\Projects\PetCrew",
            "PetCrew",
            "Работает",
            AgentPhase::Working,
            first_updated_at,
            false,
        )
        .unwrap();
        first.payload.started_at = Some("2026-07-19T12:05:00Z".to_string());
        store.apply(first).unwrap();

        let next_updated_at = DateTime::parse_from_rfc3339("2026-07-19T12:07:00Z")
            .unwrap()
            .timestamp_millis();
        let mut stale_refresh = discovered_event(
            "thread-stable-clock",
            "thread-stable-clock",
            None,
            r"C:\Projects\PetCrew",
            "PetCrew",
            "Продолжает работу",
            AgentPhase::Working,
            next_updated_at,
            false,
        )
        .unwrap();
        stale_refresh.payload.started_at = Some("2026-07-19T11:00:00Z".to_string());

        let snapshot = store.apply(stale_refresh).unwrap();

        assert_eq!(snapshot.agents[0].phase, AgentPhase::Working);
        assert_eq!(
            snapshot.agents[0].started_at.as_deref(),
            Some("2026-07-19T12:05:00Z")
        );
    }

    #[test]
    fn latest_task_complete_wins_when_its_start_fell_outside_the_tail() {
        let directory = temp_registry("codex-rollout-missing-start");
        let sessions = directory.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("rollout.jsonl");
        fs::write(
            &rollout,
            concat!(
                "{\"timestamp\":\"2026-07-19T12:00:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"older-turn\"}}\n",
                "{\"timestamp\":\"2026-07-19T12:10:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"newer-turn\"}}\n"
            ),
        )
        .unwrap();

        let state = rollout_state(&rollout, &sessions).unwrap();

        assert_eq!(state.is_working(), Some(false));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn active_rollout_survives_when_task_started_falls_outside_the_tail() {
        use std::io::Write as _;

        let directory = temp_registry("codex-rollout-active-beyond-tail");
        let sessions = directory.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("rollout.jsonl");
        let started_at = "2026-07-19T12:00:00Z";
        let start = format!(
            "{{\"timestamp\":\"{started_at}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"task_started\",\"turn_id\":\"long-turn\"}}}}\n"
        );
        let filler = format!(
            "{{\"type\":\"response_item\",\"payload\":{{\"type\":\"reasoning\",\"data\":\"{}\"}}}}\n",
            "x".repeat(MAX_ROLLOUT_TAIL_BYTES as usize + 1024)
        );
        fs::write(&rollout, format!("{start}{filler}")).unwrap();

        let initial = rollout_state(&rollout, &sessions).unwrap();
        assert_eq!(initial.is_working(), Some(true));
        assert_eq!(initial.started_at.as_deref(), Some(started_at));

        let activity = concat!(
            "{\"timestamp\":\"2026-07-19T12:10:00Z\",\"type\":\"event_msg\",",
            "\"payload\":{\"type\":\"agent_message\",\"message\":\"Продолжает проверку\"}}\n"
        );
        fs::OpenOptions::new()
            .append(true)
            .open(&rollout)
            .unwrap()
            .write_all(activity.as_bytes())
            .unwrap();

        let refreshed = rollout_state(&rollout, &sessions).unwrap();
        assert_eq!(refreshed.is_working(), Some(true));
        assert_eq!(refreshed.started_at.as_deref(), Some(started_at));
        assert_eq!(
            refreshed.last_message.as_deref(),
            Some("Продолжает проверку")
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn recovered_retention_keeps_recent_results_and_graces_missing_active_cards() {
        let mut store = EventStore::load(None);
        let now = Utc::now();
        let recent_completed = discovered_event(
            "thread-recent-result",
            "thread-recent-result",
            None,
            r"C:\Projects\PetCrew",
            "Недавний результат",
            "Готово",
            AgentPhase::Completed,
            (now - chrono::Duration::minutes(CODEX_DISCOVERY_TTL_MINUTES + 1)).timestamp_millis(),
            false,
        )
        .unwrap();
        let recent_key = recent_completed.key();
        store.apply(recent_completed).unwrap();

        let stale_completed = discovered_event(
            "thread-stale-result",
            "thread-stale-result",
            None,
            r"C:\Projects\PetCrew",
            "Старый результат",
            "Готово",
            AgentPhase::Completed,
            (now - chrono::Duration::hours(TERMINAL_REGISTRY_TTL_HOURS + 1)).timestamp_millis(),
            false,
        )
        .unwrap();
        let stale_key = stale_completed.key();
        store.apply(stale_completed).unwrap();

        let inactive_working = discovered_event(
            "thread-inactive-work",
            "thread-inactive-work",
            None,
            r"C:\Projects\PetCrew",
            "Старая работа",
            "Работает",
            AgentPhase::Working,
            (now - chrono::Duration::minutes(CODEX_DISCOVERY_TTL_MINUTES + 1)).timestamp_millis(),
            false,
        )
        .unwrap();
        let working_key = inactive_working.key();
        store.apply(inactive_working).unwrap();

        let changed = store.retain_recovered(&HashSet::new(), now);
        let snapshot = store.snapshot();
        let keys = snapshot
            .agents
            .iter()
            .map(|agent| agent.key.as_str())
            .collect::<HashSet<_>>();

        assert!(changed);
        assert!(keys.contains(recent_key.as_str()));
        assert!(!keys.contains(stale_key.as_str()));
        assert!(keys.contains(working_key.as_str()));

        let expired_missing =
            now + chrono::Duration::seconds(CODEX_DISCOVERY_MISSING_GRACE_SECONDS + 1);
        assert!(store.retain_recovered(&HashSet::new(), expired_missing));
        assert!(!store.agents.contains_key(&working_key));
    }

    #[test]
    fn rediscovery_resets_the_missing_active_card_grace() {
        let mut store = EventStore::load(None);
        let now = Utc::now();
        let working = discovered_event(
            "thread-transient-gap",
            "thread-transient-gap",
            None,
            r"C:\Projects\PetCrew",
            "PetCrew",
            "Работает",
            AgentPhase::Working,
            now.timestamp_millis(),
            false,
        )
        .unwrap();
        let key = working.key();
        store.apply(working).unwrap();

        assert!(!store.retain_recovered(&HashSet::new(), now));
        assert!(store.agents.contains_key(&key));

        let present_at = now + chrono::Duration::seconds(CODEX_DISCOVERY_MISSING_GRACE_SECONDS - 1);
        assert!(!store.retain_recovered(&HashSet::from([key.clone()]), present_at));

        let missing_again =
            now + chrono::Duration::seconds(CODEX_DISCOVERY_MISSING_GRACE_SECONDS + 1);
        assert!(!store.retain_recovered(&HashSet::new(), missing_again));
        assert!(store.agents.contains_key(&key));

        let finally_expired =
            missing_again + chrono::Duration::seconds(CODEX_DISCOVERY_MISSING_GRACE_SECONDS + 1);
        assert!(store.retain_recovered(&HashSet::new(), finally_expired));
        assert!(!store.agents.contains_key(&key));
    }

    #[test]
    fn excludes_internal_guardian_but_keeps_user_visible_delegated_root() {
        assert_eq!(safe_assistant_status(r#"{"outcome":"allow"}"#), None);
        assert_eq!(
            safe_assistant_status("Проверяет данные"),
            Some("Проверяет данные".to_string())
        );

        let directory = temp_registry("codex-guardian");
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let connection = discovery_database(&database);
        let now = Utc::now();
        connection
            .execute(
                "INSERT INTO threads \
                 (id, cwd, updated_at, updated_at_ms, archived, thread_source, source) \
                 VALUES (?1, ?2, ?3, ?4, 0, 'subagent', \
                         '{\"subagent\":{\"other\":\"guardian\"}}')",
                rusqlite::params![
                    "guardian-thread",
                    r"C:\Projects\PetCrew",
                    now.timestamp(),
                    now.timestamp_millis()
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO threads \
                 (id, cwd, updated_at, updated_at_ms, archived, thread_source, source) \
                 VALUES (?1, ?2, ?3, ?4, 0, 'subagent', 'vscode')",
                rusqlite::params![
                    "delegated-user-thread",
                    r"C:\Projects\PetCrew",
                    now.timestamp(),
                    now.timestamp_millis()
                ],
            )
            .unwrap();

        let scan = discover_codex_tasks(&database, &index, now).unwrap();

        assert_eq!(scan.events.len(), 1);
        assert!(scan.events[0]
            .session_id
            .contains(&opaque_digest("delegated-user-thread")));
        drop(connection);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn validates_only_canonical_codex_thread_ids() {
        assert!(valid_codex_thread_id(
            "018f0000-0000-7000-8000-000000000001"
        ));
        assert!(!valid_codex_thread_id("../../settings"));
        assert!(!valid_codex_thread_id(
            "018f0000-0000-7000-8000-00000000000Z"
        ));
    }

    #[test]
    fn constructs_only_a_fixed_opencode_project_uri_for_an_existing_directory() {
        let directory = temp_registry("opencode-navigation target");
        let uri = opencode_project_uri(directory.to_str().unwrap()).unwrap();
        assert!(uri.starts_with("opencode://open-project?directory="));
        assert!(uri.contains("opencode-navigation+target"));
        assert!(!uri.contains(' '));
        assert_eq!(
            opencode_project_uri(r"C:\definitely-missing-petcrew-project"),
            Err("invalid_opencode_directory")
        );
        assert_eq!(
            opencode_project_uri(r"..\relative"),
            Err("invalid_opencode_directory")
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn resolves_only_the_standard_existing_opencode_desktop_executable() {
        let local_app_data = temp_registry("opencode-desktop-path");
        assert_eq!(
            opencode_desktop_executable(&local_app_data),
            Err("opencode_desktop_not_found")
        );

        let executable = local_app_data
            .join("Programs")
            .join("@opencode-aidesktop")
            .join("OpenCode.exe");
        fs::create_dir_all(executable.parent().unwrap()).unwrap();
        fs::write(&executable, b"test").unwrap();
        assert_eq!(
            opencode_desktop_executable(&local_app_data).unwrap(),
            executable
        );
        fs::remove_dir_all(local_app_data).unwrap();
    }

    #[cfg(windows)]
    fn fake_opencode_launcher(directory: &Path) -> PathBuf {
        let executable = directory.join("fake-opencode.cmd");
        fs::write(
            &executable,
            "@echo off\r\necho %*>>\"%~dp0launches.log\"\r\nif exist \"%~dp0warm.marker\" exit /b 0\r\ntype nul > \"%~dp0warm.marker\"\r\nping 127.0.0.1 -n 3 > nul\r\n",
        )
        .unwrap();
        executable
    }

    #[cfg(windows)]
    fn fake_opencode_launch_count(directory: &Path) -> usize {
        fs::read_to_string(directory.join("launches.log"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn warm_opencode_navigation_dispatches_once() {
        let directory = temp_registry("opencode-warm-navigation");
        let executable = fake_opencode_launcher(&directory);

        launch_opencode_uri(
            &executable,
            "opencode://open-project?directory=C%3A%5CProjects%5CPetCrew",
            true,
            Duration::from_millis(50),
        )
        .await
        .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            while fake_opencode_launch_count(&directory) == 0 {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("warm OpenCode launch was not observable within two seconds");
        assert_eq!(fake_opencode_launch_count(&directory), 1);
        tokio::time::sleep(Duration::from_secs(3)).await;
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn cold_opencode_navigation_replays_once_after_startup() {
        let directory = temp_registry("opencode-cold-navigation");
        let executable = fake_opencode_launcher(&directory);

        launch_opencode_uri(
            &executable,
            "opencode://open-project?directory=C%3A%5CProjects%5CPetCrew",
            false,
            Duration::from_millis(100),
        )
        .await
        .unwrap();
        // cmd.exe startup can exceed 200 ms on a busy Windows host even though the
        // replay has already been spawned. Give the observable log a bounded margin.
        tokio::time::sleep(Duration::from_secs(1)).await;

        assert_eq!(fake_opencode_launch_count(&directory), 2);
        tokio::time::sleep(Duration::from_secs(3)).await;
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn detects_only_an_exact_running_executable_path() {
        assert!(exact_process_running(&std::env::current_exe().unwrap()).unwrap());
        let directory = temp_registry("opencode-process-probe");
        let missing = directory.join("OpenCode.exe");
        assert!(!exact_process_running(&missing).unwrap());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn derives_opencode_project_label_from_directory_name() {
        assert_eq!(
            opencode_project_label(Path::new(r"C:\Projects\PetCrew")),
            Ok("PetCrew".to_string())
        );
    }

    #[test]
    fn matches_exact_or_avatar_prefixed_opencode_project_name() {
        assert!(accessible_project_name_matches("PetCrew", "PetCrew"));
        assert!(accessible_project_name_matches(
            "К Конкуренты",
            "Конкуренты"
        ));
        assert!(!accessible_project_name_matches("OtherPetCrew", "PetCrew"));
        assert!(!accessible_project_name_matches("PetCrew copy", "PetCrew"));
    }

    #[test]
    fn cache_does_not_persist_navigation_target() {
        let directory = temp_registry("navigation-cache");
        let cache_path = directory.join("hub-cache.json");
        let mut store = EventStore::load(Some(cache_path.clone()));
        let event = discovered_event(
            "018f0000-0000-7000-8000-000000000001",
            "018f0000-0000-7000-8000-000000000001",
            None,
            r"C:\Projects\PetCrew",
            "PetCrew",
            "Ждёт ответа",
            AgentPhase::WaitingInput,
            Utc::now().timestamp_millis(),
            false,
        )
        .unwrap();
        let snapshot = store.apply(event).unwrap();

        assert!(snapshot.agents[0].navigation.is_some());
        let cached: CacheFile = serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
        assert!(cached.agents[0].navigation.is_none());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn recovered_bootstrap_cards_restore_navigation_after_cache_reload() {
        let directory = temp_registry("bootstrap-navigation-cache");
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let cache_path = directory.join("hub-cache.json");
        let connection = discovery_database(&database);
        let now = Utc::now();
        for id in ["parent-thread", "child-thread"] {
            connection
                .execute(
                    "INSERT INTO threads (id, cwd, updated_at, updated_at_ms, archived) \
                     VALUES (?1, ?2, ?3, ?4, 0)",
                    rusqlite::params![
                        id,
                        r"C:\Projects\PetCrew",
                        now.timestamp(),
                        now.timestamp_millis()
                    ],
                )
                .unwrap();
        }
        connection
            .execute(
                "INSERT INTO thread_spawn_edges \
                 (parent_thread_id, child_thread_id, status) VALUES (?1, ?2, 'open')",
                rusqlite::params!["parent-thread", "child-thread"],
            )
            .unwrap();
        drop(connection);

        let first_store = SharedStore(Arc::new(Mutex::new(EventStore::load(Some(
            cache_path.clone(),
        )))));
        let first = import_codex_tasks(&database, &index, &first_store, now).unwrap();
        assert_eq!(first.agents.len(), 1);
        assert!(first.agents.iter().all(|agent| agent.navigation.is_some()));
        assert_eq!(first_store.0.lock().unwrap().persist_write_count, 1);
        let replay_count = first_store.0.lock().unwrap().seen_event_ids.len();
        drop(first_store);

        let reloaded = SharedStore(Arc::new(Mutex::new(EventStore::load(Some(
            cache_path.clone(),
        )))));
        assert!(reloaded
            .0
            .lock()
            .unwrap()
            .snapshot()
            .agents
            .iter()
            .all(|agent| agent.navigation.is_none()));
        let restored = import_codex_tasks(&database, &index, &reloaded, now).unwrap();
        assert_eq!(restored.agents.len(), 1);
        assert!(restored
            .agents
            .iter()
            .all(|agent| agent.navigation.is_some()));
        assert_eq!(reloaded.0.lock().unwrap().persist_write_count, 1);
        assert_eq!(
            reloaded.0.lock().unwrap().seen_event_ids.len(),
            replay_count
        );
        drop(reloaded);

        let persisted = EventStore::load(Some(cache_path));
        assert!(persisted
            .snapshot()
            .agents
            .iter()
            .all(|agent| agent.navigation.is_none()));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn authoritative_hook_replaces_recovered_root_placeholder() {
        let mut store = EventStore::load(None);
        let now = Utc::now();
        let bootstrap = discovered_event(
            "thread-real",
            "thread-real",
            None,
            r"C:\Projects\PetCrew",
            "PetCrew",
            "Недавно активна в Codex",
            AgentPhase::Working,
            now.timestamp_millis(),
            false,
        )
        .unwrap();
        store.apply(bootstrap).unwrap();

        let mut hook = sample_event("real-hook", 1);
        hook.provider = Provider::Codex;
        hook.session_id = format!("session:{}", opaque_digest("thread-real"));
        hook.agent_id = format!("turn:{}", opaque_digest("turn-real"));
        hook.occurred_at = now.to_rfc3339();
        let snapshot = store.apply(hook).unwrap();

        assert_eq!(snapshot.agents.len(), 1);
        assert!(snapshot.agents[0].agent_id.starts_with("turn:"));
    }

    #[test]
    fn recovered_codex_navigation_restores_a_terminal_hook_card() {
        let mut store = EventStore::load(None);
        let now = Utc::now();
        let session_id = format!("session:{}", opaque_digest("thread-finished"));

        let mut completed = completed_event(1, true);
        completed.provider = Provider::Codex;
        completed.session_id = session_id;
        completed.agent_id = format!("turn:{}", opaque_digest("turn-finished"));
        completed.payload.navigation = None;
        store.apply(completed).unwrap();

        let recovered = discovered_event(
            "thread-finished",
            "thread-finished",
            None,
            r"C:\Projects\PetCrew",
            "PetCrew",
            "Закончил работу",
            AgentPhase::Completed,
            now.timestamp_millis(),
            false,
        )
        .unwrap();

        assert_eq!(store.merge_recovered_navigation(&recovered), Some(true));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.agents.len(), 1);
        assert_eq!(snapshot.agents[0].phase, AgentPhase::Completed);
        assert_eq!(
            snapshot.agents[0].navigation.as_ref().unwrap().target,
            "thread-finished"
        );
    }

    #[test]
    fn recovered_navigation_probe_cannot_delete_an_unmatched_recovered_card() {
        let mut store = EventStore::load(None);
        let recovered = discovered_event(
            "thread-unmatched",
            "thread-unmatched",
            None,
            r"C:\Projects\PetCrew",
            "PetCrew",
            "Работает",
            AgentPhase::Working,
            Utc::now().timestamp_millis(),
            false,
        )
        .unwrap();
        let key = recovered.key();
        store.apply(recovered.clone()).unwrap();

        assert_eq!(store.merge_recovered_navigation(&recovered), None);
        assert!(store.agents.contains_key(&key));
        assert!(matches!(store.apply(recovered), Err(ApplyError::Replay)));
        assert!(store.agents.contains_key(&key));
    }

    #[tokio::test]
    async fn http_endpoint_requires_bearer_and_accepts_valid_event() {
        let state = HttpState {
            token: Arc::new("test-token".to_string()),
            store: SharedStore(Arc::new(Mutex::new(EventStore::load(None)))),
            codex_sources: None,
            archive_path: None,
            emitter: None,
            completion_notifier: test_notifier(),
        };
        let router = build_router(state);
        let body = serde_json::to_vec(&sample_event("event-http", 1)).unwrap();

        let unauthorized = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/events")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let accepted = router
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/events")
                    .header(CONTENT_TYPE, "application/json")
                    .header(AUTHORIZATION, "Bearer test-token")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(accepted.status(), StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn snapshot_endpoint_requires_bearer_and_returns_complete_state() {
        let shared = SharedStore(Arc::new(Mutex::new(EventStore::load(None))));
        shared
            .0
            .lock()
            .unwrap()
            .apply(sample_event("snapshot-event", 1))
            .unwrap();
        let state = HttpState {
            token: Arc::new("test-token".to_string()),
            store: shared,
            codex_sources: None,
            archive_path: None,
            emitter: None,
            completion_notifier: test_notifier(),
        };
        let router = build_router(state);

        let unauthorized = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/v1/snapshot")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let response = router
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/v1/snapshot")
                    .header(AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let snapshot: HubSnapshot = serde_json::from_slice(&body).unwrap();
        assert_eq!(snapshot.revision, 1);
        assert_eq!(snapshot.agents.len(), 1);
    }

    #[tokio::test]
    async fn acknowledgement_endpoint_updates_only_local_snapshot_state() {
        let shared = SharedStore(Arc::new(Mutex::new(EventStore::load(None))));
        let key = {
            let snapshot = shared
                .0
                .lock()
                .unwrap()
                .apply(completed_event(7, true))
                .unwrap();
            snapshot.agents[0].key.clone()
        };
        let state = HttpState {
            token: Arc::new("test-token".to_string()),
            store: shared,
            codex_sources: None,
            archive_path: None,
            emitter: None,
            completion_notifier: test_notifier(),
        };
        let response = build_router(state)
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/acknowledgements")
                    .header(CONTENT_TYPE, "application/json")
                    .header(AUTHORIZATION, "Bearer test-token")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({ "key": key })).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let snapshot: HubSnapshot = serde_json::from_slice(&body).unwrap();
        assert!(!snapshot.agents[0].unread);
        assert!(snapshot.agents[0].phase.is_terminal());
    }

    #[tokio::test]
    async fn snapshot_sse_replays_current_revision_and_then_streams_changes() {
        let shared = SharedStore(Arc::new(Mutex::new(EventStore::load(None))));
        let notifier = test_notifier();
        let emitter_notifier = notifier.clone();
        let state = HttpState {
            token: Arc::new("test-token".to_string()),
            store: shared,
            codex_sources: None,
            archive_path: None,
            emitter: Some(Arc::new(move |snapshot| {
                let _ = emitter_notifier.send(snapshot.revision);
            })),
            completion_notifier: notifier,
        };
        let router = build_router(state);

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/v1/snapshots/stream?after=0")
                    .header(AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body().into_data_stream();
        let chunk_task = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(2), body.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
        });
        tokio::task::yield_now().await;

        let event = sample_event("snapshot-sse", 1);
        let accepted = router
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/events")
                    .header(CONTENT_TYPE, "application/json")
                    .header(AUTHORIZATION, "Bearer test-token")
                    .body(Body::from(serde_json::to_vec(&event).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(accepted.status(), StatusCode::ACCEPTED);

        let text = String::from_utf8(chunk_task.await.unwrap().to_vec()).unwrap();
        assert!(text.contains("event: snapshot"));
        assert!(text.contains("id: 1"));
        assert!(text.contains("Проверить local hub"));
    }

    #[tokio::test]
    async fn completion_inbox_requires_bearer_and_returns_only_sanitary_records() {
        let shared = SharedStore(Arc::new(Mutex::new(EventStore::load(None))));
        let digest = "8".repeat(64);
        shared
            .0
            .lock()
            .unwrap()
            .apply(recent_opencode_completion("completion-http", &digest))
            .unwrap();
        let state = HttpState {
            token: Arc::new("test-token".to_string()),
            store: shared,
            codex_sources: None,
            archive_path: None,
            emitter: None,
            completion_notifier: test_notifier(),
        };
        let router = build_router(state);

        let unauthorized = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/v1/completions?after=0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let response = router
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/v1/completions?after=0")
                    .header(AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let record = &json["completions"][0];
        assert_eq!(record["session_id"], format!("session:{digest}"));
        for forbidden in [
            "task",
            "project",
            "path",
            "result",
            "summary",
            "progress",
            "navigation",
            "change_summary",
        ] {
            assert!(record.get(forbidden).is_none(), "{forbidden}");
        }
    }

    #[tokio::test]
    async fn monitor_reset_endpoint_requires_bearer_and_preserves_completion_inbox() {
        let shared = SharedStore(Arc::new(Mutex::new(EventStore::load(None))));
        shared
            .0
            .lock()
            .unwrap()
            .apply(recent_opencode_completion(
                "monitor-reset-http",
                &"9".repeat(64),
            ))
            .unwrap();
        let state = HttpState {
            store: shared.clone(),
            ..test_http_state()
        };
        let router = build_router(state);

        let unauthorized = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/monitor/reset")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let response = router
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/monitor/reset")
                    .header(AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let snapshot: HubSnapshot = serde_json::from_slice(&body).unwrap();
        assert!(snapshot.agents.is_empty());
        assert_eq!(
            shared
                .0
                .lock()
                .unwrap()
                .completion_inbox(0)
                .completions
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn completion_sse_stream_receives_the_existing_accepted_event_path() {
        let shared = SharedStore(Arc::new(Mutex::new(EventStore::load(None))));
        let notifier = test_notifier();
        let emitter_notifier = notifier.clone();
        let state = HttpState {
            token: Arc::new("test-token".to_string()),
            store: shared,
            codex_sources: None,
            archive_path: None,
            emitter: Some(Arc::new(move |snapshot| {
                let _ = emitter_notifier.send(snapshot.revision);
            })),
            completion_notifier: notifier,
        };
        let router = build_router(state);
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/v1/completions/stream?after=0")
                    .header(AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(CONTENT_TYPE).unwrap(),
            "text/event-stream"
        );
        let mut body = response.into_body().into_data_stream();
        let chunk_task = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(2), body.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
        });
        tokio::task::yield_now().await;

        let digest = "9".repeat(64);
        let event = recent_opencode_completion("completion-sse", &digest);
        let accepted = router
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/events")
                    .header(CONTENT_TYPE, "application/json")
                    .header(AUTHORIZATION, "Bearer test-token")
                    .body(Body::from(serde_json::to_vec(&event).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(accepted.status(), StatusCode::ACCEPTED);

        let text = String::from_utf8(chunk_task.await.unwrap().to_vec()).unwrap();
        assert!(text.contains("event: completion"));
        assert!(text.contains(&format!("session:{digest}")));
        assert!(!text.contains("Готово 0"));
    }

    #[tokio::test]
    async fn http_endpoint_preserves_payload_limit_status() {
        let state = HttpState {
            token: Arc::new("test-token".to_string()),
            store: SharedStore(Arc::new(Mutex::new(EventStore::load(None)))),
            codex_sources: None,
            archive_path: None,
            emitter: None,
            completion_notifier: test_notifier(),
        };
        let response = build_router(state)
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/events")
                    .header(CONTENT_TYPE, "application/json")
                    .header(AUTHORIZATION, "Bearer test-token")
                    .body(Body::from(vec![b' '; MAX_BODY_BYTES + 1]))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn cors_allows_only_the_packaged_tauri_origin() {
        let state = HttpState {
            token: Arc::new("test-token".to_string()),
            store: SharedStore(Arc::new(Mutex::new(EventStore::load(None)))),
            codex_sources: None,
            archive_path: None,
            emitter: None,
            completion_notifier: test_notifier(),
        };
        let response = build_router(state)
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .uri("/v1/events")
                    .header("origin", "http://tauri.localhost")
                    .header("access-control-request-method", "POST")
                    .header(
                        "access-control-request-headers",
                        "authorization,content-type",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            response
                .headers()
                .get("access-control-allow-origin")
                .unwrap(),
            "http://tauri.localhost"
        );
    }

    #[test]
    fn is_guardian_thread_classifies_only_exact_metadata() {
        assert!(is_guardian_thread(
            Some("subagent"),
            Some(r#"{"subagent":{"other":"guardian"}}"#)
        ));
        assert!(is_guardian_thread(
            Some("guardian_review"),
            Some(r#"{"subagent":{"other":"guardian"}}"#)
        ));
        assert!(!is_guardian_thread(
            Some("subagent"),
            Some(r#"{"subagent":{"other":"vscode"}}"#)
        ));
        assert!(!is_guardian_thread(Some("subagent"), Some("vscode")));
        assert!(!is_guardian_thread(Some("subagent"), None));
        assert!(!is_guardian_thread(
            None,
            Some(r#"{"subagent":{"other":"guardian"}}"#)
        ));
        assert!(!is_guardian_thread(Some("subagent"), Some(r#"not json{"#)));
        assert!(!is_guardian_thread(
            Some("subagent"),
            Some(r#"{"other":"guardian"}"#)
        ));
        assert!(is_guardian_thread(
            Some("subagent"),
            Some(r#"{"subagent":{"other":"guardian","extra":"key"}}"#)
        ));
        assert!(is_guardian_thread(
            Some("subagent"),
            Some(r#" { "subagent" : { "other" : "guardian" } } "#)
        ));
    }

    #[test]
    fn combined_guardian_scan_preserves_exact_keys_and_navigation_targets() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE threads (
                    id TEXT PRIMARY KEY, thread_source TEXT, source TEXT, archived INTEGER
                 );
                 CREATE TABLE thread_spawn_edges(parent_thread_id TEXT, child_thread_id TEXT);",
            )
            .unwrap();
        let root = "018f0000-0000-7000-8000-0000000000d1";
        let guardian = "018f0000-0000-7000-8000-0000000000d2";
        let malformed_source = "018f0000-0000-7000-8000-0000000000d3";
        connection
            .execute("INSERT INTO threads VALUES(?1,NULL,NULL,0)", [root])
            .unwrap();
        connection
            .execute(
                "INSERT INTO threads VALUES(?1,'guardian_review',?2,0)",
                rusqlite::params![guardian, r#"{"subagent":{"other":"guardian"}}"#],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO threads VALUES(?1,'subagent','malformed-json',0)",
                [malformed_source],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO thread_spawn_edges VALUES('018f0000-0000-7000-8000-0000000000df',?1)",
                [guardian],
            )
            .unwrap();

        let (excluded, targets, used_combined) =
            collect_guardian_and_navigation_metadata(&connection).unwrap();
        let targets = targets.unwrap();
        assert!(used_combined);
        assert_eq!(targets.len(), 3);
        assert_eq!(
            targets.get(&opaque_digest(root)),
            Some(&Some(root.to_string()))
        );
        assert_eq!(targets.get(&opaque_digest(guardian)), Some(&None));
        assert_eq!(
            targets.get(&opaque_digest(malformed_source)),
            Some(&Some(malformed_source.to_string()))
        );
        assert!(excluded.contains(&recover_codex_root_key(guardian)));
        assert!(excluded.contains(&recover_codex_child_key(
            "018f0000-0000-7000-8000-0000000000df",
            guardian
        )));
        assert!(!excluded.contains(&recover_codex_root_key(malformed_source)));
    }

    #[test]
    fn combined_guardian_scan_falls_back_when_archive_or_rowid_is_missing() {
        let without_archive = Connection::open_in_memory().unwrap();
        without_archive
            .execute_batch(
                "CREATE TABLE threads (id TEXT, thread_source TEXT, source TEXT);
                 CREATE TABLE thread_spawn_edges(parent_thread_id TEXT, child_thread_id TEXT);",
            )
            .unwrap();
        without_archive
            .execute(
                "INSERT INTO threads VALUES('legacy-guardian','subagent',?1)",
                [r#"{"subagent":{"other":"guardian"}}"#],
            )
            .unwrap();
        let (excluded, targets, used_combined) =
            collect_guardian_and_navigation_metadata(&without_archive).unwrap();
        assert!(!used_combined);
        assert!(targets.is_none());
        assert!(excluded.contains(&recover_codex_root_key("legacy-guardian")));

        let without_rowid = Connection::open_in_memory().unwrap();
        without_rowid
            .execute_batch(
                "CREATE TABLE threads (id TEXT PRIMARY KEY, thread_source TEXT, source TEXT, archived INTEGER) WITHOUT ROWID;
                 CREATE TABLE thread_spawn_edges(parent_thread_id TEXT, child_thread_id TEXT);",
            )
            .unwrap();
        let (_, targets, used_combined) =
            collect_guardian_and_navigation_metadata(&without_rowid).unwrap();
        assert!(!used_combined);
        assert!(targets.is_none());

        let declared_rowid = Connection::open_in_memory().unwrap();
        declared_rowid
            .execute_batch(
                "CREATE TABLE threads (id TEXT, rowid TEXT, thread_source TEXT, source TEXT, archived INTEGER);
                 CREATE TABLE thread_spawn_edges(parent_thread_id TEXT, child_thread_id TEXT);",
            )
            .unwrap();
        declared_rowid
            .execute(
                "INSERT INTO threads VALUES('legacy-rowid-one','same','subagent',?1,0), \
                 ('legacy-rowid-two','same','guardian_review',?1,0)",
                [r#"{"subagent":{"other":"guardian"}}"#],
            )
            .unwrap();
        declared_rowid
            .execute(
                "INSERT INTO thread_spawn_edges VALUES('legacy-parent','legacy-rowid-one')",
                [],
            )
            .unwrap();
        let (excluded, targets, used_combined) =
            collect_guardian_and_navigation_metadata(&declared_rowid).unwrap();
        assert!(!used_combined);
        assert!(targets.is_none());
        assert!(excluded.contains(&recover_codex_root_key("legacy-rowid-one")));
        assert!(excluded.contains(&recover_codex_root_key("legacy-rowid-two")));
        assert!(excluded.contains(&recover_codex_child_key(
            "legacy-parent",
            "legacy-rowid-one"
        )));

        let threads_view = Connection::open_in_memory().unwrap();
        threads_view
            .execute_batch(
                "CREATE TABLE thread_rows(id TEXT, thread_source TEXT, source TEXT);
                 INSERT INTO thread_rows VALUES('view-guardian','subagent','{\"subagent\":{\"other\":\"guardian\"}}');
                 CREATE VIEW threads AS SELECT * FROM thread_rows;
                 CREATE TABLE thread_spawn_edges(parent_thread_id TEXT, child_thread_id TEXT);",
            )
            .unwrap();
        let (excluded, targets, used_combined) =
            collect_guardian_and_navigation_metadata(&threads_view).unwrap();
        assert!(!used_combined);
        assert!(targets.is_none());
        assert!(excluded.contains(&recover_codex_root_key("view-guardian")));
    }

    #[test]
    fn combined_guardian_scan_keeps_navigation_errors_out_of_guardian_result() {
        let connection = discovery_database(Path::new(":memory:"));
        connection
            .execute(
                "INSERT INTO threads(id,cwd,updated_at,archived,thread_source,source) \
                 VALUES('bad-archive',?1,1,'invalid','subagent',?2)",
                rusqlite::params![
                    r"C:\Projects\PetCrew",
                    r#"{"subagent":{"other":"guardian"}}"#
                ],
            )
            .unwrap();
        let (excluded, targets, used_combined) =
            collect_guardian_and_navigation_metadata(&connection).unwrap();
        assert!(used_combined);
        assert!(targets.is_none());
        assert!(excluded.contains(&recover_codex_root_key("bad-archive")));

        connection
            .execute(
                "INSERT INTO threads(id,cwd,updated_at,archived,thread_source,source) \
                 VALUES('bad-source',?1,1,0,'subagent',X'FF')",
                [r"C:\Projects\PetCrew"],
            )
            .unwrap();
        assert!(collect_guardian_and_navigation_metadata(&connection).is_err());
    }

    #[test]
    fn malformed_archived_value_keeps_import_path_available_and_navigation_closed() {
        let directory = temp_registry("codex-nav-malformed-archive");
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let thread_id = "018f0000-0000-7000-8000-0000000000d4";
        let now = Utc::now();
        let connection = discovery_database(&database);
        connection
            .execute(
                "INSERT INTO threads(id,cwd,updated_at,updated_at_ms,archived) VALUES(?1,?2,?3,?4,'invalid')",
                rusqlite::params![thread_id, r"C:\Projects\PetCrew", now.timestamp(), now.timestamp_millis()],
            )
            .unwrap();
        let scan = discover_codex_tasks_with_connection(&connection, &index, now).unwrap();
        assert!(scan.navigation_targets.is_none());
        assert!(scan.excluded_keys.is_empty());

        let mut event = discovered_event(
            thread_id,
            thread_id,
            None,
            r"C:\Projects\PetCrew",
            "Retained task",
            "Completed",
            AgentPhase::Completed,
            now.timestamp_millis(),
            false,
        )
        .unwrap();
        event.payload.navigation = None;
        let mut store = EventStore::load(None);
        store.apply(event).unwrap();
        assert!(store.snapshot().agents[0].navigation.is_none());
        assert!(!store.rehydrate_codex_root_navigation(&database));
        assert!(store.snapshot().agents[0].navigation.is_none());
        drop(connection);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn combined_guardian_scan_uses_rowid_for_join_and_duplicate_id_semantics() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE threads (id TEXT, thread_source TEXT, source TEXT, archived INTEGER);
                 CREATE TABLE thread_spawn_edges(parent_thread_id TEXT, child_thread_id TEXT);",
            )
            .unwrap();
        let repeated = "018f0000-0000-7000-8000-0000000000e1";
        let guardian_child = "018f0000-0000-7000-8000-0000000000e2";
        connection
            .execute("INSERT INTO threads VALUES(?1,NULL,NULL,0)", [repeated])
            .unwrap();
        connection
            .execute("INSERT INTO threads VALUES(?1,NULL,NULL,0)", [repeated])
            .unwrap();
        connection
            .execute(
                "INSERT INTO threads VALUES(?1,'guardian_review',?2,0)",
                rusqlite::params![guardian_child, r#"{"subagent":{"other":"guardian"}}"#],
            )
            .unwrap();
        connection
            .execute_batch(
                "INSERT INTO thread_spawn_edges VALUES
                    ('edge-parent-a','018f0000-0000-7000-8000-0000000000e2'),
                    ('edge-parent-b','018f0000-0000-7000-8000-0000000000e2');",
            )
            .unwrap();

        let (excluded, targets, used_combined) =
            collect_guardian_and_navigation_metadata(&connection).unwrap();
        let targets = targets.unwrap();
        assert!(used_combined);
        assert_eq!(targets.len(), 2);
        assert_eq!(targets.get(&opaque_digest(repeated)), Some(&None));
        assert_eq!(targets.get(&opaque_digest(guardian_child)), Some(&None));
        assert!(excluded.contains(&recover_codex_root_key(guardian_child)));
        assert!(excluded.contains(&recover_codex_child_key("edge-parent-a", guardian_child)));
        assert!(excluded.contains(&recover_codex_child_key("edge-parent-b", guardian_child)));
    }

    #[test]
    fn navigation_reuse_requires_same_data_version_and_exact_identity() {
        let identity = RegistryFileIdentity {
            volume: 7,
            index: [9; 16],
        };
        let original = RegistryFileSignature {
            length: 100,
            modified: None,
            created: None,
            identity: Some(identity),
        };
        let replacement = RegistryFileSignature {
            identity: Some(RegistryFileIdentity {
                volume: 7,
                index: [10; 16],
            }),
            ..original.clone()
        };
        let unknown_identity = RegistryFileSignature {
            identity: None,
            ..original.clone()
        };
        assert_eq!(
            codex_navigation_reuse_is_safe(
                true,
                Some(3),
                Some(3),
                Some(&original),
                Some(&original)
            ),
            CodexNavigationSource::ReusedDiscoveryMetadata
        );
        for (has_metadata, old_version, new_version, old_signature, new_signature) in [
            (true, Some(3), Some(4), Some(&original), Some(&original)),
            (true, Some(3), Some(3), Some(&original), Some(&replacement)),
            (
                true,
                Some(3),
                Some(3),
                Some(&unknown_identity),
                Some(&original),
            ),
            (
                true,
                Some(3),
                Some(3),
                Some(&original),
                Some(&unknown_identity),
            ),
            (true, Some(3), Some(3), None, Some(&original)),
            (true, Some(3), Some(3), Some(&original), None),
            (true, None, None, Some(&original), Some(&original)),
            (false, Some(3), Some(3), Some(&original), Some(&original)),
        ] {
            assert_eq!(
                codex_navigation_reuse_is_safe(
                    has_metadata,
                    old_version,
                    new_version,
                    old_signature,
                    new_signature,
                ),
                CodexNavigationSource::LegacyFallback
            );
        }
    }

    fn assert_navigation_reuse_rejects_committed_archive_change(journal_mode: Option<&str>) {
        let directory = temp_registry("codex-nav-generation-change");
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let thread_id = "018f0000-0000-7000-8000-0000000000f1";
        let now = Utc::now();
        let writer = discovery_database(&database);
        if let Some(mode) = journal_mode {
            writer
                .query_row(&format!("PRAGMA journal_mode={mode}"), [], |row| {
                    row.get::<_, String>(0)
                })
                .unwrap();
        }
        writer
            .execute(
                "INSERT INTO threads(id,cwd,updated_at,updated_at_ms,archived) VALUES(?1,?2,?3,?4,0)",
                rusqlite::params![thread_id, r"C:\Projects\PetCrew", now.timestamp(), now.timestamp_millis()],
            )
            .unwrap();
        drop(writer);
        let (read_connection, signature, data_version) =
            open_codex_discovery_connection(&database).unwrap();
        let scan = discover_codex_tasks_with_connection(&read_connection, &index, now).unwrap();
        assert!(scan.navigation_targets.is_some());
        assert_eq!(
            scan.navigation_targets
                .as_ref()
                .unwrap()
                .get(&opaque_digest(thread_id)),
            Some(&Some(thread_id.to_string()))
        );

        let mut event = discovered_event(
            thread_id,
            thread_id,
            None,
            r"C:\Projects\PetCrew",
            "Retained task",
            "Completed",
            AgentPhase::Completed,
            now.timestamp_millis(),
            false,
        )
        .unwrap();
        event.payload.navigation = None;
        let mut store = EventStore::load(None);
        store.apply(event).unwrap();
        assert!(store.snapshot().agents[0].navigation.is_none());
        let writer = Connection::open(&database).unwrap();
        writer
            .execute("UPDATE threads SET archived=1 WHERE id=?1", [thread_id])
            .unwrap();
        assert_ne!(codex_database_data_version(&read_connection), data_version);

        let changed = store.rehydrate_codex_root_navigation_from_discovery(
            &database,
            &read_connection,
            scan.navigation_targets,
            data_version,
            signature.as_ref(),
        );
        assert!(!changed);
        assert!(store.snapshot().agents[0].navigation.is_none());
        drop(writer);
        drop(read_connection);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn navigation_reuse_rejects_committed_archive_change_in_delete_journal_mode() {
        assert_navigation_reuse_rejects_committed_archive_change(None);
    }

    #[test]
    fn navigation_reuse_rejects_committed_archive_change_in_wal_mode() {
        assert_navigation_reuse_rejects_committed_archive_change(Some("WAL"));
    }

    #[test]
    fn guardian_exclusion_covers_all_thread_states() {
        let directory = temp_registry("guardian-all-states");
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let connection = discovery_database(&database);
        let now = Utc::now();

        let old_ts = (now - chrono::Duration::hours(48)).timestamp_millis();
        connection
            .execute(
                "INSERT INTO threads \
                 (id, cwd, updated_at, updated_at_ms, archived, thread_source, source) \
                 VALUES (?1, ?2, ?3, ?4, 1, 'subagent', \
                         '{\"subagent\":{\"other\":\"guardian\"}}')",
                rusqlite::params![
                    "archived-guardian",
                    r"C:\Projects\PetCrew",
                    old_ts / 1000,
                    old_ts
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO threads \
                 (id, cwd, updated_at, updated_at_ms, archived, thread_source, source) \
                 VALUES (?1, ?2, ?3, ?4, 0, 'guardian_review', \
                         '{\"subagent\":{\"other\":\"guardian\"}}')",
                rusqlite::params![
                    "recent-guardian-root",
                    r"C:\Projects\PetCrew",
                    now.timestamp(),
                    now.timestamp_millis()
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO threads \
                 (id, cwd, updated_at, updated_at_ms, archived, thread_source, source) \
                 VALUES (?1, ?2, ?3, ?4, 0, 'subagent', \
                         '{\"subagent\":{\"other\":\"guardian\"}}')",
                rusqlite::params![
                    "guardian-child-thread",
                    r"C:\Projects\PetCrew",
                    now.timestamp(),
                    now.timestamp_millis()
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO thread_spawn_edges \
                 (parent_thread_id, child_thread_id, status) \
                 VALUES (?1, ?2, 'open')",
                rusqlite::params!["recent-guardian-root", "guardian-child-thread"],
            )
            .unwrap();

        connection
            .execute(
                "INSERT INTO threads \
                 (id, cwd, updated_at, updated_at_ms, archived, thread_source, source) \
                 VALUES (?1, ?2, ?3, ?4, 0, 'subagent', 'vscode')",
                rusqlite::params![
                    "delegated-root",
                    r"C:\Projects\PetCrew",
                    now.timestamp(),
                    now.timestamp_millis()
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO threads \
                 (id, cwd, updated_at, updated_at_ms, archived) \
                 VALUES (?1, ?2, ?3, ?4, 0)",
                rusqlite::params![
                    "real-root",
                    r"C:\Projects\PetCrew",
                    now.timestamp(),
                    now.timestamp_millis()
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO threads \
                 (id, cwd, updated_at, updated_at_ms, archived) \
                 VALUES (?1, ?2, ?3, ?4, 0)",
                rusqlite::params![
                    "real-child",
                    r"C:\Projects\PetCrew",
                    now.timestamp(),
                    now.timestamp_millis()
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO thread_spawn_edges \
                 (parent_thread_id, child_thread_id, status) \
                 VALUES (?1, ?2, 'open')",
                rusqlite::params!["real-root", "real-child"],
            )
            .unwrap();

        fs::write(
            &index,
            r#"{"id":"real-root","thread_name":"Живая задача","updated_at":1}
{"id":"delegated-root","thread_name":"Делегированная","updated_at":1}
{"id":"real-child","thread_name":"Помощник","updated_at":1}"#,
        )
        .unwrap();

        let scan = discover_codex_tasks(&database, &index, now).unwrap();

        assert_eq!(scan.events.len(), 2);
        let event_keys: HashSet<_> = scan.events.iter().map(|e| e.key()).collect();
        assert!(event_keys.contains(&recover_codex_root_key("real-root")));
        assert!(event_keys.contains(&recover_codex_root_key("delegated-root")));

        let child_key = recover_codex_child_key("real-root", "real-child");
        assert!(!event_keys.contains(&child_key));

        assert_eq!(scan.excluded_keys.len(), 5);
        assert!(scan
            .excluded_keys
            .contains(&recover_codex_root_key("archived-guardian")));
        assert!(scan
            .excluded_keys
            .contains(&recover_codex_root_key("recent-guardian-root")));
        assert!(scan
            .excluded_keys
            .contains(&recover_codex_root_key("guardian-child-thread")));
        assert!(scan.excluded_keys.contains(&recover_codex_child_key(
            "recent-guardian-root",
            "guardian-child-thread"
        )));
        assert!(scan.excluded_keys.contains(&child_key));

        drop(connection);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn import_codex_tasks_removes_old_archived_guardians() {
        let directory = temp_registry("guardian-import-cleanup");
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let cache_path = directory.join("hub-cache.json");
        let connection = discovery_database(&database);
        let now = Utc::now();

        let old_ts = (now - chrono::Duration::hours(48)).timestamp_millis();
        connection
            .execute(
                "INSERT INTO threads \
                 (id, cwd, updated_at, updated_at_ms, archived, thread_source, source) \
                 VALUES (?1, ?2, ?3, ?4, 1, 'subagent', \
                         '{\"subagent\":{\"other\":\"guardian\"}}')",
                rusqlite::params![
                    "old-archived-guardian",
                    r"C:\Projects\PetCrew",
                    old_ts / 1000,
                    old_ts
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO threads \
                 (id, cwd, updated_at, updated_at_ms, archived, thread_source, source) \
                 VALUES (?1, ?2, ?3, ?4, 0, 'subagent', \
                         '{\"subagent\":{\"other\":\"guardian\"}}')",
                rusqlite::params![
                    "recent-guardian",
                    r"C:\Projects\PetCrew",
                    now.timestamp(),
                    now.timestamp_millis()
                ],
            )
            .unwrap();
        let real_terminal_ts = (now - chrono::Duration::minutes(1)).timestamp_millis();
        connection
            .execute(
                "INSERT INTO threads \
                 (id, cwd, updated_at, updated_at_ms, archived) \
                 VALUES (?1, ?2, ?3, ?4, 0)",
                rusqlite::params![
                    "real-terminal",
                    r"C:\Projects\PetCrew",
                    real_terminal_ts / 1000,
                    real_terminal_ts
                ],
            )
            .unwrap();
        drop(connection);

        let store = SharedStore(Arc::new(Mutex::new(EventStore::load(Some(
            cache_path.clone(),
        )))));
        {
            let mut s = store.0.lock().unwrap();
            let guardian_old = recover_codex_root_key("old-archived-guardian");
            let guardian_recent = recover_codex_root_key("recent-guardian");
            let real_key = recover_codex_root_key("real-terminal");
            let real_digest = opaque_digest("real-terminal");

            s.agents.insert(
                guardian_old.clone(),
                AgentSnapshot {
                    key: guardian_old,
                    provider: Provider::Codex,
                    session_id: "session:guard-old".to_string(),
                    agent_id: "bootstrap-root:guard-old".to_string(),
                    parent_agent_id: None,
                    project: "PetCrew".to_string(),
                    task: "Guardian old".to_string(),
                    phase: AgentPhase::Completed,
                    progress: AgentProgress::unavailable(),
                    change_summary: None,
                    current_action: "Done".to_string(),
                    started_at: None,
                    result: None,
                    unread: false,
                    input_attention: None,
                    navigation: None,
                    return_receipt: None,
                    coordination: None,
                    last_sequence: 1,
                    updated_at: old_ts.to_string(),
                },
            );
            s.agents.insert(
                guardian_recent.clone(),
                AgentSnapshot {
                    key: guardian_recent,
                    provider: Provider::Codex,
                    session_id: "session:guard-recent".to_string(),
                    agent_id: "bootstrap-root:guard-recent".to_string(),
                    parent_agent_id: None,
                    project: "PetCrew".to_string(),
                    task: "Guardian recent".to_string(),
                    phase: AgentPhase::Completed,
                    progress: AgentProgress::unavailable(),
                    change_summary: None,
                    current_action: "Done".to_string(),
                    started_at: None,
                    result: None,
                    unread: false,
                    input_attention: None,
                    navigation: None,
                    return_receipt: None,
                    coordination: None,
                    last_sequence: 2,
                    updated_at: now.to_rfc3339(),
                },
            );
            s.agents.insert(
                real_key.clone(),
                AgentSnapshot {
                    key: real_key,
                    provider: Provider::Codex,
                    session_id: format!("session:{real_digest}"),
                    agent_id: format!("bootstrap-root:{real_digest}"),
                    parent_agent_id: None,
                    project: "PetCrew".to_string(),
                    task: "Real task".to_string(),
                    phase: AgentPhase::Completed,
                    progress: AgentProgress::unavailable(),
                    change_summary: None,
                    current_action: "Finished".to_string(),
                    started_at: None,
                    result: None,
                    unread: true,
                    input_attention: None,
                    navigation: None,
                    return_receipt: None,
                    coordination: None,
                    last_sequence: 3,
                    updated_at: now.to_rfc3339(),
                },
            );

            let mut completed =
                recent_codex_completion("real-completion-event", &"a".repeat(64), &"b".repeat(64));
            completed.payload.result.as_mut().unwrap().unread = false;
            s.record_completion(&completed);
            s.remember_event("replay-event-id".to_string());
            s.persist();
            s.persist_write_count = 0;
        }

        let first = import_codex_tasks(&database, &index, &store, now);
        assert!(first.is_some());
        {
            let s = store.0.lock().unwrap();
            assert_eq!(s.persist_write_count, 1);
            assert!(!s
                .agents
                .contains_key(&recover_codex_root_key("old-archived-guardian")));
            assert!(!s
                .agents
                .contains_key(&recover_codex_root_key("recent-guardian")));
            assert!(s
                .agents
                .contains_key(&recover_codex_root_key("real-terminal")));
            assert_eq!(
                s.agents[&recover_codex_root_key("real-terminal")].unread,
                true
            );
            assert_eq!(s.completion_inbox(0).completions.len(), 1);
            assert!(s.seen_event_ids.contains("replay-event-id"));
        }

        let second = import_codex_tasks(&database, &index, &store, now);
        assert!(second.is_none());
        assert_eq!(store.0.lock().unwrap().persist_write_count, 1);

        drop(store);
        let reloaded = SharedStore(Arc::new(Mutex::new(EventStore::load(Some(
            cache_path.clone(),
        )))));
        {
            let s = reloaded.0.lock().unwrap();
            assert!(!s
                .agents
                .contains_key(&recover_codex_root_key("old-archived-guardian")));
            assert!(!s
                .agents
                .contains_key(&recover_codex_root_key("recent-guardian")));
            assert!(s
                .agents
                .contains_key(&recover_codex_root_key("real-terminal")));
            assert_eq!(s.completion_inbox(0).completions.len(), 1);
            assert!(s.seen_event_ids.contains("replay-event-id"));
        }

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn incremental_scan_does_not_skip_task_complete_written_across_two_flushes() {
        use std::io::Write as _;

        let directory = temp_registry("rollout-split-complete");
        let sessions = directory.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("rollout.jsonl");

        let started = concat!(
            "{\"timestamp\":\"2026-09-14T10:00:00Z\",\"type\":\"event_msg\",",
            "\"payload\":{\"type\":\"task_started\",\"turn_id\":\"split-turn\"}}\n"
        );
        fs::write(&rollout, started).unwrap();

        let initial = rollout_state(&rollout, &sessions).unwrap();
        assert_eq!(initial.is_working(), Some(true));

        let partial_complete = concat!(
            "{\"timestamp\":\"2026-09-14T10:05:00Z\",\"type\":\"event_msg\",",
            "\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"split"
        );
        fs::OpenOptions::new()
            .append(true)
            .open(&rollout)
            .unwrap()
            .write_all(partial_complete.as_bytes())
            .unwrap();

        let mid = rollout_state(&rollout, &sessions).unwrap();
        assert_eq!(mid.is_working(), Some(true));

        let rest = "-turn\"}}\n";
        fs::OpenOptions::new()
            .append(true)
            .open(&rollout)
            .unwrap()
            .write_all(rest.as_bytes())
            .unwrap();

        let final_state = rollout_state(&rollout, &sessions).unwrap();
        assert_eq!(final_state.is_working(), Some(false));
        assert_eq!(final_state.completed_turn.as_deref(), Some("split-turn"));
        assert_eq!(
            final_state.completed_at.as_deref(),
            Some("2026-09-14T10:05:00Z")
        );

        fs::remove_dir_all(directory).unwrap();
    }

    fn interruption_record(kind: &str, turn: &str, timestamp: &str) -> String {
        serde_json::json!({
            "timestamp": timestamp, "type": "event_msg",
            "payload": { "type": kind, "turn_id": turn }
        })
        .to_string()
            + "\n"
    }

    #[test]
    fn matching_abort_clears_working_and_input_without_success_evidence() {
        let mut state = RolloutState::default();
        apply_rollout_record(
            &interruption_record("task_started", "A", "2026-10-17T01:27:32Z"),
            &mut state,
        );
        state.pending_input_call = Some("input-A".to_string());
        state.last_message = Some("Продолжает работу".to_string());
        let abort = interruption_record("turn_aborted", "A", "2026-10-17T01:29:59Z");
        assert!(apply_rollout_record(&abort, &mut state));
        assert_eq!(state.is_working(), Some(false));
        assert!(!state.is_waiting_input());
        assert!(state.pending_input_call.is_none());
        assert!(state.last_message.is_none());
        assert_eq!(state.interrupted_turn.as_deref(), Some("A"));
        assert_eq!(
            state.interrupted_at.as_deref(),
            Some("2026-10-17T01:29:59Z")
        );
        assert!(state.completed_turn.is_none());
        assert!(state.completed_at.is_none());
        assert!(apply_rollout_record(
            &interruption_record("turn_aborted", "A", "2026-10-17T01:30:00Z"),
            &mut state
        ));
        assert_eq!(
            state.interrupted_at.as_deref(),
            Some("2026-10-17T01:29:59Z")
        );
        apply_rollout_record(
            &interruption_record("task_started", "B", "2026-10-17T01:31:00Z"),
            &mut state,
        );
        assert_eq!(state.is_working(), Some(true));
        assert!(state.interrupted_turn.is_none());
        assert!(state.interrupted_at.is_none());
    }

    #[test]
    fn late_abort_preserves_active_and_completed_newer_turn() {
        let mut state = RolloutState::default();
        for turn in ["A", "B"] {
            apply_rollout_record(
                &interruption_record("task_started", turn, "2026-10-17T01:00:00Z"),
                &mut state,
            );
        }
        let abort_a = interruption_record("turn_aborted", "A", "2026-10-17T01:01:00Z");
        assert!(!apply_rollout_record(&abort_a, &mut state));
        assert_eq!(state.active_turn.as_deref(), Some("B"));
        apply_rollout_record(
            &interruption_record("task_complete", "B", "2026-10-17T01:02:00Z"),
            &mut state,
        );
        assert!(!apply_rollout_record(&abort_a, &mut state));
        assert_eq!(state.completed_turn.as_deref(), Some("B"));
        assert_eq!(state.completed_at.as_deref(), Some("2026-10-17T01:02:00Z"));
        assert!(state.interrupted_turn.is_none());
    }

    #[test]
    fn tail_only_abort_requires_nonblank_identity_and_valid_timestamp() {
        let mut state = RolloutState::default();
        for record in [
            interruption_record("turn_aborted", " ", "2026-10-17T01:00:00Z"),
            interruption_record("turn_aborted", "A", "invalid"),
            r#"{"type":"event_msg","payload":{"type":"turn_aborted","turn_id":"A"}}"#.to_string(),
            r#"{"timestamp":"2026-10-17T01:00:00Z","type":"event_msg","payload":{"type":"turn_aborted"}}"#.to_string(),
        ] {
            assert!(!apply_rollout_record(&record, &mut state));
            assert_eq!(state.is_working(), None);
        }
        assert!(apply_rollout_record(
            &interruption_record("turn_aborted", "A", "2026-10-17T01:00:00Z"),
            &mut state
        ));
        assert_eq!(state.is_working(), Some(false));
        assert!(state.completed_turn.is_none());
    }

    #[test]
    fn incremental_abort_partial_line_and_tail_only_scan_keep_terminal_evidence() {
        use std::io::Write as _;
        let directory = temp_registry("rollout-split-abort");
        let sessions = directory.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("rollout.jsonl");
        fs::write(
            &rollout,
            interruption_record("task_started", "A", "2026-10-17T01:00:00Z"),
        )
        .unwrap();
        assert_eq!(
            rollout_state(&rollout, &sessions).unwrap().is_working(),
            Some(true)
        );
        let abort = interruption_record("turn_aborted", "A", "2026-10-17T01:01:00Z");
        let split = abort.len() / 2;
        let mut file = fs::OpenOptions::new().append(true).open(&rollout).unwrap();
        file.write_all(&abort.as_bytes()[..split]).unwrap();
        assert_eq!(
            rollout_state(&rollout, &sessions).unwrap().is_working(),
            Some(true)
        );
        file.write_all(&abort.as_bytes()[split..]).unwrap();
        let finished = rollout_state(&rollout, &sessions).unwrap();
        assert_eq!(finished.is_working(), Some(false));
        assert!(finished.completed_turn.is_none());
        assert_eq!(
            rollout_state(&rollout, &sessions).unwrap().interrupted_at,
            finished.interrupted_at
        );
        drop(file);
        let tail = sessions.join("tail.jsonl");
        fs::write(
            &tail,
            format!(
                "{}\n{}",
                "x".repeat(MAX_ROLLOUT_TAIL_BYTES as usize + 1024),
                abort
            ),
        )
        .unwrap();
        let state = rollout_state(&tail, &sessions).unwrap();
        assert_eq!(state.is_working(), Some(false));
        assert_eq!(state.interrupted_turn.as_deref(), Some("A"));
        assert!(state.completed_turn.is_none());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn rollout_checkpoint_rejects_truncation_and_header_replacement_and_keeps_partial_utf8_safe() {
        let directory = temp_registry("rollout-checkpoint-generation");
        let sessions = directory.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("generation.jsonl");
        fs::write(
            &rollout,
            interruption_record("task_started", "old-turn", "2026-10-17T01:00:00Z"),
        )
        .unwrap();
        assert_eq!(
            rollout_state(&rollout, &sessions).unwrap().is_working(),
            Some(true)
        );

        fs::write(&rollout, b"short\n").unwrap();
        assert_eq!(
            rollout_state(&rollout, &sessions).unwrap().is_working(),
            None
        );

        fs::write(
            &rollout,
            interruption_record("task_started", "replacement-turn", "2026-10-17T01:02:00Z"),
        )
        .unwrap();
        assert_eq!(
            rollout_state(&rollout, &sessions)
                .unwrap()
                .active_turn
                .as_deref(),
            Some("replacement-turn")
        );

        let partial = sessions.join("partial-utf8.jsonl");
        let prefix = interruption_record("task_started", "utf8-turn", "2026-10-17T01:00:00Z");
        fs::write(&partial, &prefix).unwrap();
        let safe_cursor = prefix.len() as u64;
        let mut file = fs::OpenOptions::new().append(true).open(&partial).unwrap();
        file.write_all(b"{\"type\":\"response_item\",\"payload\":\"\xF0\x9F")
            .unwrap();
        let mut state = RolloutState::default();
        let (_, partial_safe, _) = scan_rollout_range(
            &mut fs::File::open(&partial).unwrap(),
            safe_cursor,
            fs::metadata(&partial).unwrap().len(),
            false,
            &mut state,
        )
        .unwrap();
        assert_eq!(partial_safe, safe_cursor);
        file.write_all(b"\x90\x80\"}\n").unwrap();
        let (_, complete_safe, _) = scan_rollout_range(
            &mut fs::File::open(&partial).unwrap(),
            safe_cursor,
            fs::metadata(&partial).unwrap().len(),
            false,
            &mut state,
        )
        .unwrap();
        assert!(complete_safe > safe_cursor);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn aborted_discovery_is_cancelled_without_completion_replay_and_survives_cache() {
        let directory = temp_registry("codex-aborted-discovery");
        let sessions = directory.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let connection = discovery_database(&database);
        let now = Utc::now();
        for (id, kind) in [
            ("aborted-root", "turn_aborted"),
            ("active-root", "task_started"),
            ("aborted-child", "turn_aborted"),
        ] {
            let rollout = sessions.join(format!("{id}.jsonl"));
            let mut records = interruption_record("task_started", id, "2026-10-17T01:00:00Z");
            if kind == "turn_aborted" {
                records += &interruption_record(kind, id, "2026-10-17T01:01:00Z");
            }
            fs::write(&rollout, records).unwrap();
            connection.execute(
                "INSERT INTO threads (id,cwd,rollout_path,updated_at,updated_at_ms,archived) VALUES (?1,?2,?3,?4,?5,0)",
                rusqlite::params![id, r"C:\Projects\PetCrew", rollout.to_string_lossy(), now.timestamp(), now.timestamp_millis()],
            ).unwrap();
        }
        connection.execute("INSERT INTO thread_spawn_edges (parent_thread_id,child_thread_id,status) VALUES ('active-root','aborted-child','open')", []).unwrap();
        let scan = discover_codex_tasks(&database, &index, now).unwrap();
        assert_eq!(scan.events.len(), 2);
        assert!(scan.completions.is_empty());
        assert!(scan.native_completions.is_empty());
        let event = scan
            .events
            .iter()
            .find(|e| e.payload.phase == Some(AgentPhase::Cancelled))
            .unwrap();
        assert_eq!(
            event.payload.current_action.as_deref(),
            Some("Ход в Codex остановлен")
        );
        assert!(event.payload.progress.is_none());
        let result = event.payload.result.as_ref().unwrap();
        assert_eq!(result.outcome, ResultOutcome::Cancelled);
        assert_eq!(result.completed_at, "2026-10-17T01:01:00Z");
        assert!(result.unread);
        let cache = directory.join("cache.json");
        let mut store = EventStore::load(Some(cache.clone()));
        for event in &scan.events {
            store.apply(event.clone()).unwrap();
        }
        let key = event.key();
        assert!(store.agents[&key].unread);
        store.acknowledge(&key).unwrap();
        let mut refresh = event.clone();
        refresh.event_id.push_str(":refresh");
        store.apply(refresh).unwrap();
        assert!(!store.agents[&key].unread);
        assert!(store.completions.is_empty());
        drop(store);
        let restored = EventStore::load(Some(cache));
        assert_eq!(restored.agents[&key].phase, AgentPhase::Cancelled);
        assert!(!restored.agents[&key].unread);
        assert!(restored.completions.is_empty());
        assert_eq!(
            restored
                .agents
                .values()
                .filter(|a| a.phase == AgentPhase::Working)
                .count(),
            1
        );
        drop(restored);
        drop(connection);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn ordinary_complete_incremental_records_are_recognized_without_replay() {
        use std::io::Write as _;

        let directory = temp_registry("rollout-incremental-complete");
        let sessions = directory.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("rollout.jsonl");

        let first = concat!(
            "{\"timestamp\":\"2026-09-14T11:00:00Z\",\"type\":\"event_msg\",",
            "\"payload\":{\"type\":\"task_started\",\"turn_id\":\"inc-turn-1\"}}\n"
        );
        fs::write(&rollout, first).unwrap();

        let after_first = rollout_state(&rollout, &sessions).unwrap();
        assert_eq!(after_first.is_working(), Some(true));
        assert_eq!(
            after_first.started_at.as_deref(),
            Some("2026-09-14T11:00:00Z")
        );

        let second = concat!(
            "{\"timestamp\":\"2026-09-14T11:05:00Z\",\"type\":\"event_msg\",",
            "\"payload\":{\"type\":\"task_complete\",\"turn_id\":\"inc-turn-1\"}}\n"
        );
        fs::OpenOptions::new()
            .append(true)
            .open(&rollout)
            .unwrap()
            .write_all(second.as_bytes())
            .unwrap();

        let after_second = rollout_state(&rollout, &sessions).unwrap();
        assert_eq!(after_second.is_working(), Some(false));
        assert_eq!(after_second.completed_turn.as_deref(), Some("inc-turn-1"));
        assert_eq!(
            after_second.completed_at.as_deref(),
            Some("2026-09-14T11:05:00Z")
        );

        let third = concat!(
            "{\"timestamp\":\"2026-09-14T11:10:00Z\",\"type\":\"event_msg\",",
            "\"payload\":{\"type\":\"task_started\",\"turn_id\":\"inc-turn-2\"}}\n"
        );
        fs::OpenOptions::new()
            .append(true)
            .open(&rollout)
            .unwrap()
            .write_all(third.as_bytes())
            .unwrap();

        let after_third = rollout_state(&rollout, &sessions).unwrap();
        assert_eq!(after_third.is_working(), Some(true));
        assert_eq!(
            after_third.started_at.as_deref(),
            Some("2026-09-14T11:10:00Z")
        );

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn generic_hook_turns_never_make_cards_but_keep_relay_receipts() {
        let mut store = EventStore::load(None);
        let session_id = format!("session:{}", opaque_digest("actual-thread"));
        let turn_id = format!("turn:{}", opaque_digest("actual-turn"));
        let started = generic_codex_hook_turn(codex_working_turn(
            "generic-start",
            1,
            session_id.clone(),
            turn_id.clone(),
            &Utc::now().to_rfc3339(),
        ));
        assert!(store.apply(started).unwrap().agents.is_empty());

        let mut completed = generic_codex_hook_turn(recent_codex_completion(
            "generic-stop",
            &opaque_digest("actual-thread"),
            &opaque_digest("actual-turn"),
        ));
        completed.payload.current_action = Some("Задача завершена".to_string());
        completed.payload.result.as_mut().unwrap().summary = "Задача завершена".to_string();
        let snapshot = store.apply(completed.clone()).unwrap();
        assert!(snapshot.agents.is_empty());
        assert_eq!(store.completion_inbox(0).completions.len(), 1);
        assert!(matches!(store.apply(completed), Err(ApplyError::Replay)));

        let recovered = discovered_event(
            "actual-thread",
            "actual-thread",
            None,
            r"C:\Projects\PetCrew",
            "Живая сессия",
            "Работает в Codex",
            AgentPhase::Working,
            Utc::now().timestamp_millis(),
            false,
        )
        .unwrap();
        store.apply(recovered).unwrap();
        let next_turn = generic_codex_hook_turn(codex_working_turn(
            "generic-next-start",
            1,
            session_id,
            format!("turn:{}", opaque_digest("next-turn")),
            &Utc::now().to_rfc3339(),
        ));
        let snapshot = store.apply(next_turn).unwrap();
        assert_eq!(snapshot.agents.len(), 1);
        assert_eq!(snapshot.agents[0].task, "Живая сессия");
        assert!(snapshot.agents[0].navigation.is_some());
    }

    #[test]
    fn codex_child_events_never_make_cards_in_any_phase() {
        let mut store = EventStore::load(None);
        let session_id = format!("session:{}", opaque_digest("child-parent-thread"));
        let parent_id = format!("turn:{}", opaque_digest("parent-turn"));
        let child_id = format!("agent:{}", opaque_digest("child-thread"));
        let now = Utc::now().to_rfc3339();
        let mut started =
            codex_working_turn("child-start", 1, session_id.clone(), child_id.clone(), &now);
        started.parent_agent_id = Some(parent_id.clone());
        started.payload.task.as_mut().unwrap().title = "Pauli".to_string();
        assert!(store.apply(started).unwrap().agents.is_empty());

        let mut waiting = codex_waiting_approval(
            "child-waiting",
            2,
            session_id.clone(),
            child_id.clone(),
            &now,
        );
        waiting.parent_agent_id = Some(parent_id.clone());
        assert!(store.apply(waiting).unwrap().agents.is_empty());

        let mut completed = recent_codex_completion(
            "child-completed",
            &opaque_digest("child-parent-thread"),
            &opaque_digest("child-thread"),
        );
        completed.agent_id = child_id;
        completed.parent_agent_id = Some(parent_id);
        assert!(store.apply(completed).unwrap().agents.is_empty());
        assert!(store.completion_inbox(0).completions.is_empty());

        let recovered = discovered_event(
            "child-parent-thread",
            "child-thread",
            Some("child-parent-thread"),
            r"C:\Projects\PetCrew",
            "Pauli",
            "Закончил свою часть",
            AgentPhase::Completed,
            Utc::now().timestamp_millis(),
            true,
        )
        .unwrap();
        assert!(store.apply(recovered).unwrap().agents.is_empty());
    }

    #[test]
    fn cached_codex_children_are_removed_without_losing_root_or_receipt() {
        let directory = temp_registry("codex-child-cache-migration");
        let cache_path = directory.join("hub-cache.json");
        let mut store = EventStore::load(Some(cache_path.clone()));
        let session_digest = opaque_digest("cached-parent-thread");
        let root = recent_codex_completion(
            "root-completed",
            &session_digest,
            &opaque_digest("root-turn"),
        );
        store.apply(root).unwrap();
        let root_snapshot = store.snapshot().agents[0].clone();
        for (index, phase) in [
            AgentPhase::Queued,
            AgentPhase::Planning,
            AgentPhase::Working,
            AgentPhase::WaitingInput,
            AgentPhase::WaitingApproval,
            AgentPhase::Blocked,
            AgentPhase::Completed,
            AgentPhase::Failed,
            AgentPhase::Cancelled,
        ]
        .into_iter()
        .enumerate()
        {
            let mut child = root_snapshot.clone();
            child.agent_id = format!("bootstrap-child:{index:064x}");
            child.parent_agent_id = Some(root_snapshot.agent_id.clone());
            child.key = format!("codex:{}:{}", child.session_id, child.agent_id);
            child.phase = phase;
            store.agents.insert(child.key.clone(), child);
        }
        store.persist();
        let before_revision = store.revision;
        drop(store);

        let reloaded = EventStore::load(Some(cache_path));
        assert_eq!(reloaded.revision, before_revision + 1);
        assert_eq!(reloaded.snapshot().agents.len(), 1);
        assert_eq!(reloaded.snapshot().agents[0].key, root_snapshot.key);
        assert_eq!(reloaded.completion_inbox(0).completions.len(), 1);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn cache_migration_removes_only_generic_codex_hook_turns_and_keeps_receipts() {
        let directory = temp_registry("unconfirmed-codex-cache");
        let cache_path = directory.join("hub-cache.json");
        let mut store = EventStore::load(Some(cache_path.clone()));
        let session_id = format!("session:{}", opaque_digest("thread"));
        let turn_id = format!("turn:{}", opaque_digest("turn"));
        store
            .apply(codex_waiting_approval(
                "old-hook-approval",
                1,
                session_id.clone(),
                turn_id.clone(),
                &Utc::now().to_rfc3339(),
            ))
            .unwrap();
        let old_key = format!("codex:{session_id}:{turn_id}");
        store.agents.get_mut(&old_key).unwrap().task = "Задача Codex".to_string();
        let mut explicit = codex_waiting_approval(
            "explicit-approval",
            1,
            session_id,
            "root".to_string(),
            &Utc::now().to_rfc3339(),
        );
        explicit.payload.current_action = Some("Нужно решение".to_string());
        store.apply(explicit).unwrap();
        store.apply(completed_event(0, true)).unwrap();
        let mut terminal = generic_codex_hook_turn(recent_codex_completion(
            "generic-terminal",
            &opaque_digest("thread"),
            &opaque_digest("other-turn"),
        ));
        terminal.payload.current_action = Some("Задача завершена".to_string());
        terminal.payload.result.as_mut().unwrap().summary = "Задача завершена".to_string();
        store.apply(terminal).unwrap();
        assert_eq!(store.completion_inbox(0).completions.len(), 1);
        store.persist();
        let before_revision = store.revision;
        drop(store);

        let reloaded = EventStore::load(Some(cache_path));
        assert_eq!(reloaded.revision, before_revision + 1);
        assert_eq!(reloaded.snapshot().agents.len(), 2);
        assert!(reloaded
            .snapshot()
            .agents
            .iter()
            .any(|agent| agent.agent_id == "root" && agent.phase == AgentPhase::WaitingApproval));
        assert!(reloaded
            .snapshot()
            .agents
            .iter()
            .any(|agent| agent.phase == AgentPhase::Completed && agent.unread));
        assert_eq!(reloaded.completion_inbox(0).completions.len(), 1);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn registry_nonterminal_generic_and_child_events_never_create_cards() {
        let registry = temp_registry("registry-card-suppression");
        let directory = temp_registry("registry-card-suppression-store");
        let cache_path = directory.join("hub-cache.json");
        let session_id = format!("session:{}", opaque_digest("registry-thread"));
        let turn_id = format!("turn:{}", opaque_digest("registry-turn"));
        let child_id = format!("agent:{}", opaque_digest("registry-child"));
        let now = Utc::now().to_rfc3339();

        let generic = generic_codex_hook_turn(codex_working_turn(
            "registry-generic-start",
            1,
            session_id.clone(),
            turn_id,
            &now,
        ));
        fs::write(
            registry.join("generic.json"),
            serde_json::to_vec(&generic).unwrap(),
        )
        .unwrap();

        let mut child = codex_working_turn("registry-child-start", 1, session_id, child_id, &now);
        child.parent_agent_id = Some(format!("turn:{}", opaque_digest("registry-parent")));
        fs::write(
            registry.join("child.json"),
            serde_json::to_vec(&child).unwrap(),
        )
        .unwrap();

        let store = SharedStore(Arc::new(Mutex::new(EventStore::load(Some(cache_path)))));
        assert!(import_registry(&registry, &store, Utc::now()).is_none());
        {
            let s = store.0.lock().unwrap();
            assert!(s.agents.is_empty());
            assert_eq!(s.persist_write_count, 0);
        }

        let mut terminal = generic_codex_hook_turn(recent_codex_completion(
            "registry-generic-stop",
            &opaque_digest("registry-thread"),
            &opaque_digest("registry-other-turn"),
        ));
        terminal.payload.current_action = Some("Задача завершена".to_string());
        terminal.payload.result.as_mut().unwrap().summary = "Задача завершена".to_string();
        fs::write(
            registry.join("terminal.json"),
            serde_json::to_vec(&terminal).unwrap(),
        )
        .unwrap();

        assert!(import_registry(&registry, &store, Utc::now()).is_some());
        {
            let s = store.0.lock().unwrap();
            assert!(s.agents.is_empty());
            assert_eq!(s.completion_inbox(0).completions.len(), 1);
            assert_eq!(s.persist_write_count, 1);
        }
        assert!(import_registry(&registry, &store, Utc::now()).is_none());
        {
            let s = store.0.lock().unwrap();
            assert_eq!(s.completion_inbox(0).completions.len(), 1);
            assert_eq!(s.persist_write_count, 1);
        }
        fs::remove_dir_all(registry).unwrap();
        fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn http_nonterminal_generic_and_child_events_are_accepted_without_cards() {
        let shared = SharedStore(Arc::new(Mutex::new(EventStore::load(None))));
        let state = HttpState {
            token: Arc::new("test-token".to_string()),
            store: shared.clone(),
            codex_sources: None,
            archive_path: None,
            emitter: None,
            completion_notifier: test_notifier(),
        };
        let router = build_router(state);
        let session_id = format!("session:{}", opaque_digest("http-thread"));
        let turn_id = format!("turn:{}", opaque_digest("http-turn"));
        let now = Utc::now().to_rfc3339();

        let generic = generic_codex_hook_turn(codex_working_turn(
            "http-generic-start",
            1,
            session_id.clone(),
            turn_id,
            &now,
        ));
        let mut child = codex_working_turn(
            "http-child-start",
            1,
            session_id,
            format!("agent:{}", opaque_digest("http-child")),
            &now,
        );
        child.parent_agent_id = Some(format!("turn:{}", opaque_digest("http-parent")));

        for (name, event) in [("generic", generic), ("child", child)] {
            let accepted = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/v1/events")
                        .header(CONTENT_TYPE, "application/json")
                        .header(AUTHORIZATION, "Bearer test-token")
                        .body(Body::from(serde_json::to_vec(&event).unwrap()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(accepted.status(), StatusCode::ACCEPTED, "{name}");
        }
        let snapshot = shared.0.lock().unwrap().snapshot();
        assert!(snapshot.agents.is_empty());
        assert_eq!(snapshot.revision, 0);
    }

    #[test]
    fn hides_child_discoveries_while_collecting_private_native_lane() {
        let directory = temp_registry("codex-child-native-lane");
        let sessions = directory.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let connection = discovery_database(&database);
        let now = Utc::now();
        let started_at = (now - chrono::Duration::minutes(5)).to_rfc3339();
        let completed_at = now.to_rfc3339();
        let child_rollout = sessions.join("child-live.jsonl");
        fs::write(
            &child_rollout,
            format!(
                "{{\"timestamp\":\"{started_at}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"task_started\",\"turn_id\":\"child-live-turn\"}}}}\n{{\"timestamp\":\"{completed_at}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"task_complete\",\"turn_id\":\"child-live-turn\"}}}}\n"
            ),
        )
        .unwrap();
        for (id, rollout, updated_at_ms) in [
            (
                "child-live",
                child_rollout.to_string_lossy().into_owned(),
                now.timestamp_millis(),
            ),
            (
                "child-stale",
                String::new(),
                (now - chrono::Duration::minutes(CODEX_DISCOVERY_TTL_MINUTES + 1))
                    .timestamp_millis(),
            ),
        ] {
            connection
                .execute(
                    "INSERT INTO threads \
                     (id, cwd, rollout_path, updated_at, updated_at_ms, archived) \
                     VALUES (?1, ?2, ?3, ?4, ?5, 0)",
                    rusqlite::params![
                        id,
                        r"C:\Projects\PetCrew",
                        rollout,
                        updated_at_ms / 1000,
                        updated_at_ms
                    ],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO thread_spawn_edges \
                     (parent_thread_id, child_thread_id, status) VALUES (?1, ?2, 'open')",
                    rusqlite::params!["parent-thread", id],
                )
                .unwrap();
        }

        let scan = discover_codex_tasks(&database, &index, now).unwrap();

        assert!(scan.events.is_empty());
        assert!(scan.active_keys.is_empty());
        assert_eq!(scan.native_completions.len(), 1);
        assert_eq!(
            scan.native_completions[0].session_id,
            format!("session:{}", opaque_digest("child-live"))
        );
        assert_eq!(
            scan.native_completions[0].agent_id,
            format!("turn:{}", opaque_digest("child-live-turn"))
        );
        assert!(scan
            .excluded_keys
            .contains(&recover_codex_child_key("parent-thread", "child-live")));
        assert!(scan
            .excluded_keys
            .contains(&recover_codex_child_key("parent-thread", "child-stale")));
        drop(connection);

        let store = SharedStore(Arc::new(Mutex::new(EventStore::load(None))));
        assert!(import_codex_tasks(&database, &index, &store, Utc::now()).is_none());
        let snapshot = store.0.lock().unwrap().snapshot();
        assert!(snapshot.agents.is_empty());
        assert!(store
            .0
            .lock()
            .unwrap()
            .completion_inbox(0)
            .completions
            .is_empty());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn card_contract_check_reports_all_eight_checks_true() {
        if let Err(error) = super::card_contract_check() {
            panic!(
                "card_contract_check failed on {}: {}",
                error.check, error.message
            );
        }
        let report = crate::card_contract_check_report("core", b"fn main() {}");
        assert_eq!(report.schema_version, 1);
        assert_eq!(report.contract, "petcrew.card-protection.v1");
        assert_eq!(report.entrypoint, "core");
        assert_eq!(report.checks.len(), 8);
        assert!(report.checks.values().all(|passed| *passed));
        for name in super::CARD_CONTRACT_CHECK_NAMES {
            assert_eq!(report.checks.get(name), Some(&true));
        }
        for key in [
            "hub.rs",
            "lib.rs",
            "native_return_protocol.rs",
            "native_return_relation.rs",
            "core_ownership.rs",
            "codex_desktop_control.rs",
            "core_main.rs",
        ] {
            assert!(
                report.source_sha256.contains_key(key),
                "missing source digest for {key}"
            );
        }
    }

    #[test]
    fn retained_idle_completed_root_navigation_is_rehydrated_after_reload() {
        let directory = temp_registry("codex-nav-rehydrate");
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let cache_path = directory.join("hub-cache.json");
        let connection = discovery_database(&database);
        let now = Utc::now();
        let thread_id = "018f0000-0000-7000-8000-0000000000a1";
        let updated_at_ms = (now - chrono::Duration::seconds(60)).timestamp_millis();
        connection
            .execute(
                "INSERT INTO threads (id, cwd, updated_at, updated_at_ms, archived) \
                 VALUES (?1, ?2, ?3, ?4, 0)",
                rusqlite::params![
                    thread_id,
                    r"C:\Projects\PetCrew",
                    now.timestamp(),
                    updated_at_ms
                ],
            )
            .unwrap();
        fs::write(
            &index,
            format!(r#"{{"id":"{thread_id}","thread_name":"Сохранённая задача","updated_at":1}}"#),
        )
        .unwrap();
        drop(connection);

        let first_store = SharedStore(Arc::new(Mutex::new(EventStore::load(Some(
            cache_path.clone(),
        )))));
        let first = import_codex_tasks(&database, &index, &first_store, now).unwrap();
        assert_eq!(first.agents.len(), 1);
        assert_eq!(first.agents[0].task, "Сохранённая задача");
        assert_eq!(first.agents[0].phase, AgentPhase::Completed);
        assert!(first.agents[0].unread);
        assert!(first.agents[0]
            .navigation
            .as_ref()
            .is_some_and(|navigation| navigation.target == thread_id));
        let retained_key = first.agents[0].key.clone();
        let first_receipts = first_store
            .0
            .lock()
            .unwrap()
            .completion_inbox(0)
            .completions
            .len();
        drop(first_store);

        let cached: CacheFile = serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
        assert_eq!(cached.agents.len(), 1);
        assert!(cached.agents[0].navigation.is_none());
        let first_cursor = cached.completion_cursor;

        let reloaded = SharedStore(Arc::new(Mutex::new(EventStore::load(Some(
            cache_path.clone(),
        )))));
        assert!(reloaded
            .0
            .lock()
            .unwrap()
            .snapshot()
            .agents
            .iter()
            .all(|agent| agent.navigation.is_none()));
        let later = now + chrono::Duration::minutes(20);
        let seen_before = reloaded.0.lock().unwrap().seen_event_ids.len();
        let restored = import_codex_tasks(&database, &index, &reloaded, later).unwrap();
        assert_eq!(restored.agents.len(), 1);
        let agent = &restored.agents[0];
        assert_eq!(agent.key, retained_key);
        assert_eq!(agent.task, "Сохранённая задача");
        assert_eq!(agent.phase, AgentPhase::Completed);
        assert!(agent.unread);
        assert!(agent.navigation.as_ref().is_some_and(|navigation| {
            navigation.kind == "task" && navigation.target == thread_id
        }));
        {
            let store = reloaded.0.lock().unwrap();
            assert_eq!(store.snapshot().agents.len(), 1);
            assert_eq!(store.completion_inbox(0).completions.len(), first_receipts);
            assert_eq!(store.completion_cursor, first_cursor);
            assert_eq!(store.seen_event_ids.len(), seen_before);
            assert_eq!(store.persist_write_count, 1);
        }

        assert!(import_codex_tasks(&database, &index, &reloaded, later).is_none());
        {
            let store = reloaded.0.lock().unwrap();
            let agent = &store.snapshot().agents[0];
            assert!(agent.navigation.as_ref().is_some_and(|navigation| {
                navigation.kind == "task" && navigation.target == thread_id
            }));
            assert_eq!(store.persist_write_count, 1);
        }
        drop(reloaded);

        let cached: CacheFile = serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
        assert!(cached.agents[0].navigation.is_none());
        assert_eq!(cached.completion_cursor, first_cursor);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn navigation_rehydration_excludes_child_guardian_archived_and_unknown_identities() {
        let directory = temp_registry("codex-nav-rehydrate-exclusions");
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let cache_path = directory.join("hub-cache.json");
        let connection = discovery_database(&database);
        let now = Utc::now();
        let old_ms = (now - chrono::Duration::hours(2)).timestamp_millis();
        let parent_id = "018f0000-0000-7000-8000-0000000000b0";
        let child_thread = "018f0000-0000-7000-8000-0000000000b1";
        let guardian_thread = "018f0000-0000-7000-8000-0000000000b2";
        let archived_thread = "018f0000-0000-7000-8000-0000000000b3";
        let unknown_thread = "018f0000-0000-7000-8000-0000000000b4";
        connection
            .execute(
                "INSERT INTO threads \
                 (id, cwd, thread_source, source, updated_at, updated_at_ms, archived) \
                 VALUES (?1, ?2, 'subagent', ?3, ?4, ?5, 0)",
                rusqlite::params![
                    guardian_thread,
                    r"C:\Projects\PetCrew",
                    r#"{"subagent":{"other":"guardian"}}"#,
                    now.timestamp(),
                    old_ms
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO threads (id, cwd, updated_at, updated_at_ms, archived) \
                 VALUES (?1, ?2, ?3, ?4, 1)",
                rusqlite::params![
                    archived_thread,
                    r"C:\Projects\PetCrew",
                    now.timestamp(),
                    old_ms
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO threads (id, cwd, updated_at, updated_at_ms, archived) \
                 VALUES (?1, ?2, ?3, ?4, 0)",
                rusqlite::params![
                    child_thread,
                    r"C:\Projects\PetCrew",
                    now.timestamp(),
                    old_ms
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO thread_spawn_edges \
                 (parent_thread_id, child_thread_id, status) VALUES (?1, ?2, 'closed')",
                rusqlite::params![parent_id, child_thread],
            )
            .unwrap();
        drop(connection);

        let mut store = EventStore::load(Some(cache_path.clone()));
        for thread_id in [guardian_thread, archived_thread, unknown_thread] {
            let event = discovered_event(
                thread_id,
                thread_id,
                None,
                r"C:\Projects\PetCrew",
                "Исключённая задача",
                "Давно закончил",
                AgentPhase::Completed,
                old_ms,
                false,
            )
            .unwrap();
            store.apply(event).unwrap();
        }
        let malformed_session = "018f0000-0000-7000-8000-0000000000b5";
        let mut malformed = discovered_event(
            malformed_session,
            malformed_session,
            None,
            r"C:\Projects\PetCrew",
            "Повреждённый id",
            "Давно закончил",
            AgentPhase::Completed,
            old_ms,
            false,
        )
        .unwrap();
        malformed.session_id = "session:not-a-digest".to_string();
        malformed.agent_id = format!("bootstrap-root:{}", opaque_digest(malformed_session));
        store.apply(malformed).unwrap();
        for agent in store.agents.values_mut() {
            agent.navigation = None;
        }
        let expected_keys = store.agents.keys().cloned().collect::<HashSet<_>>();
        assert_eq!(expected_keys.len(), 4);
        let store = SharedStore(Arc::new(Mutex::new(store)));

        let snapshot = import_codex_tasks(&database, &index, &store, now).unwrap();

        assert!(snapshot
            .agents
            .iter()
            .all(|agent| agent.navigation.is_none()));
        let remaining = store
            .0
            .lock()
            .unwrap()
            .snapshot()
            .agents
            .into_iter()
            .map(|agent| agent.key)
            .collect::<HashSet<_>>();
        let guardian_key = recover_codex_root_key(guardian_thread);
        assert!(!remaining.contains(&guardian_key));
        assert_eq!(remaining.len(), 3);
        assert!(remaining.len() < expected_keys.len());
        assert!(store
            .0
            .lock()
            .unwrap()
            .snapshot()
            .agents
            .iter()
            .all(|agent| agent.navigation.is_none()));
        fs::remove_dir_all(directory).unwrap();
    }

    fn codex_turn_event(
        event_id: &str,
        sequence: u64,
        root_thread: &str,
        turn_id: &str,
        task: &str,
        result: &str,
        occurred_at: &str,
        target: &str,
    ) -> AgentEvent {
        let mut event = sample_event(event_id, sequence);
        event.provider = Provider::Codex;
        event.session_id = format!("session:{}", opaque_digest(root_thread));
        event.agent_id = format!("turn:{}", opaque_digest(turn_id));
        event.occurred_at = occurred_at.to_string();
        event.event_type = EventType::Completed;
        event.payload.phase = Some(AgentPhase::Completed);
        event.payload.progress = None;
        event.payload.current_action = Some("Закончил ход".to_string());
        event.payload.task = Some(TaskPayload {
            title: task.to_string(),
            detail: None,
        });
        event.payload.result = Some(ResultPayload {
            summary: result.to_string(),
            outcome: ResultOutcome::Success,
            completed_at: occurred_at.to_string(),
            unread: true,
        });
        event.payload.navigation = Some(NavigationPayload {
            kind: "task".to_string(),
            label: "Открыть в Codex".to_string(),
            target: target.to_string(),
        });
        event
    }

    #[test]
    fn retained_completed_turn_cards_rehydrate_navigation_for_shared_roots() {
        let directory = temp_registry("codex-nav-turn-rehydrate");
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let cache_path = directory.join("hub-cache.json");
        let connection = discovery_database(&database);
        let now = Utc::now();
        let old_ms = (now - chrono::Duration::hours(2)).timestamp_millis();
        let old_at = DateTime::<Utc>::from_timestamp_millis(old_ms)
            .unwrap()
            .to_rfc3339();
        let root_a = "018f0000-0000-7000-8000-0000000000c1";
        let root_b = "018f0000-0000-7000-8000-0000000000c2";
        for thread_id in [root_a, root_b] {
            connection
                .execute(
                    "INSERT INTO threads (id, cwd, updated_at, updated_at_ms, archived) \
                     VALUES (?1, ?2, ?3, ?4, 0)",
                    rusqlite::params![thread_id, r"C:\Projects\PetCrew", now.timestamp(), old_ms],
                )
                .unwrap();
        }
        drop(connection);

        let mut store = EventStore::load(Some(cache_path.clone()));
        let placeholder = discovered_event(
            root_a,
            root_a,
            None,
            r"C:\Projects\PetCrew",
            "Корневая карточка",
            "Давно закончил",
            AgentPhase::Completed,
            old_ms,
            false,
        )
        .unwrap();
        store.apply(placeholder).unwrap();
        // Legacy-cache fixture: live turn admission removes the recovered
        // bootstrap root, so retain its stored snapshot for explicit reinsert.
        let retained_placeholder = store
            .agents
            .get(&recover_codex_root_key(root_a))
            .cloned()
            .unwrap();
        for (index, (root_thread, turn_id, task, result)) in [
            (root_a, "turn-rehydrate-a1", "Сбор отчёта", "Отчёт собран"),
            (
                root_a,
                "turn-rehydrate-a2",
                "Обновление вики",
                "Страница обновлена",
            ),
            (
                root_b,
                "turn-rehydrate-b1",
                "Синхронизация",
                "Синхронизация завершена",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let event = codex_turn_event(
                &format!("nav-turn-rehydrate-{index}"),
                old_ms.unsigned_abs() + index as u64 + 1,
                root_thread,
                turn_id,
                task,
                result,
                &old_at,
                root_thread,
            );
            store.apply(event).unwrap();
        }
        // Reinsert the retained root exactly as a historical cache would hold
        // it alongside the retained human turns (fixture-only dedup bypass).
        store
            .agents
            .insert(retained_placeholder.key.clone(), retained_placeholder);
        assert_eq!(store.agents.len(), 4);
        let keys_before = {
            let mut keys = store.agents.keys().cloned().collect::<Vec<_>>();
            keys.sort();
            keys
        };
        let expected_agent_ids = [
            format!("bootstrap-root:{}", opaque_digest(root_a)),
            format!("turn:{}", opaque_digest("turn-rehydrate-a1")),
            format!("turn:{}", opaque_digest("turn-rehydrate-a2")),
            format!("turn:{}", opaque_digest("turn-rehydrate-b1")),
        ];
        for agent in store.agents.values_mut() {
            agent.navigation = None;
        }
        store.persist();
        drop(store);

        let reloaded = SharedStore(Arc::new(Mutex::new(EventStore::load(Some(
            cache_path.clone(),
        )))));
        {
            let store = reloaded.0.lock().unwrap();
            assert_eq!(store.snapshot().agents.len(), 4);
            assert!(store
                .snapshot()
                .agents
                .iter()
                .all(|agent| agent.navigation.is_none()));
            for agent_id in &expected_agent_ids {
                assert!(
                    store
                        .snapshot()
                        .agents
                        .iter()
                        .any(|agent| &agent.agent_id == agent_id),
                    "missing retained card for {agent_id}"
                );
            }
        }
        let seen_before = reloaded.0.lock().unwrap().seen_event_ids.len();
        let receipts_before = reloaded
            .0
            .lock()
            .unwrap()
            .completion_inbox(0)
            .completions
            .len();
        let cursor_before = reloaded.0.lock().unwrap().completion_cursor;
        let snapshots_before = reloaded
            .0
            .lock()
            .unwrap()
            .snapshot()
            .agents
            .into_iter()
            .map(|agent| {
                (
                    agent.key.clone(),
                    agent.task.clone(),
                    agent.phase,
                    agent.unread,
                    agent.updated_at.clone(),
                )
            })
            .collect::<Vec<_>>();

        let restored = import_codex_tasks(&database, &index, &reloaded, now).unwrap();

        assert_eq!(restored.agents.len(), 4);
        for agent in &restored.agents {
            let expected_target = if agent.agent_id == expected_agent_ids[0]
                || agent.agent_id == expected_agent_ids[1]
                || agent.agent_id == expected_agent_ids[2]
            {
                root_a
            } else if agent.agent_id == expected_agent_ids[3] {
                root_b
            } else {
                panic!("unexpected retained agent {}", agent.agent_id);
            };
            assert!(agent.navigation.as_ref().is_some_and(|navigation| {
                navigation.kind == "task" && navigation.target == expected_target
            }));
        }
        {
            let store = reloaded.0.lock().unwrap();
            let snapshots_after = store
                .snapshot()
                .agents
                .into_iter()
                .map(|agent| {
                    (
                        agent.key.clone(),
                        agent.task.clone(),
                        agent.phase,
                        agent.unread,
                        agent.updated_at.clone(),
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(snapshots_after, snapshots_before);
            assert_eq!(
                store
                    .snapshot()
                    .agents
                    .into_iter()
                    .map(|agent| agent.key)
                    .collect::<Vec<_>>(),
                keys_before.clone()
            );
            assert_eq!(store.seen_event_ids.len(), seen_before);
            assert_eq!(store.completion_inbox(0).completions.len(), receipts_before);
            assert_eq!(store.completion_cursor, cursor_before);
            assert_eq!(store.persist_write_count, 1);
        }

        assert!(import_codex_tasks(&database, &index, &reloaded, now).is_none());
        {
            let store = reloaded.0.lock().unwrap();
            assert!(store
                .snapshot()
                .agents
                .iter()
                .all(|agent| agent.navigation.is_some()));
            assert_eq!(store.persist_write_count, 1);
        }
        drop(reloaded);

        let cached: CacheFile = serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
        assert_eq!(cached.agents.len(), 4);
        assert!(cached.agents.iter().all(|agent| agent.navigation.is_none()));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn navigation_rehydration_requires_valid_thread_id_and_agent_identity() {
        let directory = temp_registry("codex-nav-rehydrate-identity");
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let cache_path = directory.join("hub-cache.json");
        let connection = discovery_database(&database);
        let now = Utc::now();
        let old_ms = (now - chrono::Duration::hours(2)).timestamp_millis();
        let old_at = DateTime::<Utc>::from_timestamp_millis(old_ms)
            .unwrap()
            .to_rfc3339();
        let invalid_thread = "not-a-uuid-codex-thread";
        let valid_thread = "018f0000-0000-7000-8000-0000000000c9";
        for thread_id in [invalid_thread, valid_thread] {
            connection
                .execute(
                    "INSERT INTO threads (id, cwd, updated_at, updated_at_ms, archived) \
                     VALUES (?1, ?2, ?3, ?4, 0)",
                    rusqlite::params![thread_id, r"C:\Projects\PetCrew", now.timestamp(), old_ms],
                )
                .unwrap();
        }
        drop(connection);

        let mut store = EventStore::load(Some(cache_path.clone()));
        let valid_event = codex_turn_event(
            "nav-identity-valid-turn",
            old_ms.unsigned_abs() + 1,
            valid_thread,
            "turn-identity-valid",
            "Проверка навигации",
            "Навигация проверена",
            &old_at,
            valid_thread,
        );
        let valid_key = valid_event.key();
        store.apply(valid_event).unwrap();

        let invalid_event = discovered_event(
            invalid_thread,
            invalid_thread,
            None,
            r"C:\Projects\PetCrew",
            "Невалидный UUID",
            "Давно закончил",
            AgentPhase::Completed,
            old_ms,
            false,
        )
        .unwrap();
        let invalid_key = invalid_event.key();
        store.apply(invalid_event).unwrap();

        let mut malformed_bootstrap = discovered_event(
            valid_thread,
            valid_thread,
            None,
            r"C:\Projects\PetCrew",
            "Повреждённый bootstrap",
            "Давно закончил",
            AgentPhase::Completed,
            old_ms,
            false,
        )
        .unwrap();
        malformed_bootstrap.agent_id = "bootstrap-root:not-a-digest".to_string();
        let malformed_bootstrap_key = malformed_bootstrap.key();
        store.apply(malformed_bootstrap).unwrap();

        let mut malformed_turn = codex_turn_event(
            "nav-identity-malformed-turn",
            old_ms.unsigned_abs() + 2,
            valid_thread,
            "turn-identity-malformed",
            "Повреждённый turn",
            "Turn повреждён",
            &old_at,
            valid_thread,
        );
        malformed_turn.agent_id = "turn:not-a-digest".to_string();
        let malformed_turn_key = malformed_turn.key();
        store.apply(malformed_turn).unwrap();

        let generic_event = codex_turn_event(
            "nav-identity-generic-hook",
            old_ms.unsigned_abs() + 3,
            valid_thread,
            "turn-identity-generic",
            "Семантика до мутации",
            "Результат до мутации",
            &old_at,
            valid_thread,
        );
        let generic_key = generic_event.key();
        store.apply(generic_event).unwrap();
        {
            let agent = store.agents.get_mut(&generic_key).unwrap();
            agent.task = "Задача Codex".to_string();
            agent.current_action = "Задача завершена".to_string();
            agent.result = Some("Задача завершена".to_string());
            assert!(super::is_cached_generic_codex_hook_turn(agent));
        }

        let mut child_event = discovered_event(
            valid_thread,
            valid_thread,
            None,
            r"C:\Projects\PetCrew",
            "Дочерняя карточка",
            "Давно закончил",
            AgentPhase::Completed,
            old_ms,
            false,
        )
        .unwrap();
        child_event.event_id = "nav-identity-child-fixture".to_string();
        let child_source_key = child_event.key();
        store.apply(child_event).unwrap();
        let child_key = {
            let mut child = store.agents.remove(&child_source_key).unwrap();
            child.agent_id = format!("bootstrap-child:{}", opaque_digest("identity-child"));
            child.key = format!("codex:{}:{}", child.session_id, child.agent_id);
            let key = child.key.clone();
            store.agents.insert(key.clone(), child);
            key
        };

        let mut relay_event = discovered_event(
            valid_thread,
            valid_thread,
            None,
            r"C:\Projects\PetCrew",
            "Relay карточка",
            "Давно закончил",
            AgentPhase::Completed,
            old_ms,
            false,
        )
        .unwrap();
        relay_event.event_id = "nav-identity-relay-fixture".to_string();
        let relay_source_key = relay_event.key();
        store.apply(relay_event).unwrap();
        let relay_key = {
            let mut relay = store.agents.remove(&relay_source_key).unwrap();
            relay.agent_id = format!("relay:{}", "a".repeat(64));
            relay.key = format!("codex:{}:{}", relay.session_id, relay.agent_id);
            let key = relay.key.clone();
            store.agents.insert(key.clone(), relay);
            key
        };

        for agent in store.agents.values_mut() {
            agent.navigation = None;
        }
        assert_eq!(store.agents.len(), 7);
        let store = SharedStore(Arc::new(Mutex::new(store)));

        let restored = import_codex_tasks(&database, &index, &store, now).unwrap();

        assert_eq!(restored.agents.len(), 7);
        let agents = restored.agents;
        let valid = agents
            .iter()
            .find(|agent| agent.key == valid_key)
            .expect("valid turn card");
        assert!(valid.navigation.as_ref().is_some_and(|navigation| {
            navigation.kind == "task" && navigation.target == valid_thread
        }));
        for excluded_key in [
            invalid_key.clone(),
            malformed_bootstrap_key.clone(),
            malformed_turn_key.clone(),
            generic_key.clone(),
            child_key.clone(),
            relay_key.clone(),
        ] {
            let agent = agents
                .iter()
                .find(|agent| agent.key == excluded_key)
                .expect("excluded card retained");
            assert!(
                agent.navigation.is_none(),
                "card {} must stay without navigation",
                agent.key
            );
        }

        assert!(import_codex_tasks(&database, &index, &store, now).is_none());
        {
            let store = store.0.lock().unwrap();
            let snapshot = store.snapshot();
            assert_eq!(snapshot.agents.len(), 7);
            assert!(snapshot
                .agents
                .iter()
                .filter(|agent| agent.key == valid_key)
                .all(|agent| agent.navigation.is_some()));
            assert!(snapshot
                .agents
                .iter()
                .filter(|agent| agent.key != valid_key)
                .all(|agent| agent.navigation.is_none()));
        }
        drop(store);

        let cached: CacheFile = serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
        assert!(cached.agents.iter().all(|agent| agent.navigation.is_none()));
        fs::remove_dir_all(directory).unwrap();
    }

    fn opencode_provider_navigation(target: &str) -> NavigationPayload {
        NavigationPayload {
            kind: "provider".to_string(),
            label: "Открыть сессию".to_string(),
            target: target.to_string(),
        }
    }

    #[test]
    fn repair4_registry_import_restores_idle_opencode_root_navigation_after_cache_reload() {
        let directory = temp_registry("repair4-idle-nav");
        let registry = directory.join("registry");
        fs::create_dir_all(&registry).unwrap();
        let cache_path = directory.join("hub-cache.json");
        let digest = "e".repeat(64);
        let occurred_at = Utc::now().to_rfc3339();
        let mut event = opencode_idle_root_event(
            "repair4-idle-root-record",
            1,
            &digest,
            AgentPhase::Idle,
            EventType::Discovered,
            &occurred_at,
            &occurred_at,
        );
        event.payload.navigation =
            Some(opencode_provider_navigation(&format!("ses_idle_{digest}")));

        let mut live_store = EventStore::load(Some(cache_path.clone()));
        let live = live_store.apply(event.clone()).unwrap();
        assert_eq!(live.agents.len(), 1);
        assert!(live.agents[0]
            .navigation
            .as_ref()
            .is_some_and(|navigation| navigation.kind == "provider"));
        let expected_agents = serde_json::to_value(&live.agents).unwrap();
        let live_key = live.agents[0].key.clone();
        let cached: CacheFile = serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
        assert_eq!(cached.agents.len(), 1);
        assert!(cached.agents[0].navigation.is_none());
        drop(live_store);

        let reloaded = EventStore::load(Some(cache_path.clone()));
        assert!(reloaded.snapshot().agents[0].navigation.is_none());
        let seen_before = reloaded.seen_event_ids.len();
        let store = SharedStore(Arc::new(Mutex::new(reloaded)));
        fs::write(
            registry.join("idle-root.json"),
            serde_json::to_vec(&event).unwrap(),
        )
        .unwrap();

        let imported = import_registry(&registry, &store, Utc::now()).unwrap();

        assert_eq!(imported.agents.len(), 1);
        assert_eq!(imported.agents[0].key, live_key);
        assert_eq!(
            serde_json::to_value(&imported.agents).unwrap(),
            expected_agents
        );
        assert_eq!(imported.agents[0].phase, AgentPhase::Idle);
        assert!(imported.agents[0].result.is_none());
        assert!(!imported.agents[0].unread);
        assert_eq!(
            imported.agents[0].started_at.as_deref(),
            Some(occurred_at.as_str())
        );
        assert_eq!(imported.agents[0].updated_at, occurred_at);
        assert!(imported.agents[0]
            .navigation
            .as_ref()
            .is_some_and(|navigation| navigation.kind == "provider"));
        {
            let guarded = store.0.lock().unwrap();
            assert_eq!(guarded.seen_event_ids.len(), seen_before);
            assert_eq!(guarded.completion_cursor, 0);
            assert_eq!(guarded.completion_inbox(0).completions.len(), 0);
        }

        assert!(import_registry(&registry, &store, Utc::now()).is_none());
        assert!(store.0.lock().unwrap().snapshot().agents[0]
            .navigation
            .as_ref()
            .is_some_and(|navigation| navigation.kind == "provider"));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn repair4_registry_import_restores_completed_opencode_root_navigation_after_cache_reload() {
        let directory = temp_registry("repair4-completed-nav");
        let registry = directory.join("registry");
        fs::create_dir_all(&registry).unwrap();
        let cache_path = directory.join("hub-cache.json");
        let digest = "a7".repeat(32);
        let occurred_at = Utc::now().to_rfc3339();
        let started_at = (Utc::now() - chrono::Duration::minutes(7)).to_rfc3339();
        let mut event = completed_event(0, true);
        event.event_id = "repair4-completed-root-record".to_string();
        event.occurred_at = occurred_at.clone();
        event.provider = Provider::Opencode;
        event.session_id = format!("session:{digest}");
        event.agent_id = format!("root:{digest}");
        event.parent_agent_id = None;
        event.payload.phase = Some(AgentPhase::Completed);
        event.payload.started_at = Some(started_at.clone());
        event.payload.result.as_mut().unwrap().completed_at = occurred_at.clone();
        event.payload.navigation =
            Some(opencode_provider_navigation(&format!("ses_done_{digest}")));

        let mut live_store = EventStore::load(Some(cache_path.clone()));
        let live = live_store.apply(event.clone()).unwrap();
        assert_eq!(live.agents.len(), 1);
        assert_eq!(live.agents[0].phase, AgentPhase::Completed);
        assert!(live.agents[0].unread);
        let expected_agents = serde_json::to_value(&live.agents).unwrap();
        let live_key = live.agents[0].key.clone();
        let cached: CacheFile = serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
        assert_eq!(cached.agents.len(), 1);
        assert!(cached.agents[0].navigation.is_none());
        assert_eq!(cached.completion_cursor, 1);
        drop(live_store);

        let reloaded = EventStore::load(Some(cache_path.clone()));
        assert!(reloaded.snapshot().agents[0].navigation.is_none());
        let seen_before = reloaded.seen_event_ids.len();
        let store = SharedStore(Arc::new(Mutex::new(reloaded)));
        fs::write(
            registry.join("completed-root.json"),
            serde_json::to_vec(&event).unwrap(),
        )
        .unwrap();

        let imported = import_registry(&registry, &store, Utc::now()).unwrap();

        assert_eq!(imported.agents.len(), 1);
        assert_eq!(imported.agents[0].key, live_key);
        assert_eq!(
            serde_json::to_value(&imported.agents).unwrap(),
            expected_agents
        );
        assert_eq!(imported.agents[0].phase, AgentPhase::Completed);
        assert!(imported.agents[0].unread);
        assert_eq!(imported.agents[0].result.as_deref(), Some("Готово 0"));
        assert_eq!(
            imported.agents[0].started_at.as_deref(),
            Some(started_at.as_str())
        );
        assert_eq!(imported.agents[0].updated_at, occurred_at);
        assert!(imported.agents[0]
            .navigation
            .as_ref()
            .is_some_and(|navigation| navigation.kind == "provider"));
        {
            let guarded = store.0.lock().unwrap();
            assert_eq!(guarded.seen_event_ids.len(), seen_before);
            assert_eq!(guarded.completion_cursor, 1);
            assert_eq!(guarded.completion_inbox(0).completions.len(), 1);
        }

        assert!(import_registry(&registry, &store, Utc::now()).is_none());
        {
            let guarded = store.0.lock().unwrap();
            assert_eq!(guarded.completion_cursor, 1);
            assert_eq!(guarded.completion_inbox(0).completions.len(), 1);
            assert!(guarded.snapshot().agents[0].navigation.is_some());
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn repair4_restore_registry_navigation_helper_stays_inert_on_mismatched_roots() {
        let digest = "d5".repeat(32);
        let occurred_at = Utc::now().to_rfc3339();
        let navigation = opencode_provider_navigation(&format!("ses_probe_{digest}"));
        let probe = |event_id: &str| {
            let mut event = opencode_idle_root_event(
                event_id,
                2,
                &digest,
                AgentPhase::Idle,
                EventType::Discovered,
                &occurred_at,
                &occurred_at,
            );
            event.payload.navigation = Some(navigation.clone());
            event
        };
        let assert_inert = |store: &mut EventStore, event: &AgentEvent, label: &str| {
            let before = serde_json::to_value(store.snapshot()).unwrap();
            assert!(
                !store.restore_registry_opencode_navigation(event),
                "{label}"
            );
            assert_eq!(
                serde_json::to_value(store.snapshot()).unwrap(),
                before,
                "{label}"
            );
        };

        let mut store = EventStore::load(None);
        store
            .apply(opencode_idle_root_event(
                "repair4-b-seed",
                1,
                &digest,
                AgentPhase::Idle,
                EventType::Discovered,
                &occurred_at,
                &occurred_at,
            ))
            .unwrap();
        assert!(store.snapshot().agents[0].navigation.is_none());

        let mut missing_navigation = probe("repair4-b-no-navigation");
        missing_navigation.payload.navigation = None;
        assert_inert(
            &mut store,
            &missing_navigation,
            "missing provider navigation",
        );

        let mut task_navigation = probe("repair4-b-task-navigation");
        task_navigation.payload.navigation = Some(NavigationPayload {
            kind: "task".to_string(),
            label: "Открыть в Codex".to_string(),
            target: "thread-target".to_string(),
        });
        assert_inert(&mut store, &task_navigation, "non-provider navigation kind");

        let mut child_event = probe("repair4-b-child-event");
        child_event.parent_agent_id = Some(format!("parent:{digest}"));
        assert_inert(&mut store, &child_event, "child event");

        let mut wrong_session = probe("repair4-b-wrong-session");
        wrong_session.session_id = format!("session:{}", "0".repeat(64));
        assert_inert(&mut store, &wrong_session, "wrong session digest");

        let mut wrong_root = probe("repair4-b-wrong-root");
        wrong_root.agent_id = format!("turn:{digest}");
        assert_inert(&mut store, &wrong_root, "wrong root identity");

        let mut wrong_provider = probe("repair4-b-wrong-provider");
        wrong_provider.provider = Provider::Simulator;
        assert_inert(&mut store, &wrong_provider, "wrong provider");

        let mut missing_start = probe("repair4-b-missing-start");
        missing_start.payload.started_at = None;
        assert_inert(&mut store, &missing_start, "missing started_at");

        let mut changed_start = probe("repair4-b-changed-start");
        changed_start.payload.started_at =
            Some((Utc::now() + chrono::Duration::minutes(1)).to_rfc3339());
        assert_inert(&mut store, &changed_start, "changed started_at");

        let mut mismatched_phase = probe("repair4-b-mismatched-phase");
        mismatched_phase.payload.phase = Some(AgentPhase::Working);
        assert_inert(&mut store, &mismatched_phase, "mismatched phase");

        let mut mismatched_updated = probe("repair4-b-mismatched-updated");
        mismatched_updated.occurred_at = (Utc::now() + chrono::Duration::minutes(1)).to_rfc3339();
        assert_inert(&mut store, &mismatched_updated, "mismatched updated_at");

        let mut unknown_key = probe("repair4-b-unknown-key");
        unknown_key.session_id = format!("session:{}", "7".repeat(64));
        unknown_key.agent_id = format!("root:{}", "7".repeat(64));
        assert_inert(&mut store, &unknown_key, "unknown key creates no card");

        let mut child_store = EventStore::load(None);
        let mut child_seed = probe("repair4-b-child-seed");
        child_seed.payload.navigation = None;
        child_seed.parent_agent_id = Some(format!("parent:{digest}"));
        child_store.apply(child_seed).unwrap();
        assert!(child_store.snapshot().agents[0].parent_agent_id.is_some());
        assert_inert(
            &mut child_store,
            &probe("repair4-b-child-probe"),
            "existing child card",
        );

        let original_navigation = NavigationPayload {
            kind: "provider".to_string(),
            label: "Старая ссылка".to_string(),
            target: "ses_old_reference".to_string(),
        };
        let mut nav_store = EventStore::load(None);
        let mut nav_seed = probe("repair4-b-navigation-seed");
        nav_seed.payload.navigation = Some(original_navigation.clone());
        nav_store.apply(nav_seed).unwrap();
        assert_inert(
            &mut nav_store,
            &probe("repair4-b-navigation-probe"),
            "existing navigation",
        );
        assert_eq!(
            nav_store.snapshot().agents[0].navigation,
            Some(original_navigation)
        );

        let exact = probe("repair4-b-exact-root");
        let before = serde_json::to_value(store.snapshot()).unwrap();
        assert!(store.restore_registry_opencode_navigation(&exact));
        let mut after = serde_json::to_value(store.snapshot()).unwrap();
        assert_eq!(
            after["revision"].as_u64(),
            before["revision"].as_u64().map(|revision| revision + 1)
        );
        after["agents"][0]["navigation"] = serde_json::Value::Null;
        assert_eq!(after["agents"], before["agents"]);
        assert!(store.snapshot().agents[0]
            .navigation
            .as_ref()
            .is_some_and(|navigation| navigation.kind == "provider"));
    }

    fn seed_codex_rehydrated_root_card(name: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf, String) {
        let directory = temp_registry(name);
        let database = directory.join("state_5.sqlite");
        let index = directory.join("session_index.jsonl");
        let cache_path = directory.join("hub-cache.json");
        let connection = discovery_database(&database);
        let now = Utc::now();
        let thread_id = "018f0000-0000-7000-8000-0000000000c7";
        let updated_at_ms = (now - chrono::Duration::seconds(60)).timestamp_millis();
        connection
            .execute(
                "INSERT INTO threads (id, cwd, updated_at, updated_at_ms, archived) \
                 VALUES (?1, ?2, ?3, ?4, 0)",
                rusqlite::params![
                    thread_id,
                    r"C:\Projects\PetCrew",
                    now.timestamp(),
                    updated_at_ms
                ],
            )
            .unwrap();
        fs::write(
            &index,
            format!(r#"{{"id":"{thread_id}","thread_name":"Сохранённая задача","updated_at":1}}"#),
        )
        .unwrap();
        drop(connection);

        let store = SharedStore(Arc::new(Mutex::new(EventStore::load(Some(
            cache_path.clone(),
        )))));
        let snapshot = import_codex_tasks(&database, &index, &store, now).unwrap();
        assert_eq!(snapshot.agents.len(), 1);
        assert!(snapshot.agents[0].navigation.is_some());
        drop(store);

        let cached: CacheFile = serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
        assert_eq!(cached.agents.len(), 1);
        assert!(cached.agents[0].navigation.is_none());
        (
            directory,
            database,
            index,
            cache_path,
            thread_id.to_string(),
        )
    }

    fn age_retained_thread_and_flood_threads(database: &Path, thread_id: &str, benign_rows: usize) {
        let now = Utc::now();
        let aged = now - chrono::Duration::hours(30);
        let benign = now - chrono::Duration::days(100);
        let mut connection = Connection::open(database).unwrap();
        let transaction = connection.transaction().unwrap();
        let updated = transaction
            .execute(
                "UPDATE threads SET updated_at = ?1, updated_at_ms = ?2 WHERE id = ?3",
                rusqlite::params![aged.timestamp(), aged.timestamp_millis(), thread_id],
            )
            .unwrap();
        assert_eq!(updated, 1);
        {
            let mut statement = transaction
                .prepare(
                    "INSERT INTO threads (id, cwd, updated_at, updated_at_ms, archived) \
                     VALUES (?1, ?2, ?3, ?4, 0)",
                )
                .unwrap();
            for row in 0..benign_rows {
                let id = format!("benign-nav-{row:06}");
                statement
                    .execute(rusqlite::params![
                        id,
                        r"C:\Projects\PetCrew",
                        benign.timestamp(),
                        benign.timestamp_millis()
                    ])
                    .unwrap();
            }
        }
        transaction.commit().unwrap();
    }

    #[test]
    fn repair4_codex_rehydrate_restores_navigation_with_11600_benign_rows() {
        let (directory, database, index, cache_path, thread_id) =
            seed_codex_rehydrated_root_card("repair4-codex-nav-11600");

        let reloaded = EventStore::load(Some(cache_path));
        assert!(reloaded.snapshot().agents[0].navigation.is_none());
        let store = SharedStore(Arc::new(Mutex::new(reloaded)));

        age_retained_thread_and_flood_threads(&database, &thread_id, 11_600);

        let now = Utc::now();
        let imported = import_codex_tasks(&database, &index, &store, now).unwrap();

        assert_eq!(imported.agents.len(), 1);
        assert_eq!(imported.agents[0].task, "Сохранённая задача");
        assert_eq!(imported.agents[0].phase, AgentPhase::Completed);
        assert!(imported.agents[0].unread);
        assert!(imported.agents[0]
            .navigation
            .as_ref()
            .is_some_and(|navigation| {
                navigation.kind == "task" && navigation.target == thread_id
            }));

        assert!(import_codex_tasks(&database, &index, &store, now).is_none());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn repair4_navigation_identity_scan_restores_at_50000_rows_and_fails_closed_above() {
        let (exact_directory, exact_database, exact_index, exact_cache, exact_thread) =
            seed_codex_rehydrated_root_card("repair4-nav-cap-exact");
        let reloaded = EventStore::load(Some(exact_cache));
        assert!(reloaded.snapshot().agents[0].navigation.is_none());
        let exact_store = SharedStore(Arc::new(Mutex::new(reloaded)));
        age_retained_thread_and_flood_threads(&exact_database, &exact_thread, 49_999);
        let now = Utc::now();
        let imported =
            import_codex_tasks(&exact_database, &exact_index, &exact_store, now).unwrap();
        assert_eq!(imported.agents.len(), 1);
        assert!(imported.agents[0]
            .navigation
            .as_ref()
            .is_some_and(|navigation| {
                navigation.kind == "task" && navigation.target == exact_thread
            }));
        fs::remove_dir_all(exact_directory).unwrap();

        let (over_directory, over_database, over_index, over_cache, over_thread) =
            seed_codex_rehydrated_root_card("repair4-nav-cap-over");
        let reloaded = EventStore::load(Some(over_cache));
        assert!(reloaded.snapshot().agents[0].navigation.is_none());
        let over_store = SharedStore(Arc::new(Mutex::new(reloaded)));
        age_retained_thread_and_flood_threads(&over_database, &over_thread, 50_000);
        let now = Utc::now();
        assert!(import_codex_tasks(&over_database, &over_index, &over_store, now).is_none());
        {
            let guarded = over_store.0.lock().unwrap();
            let snapshot = guarded.snapshot();
            assert_eq!(snapshot.agents.len(), 1);
            assert_eq!(snapshot.agents[0].phase, AgentPhase::Completed);
            assert!(snapshot.agents[0].navigation.is_none());
        }
        fs::remove_dir_all(over_directory).unwrap();
    }
}
