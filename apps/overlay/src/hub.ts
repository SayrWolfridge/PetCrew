import { invoke } from "@tauri-apps/api/core";
import type {
  AgentPhase,
  AgentProgress,
  ChangeSummary,
  DemoAgent,
  HubConnection,
  HubSnapshot,
  Provider,
} from "./types";

interface EventPayload {
  project?: { id: string; name: string; path?: string | null };
  task?: { title: string; detail?: string | null };
  phase?: AgentPhase;
  progress?: {
    kind: AgentProgress["kind"];
    current?: number;
    total?: number;
    label: string;
    source: AgentProgress["source"];
  };
  change_summary?: ChangeSummary;
  current_action?: string;
  attention?: {
    kind: "input" | "approval" | "blocked" | "failure";
    summary: string;
    requested_at: string;
  };
  result?: {
    summary: string;
    outcome: "success" | "failure" | "cancelled";
    completed_at: string;
    unread: boolean;
  };
}

export interface AgentEventEnvelope {
  protocol_version: "1.0";
  event_id: string;
  sequence: number;
  occurred_at: string;
  provider: Provider;
  session_id: string;
  agent_id: string;
  parent_agent_id: string | null;
  event_type:
    | "agent.discovered"
    | "agent.started"
    | "agent.progress"
    | "agent.activity"
    | "agent.attention_requested"
    | "agent.attention_resolved"
    | "agent.completed"
    | "agent.failed"
    | "agent.cancelled";
  payload: EventPayload;
}

export function getHubConnection(retry = false) {
  return invoke<HubConnection>("get_hub_connection", { retry });
}

function authorizedHeaders(connection: HubConnection) {
  return { Authorization: `Bearer ${connection.token}` };
}

export async function getHubSnapshot(connection: HubConnection, signal?: AbortSignal) {
  const controller = new AbortController();
  let timedOut = false;
  const abortFromParent = () => controller.abort(signal?.reason);
  if (signal?.aborted) abortFromParent();
  else signal?.addEventListener("abort", abortFromParent, { once: true });
  const timeout = window.setTimeout(() => {
    timedOut = true;
    controller.abort(new DOMException("snapshot timeout", "TimeoutError"));
  }, 5000);

  try {
    const response = await fetch(`${connection.endpoint}/v1/snapshot`, {
      headers: authorizedHeaders(connection),
      signal: controller.signal,
    });
    if (!response.ok) throw new Error(`hub_snapshot_http_${response.status}`);
    return (await response.json()) as HubSnapshot;
  } catch (error) {
    if (timedOut) throw new Error("hub_snapshot_timeout");
    throw error;
  } finally {
    window.clearTimeout(timeout);
    signal?.removeEventListener("abort", abortFromParent);
  }
}

function snapshotsFromSseChunk(
  buffer: string,
  listener: (snapshot: HubSnapshot) => void,
): { remainder: string; revision?: number } {
  const blocks = buffer.split(/\r?\n\r?\n/);
  const remainder = blocks.pop() ?? "";
  let revision: number | undefined;
  for (const block of blocks) {
    const lines = block.split(/\r?\n/);
    if (!lines.some((line) => line === "event: snapshot")) continue;
    const data = lines
      .filter((line) => line.startsWith("data:"))
      .map((line) => line.slice(5).trimStart())
      .join("\n");
    if (!data) continue;
    const snapshot = JSON.parse(data) as HubSnapshot;
    revision = Math.max(revision ?? 0, snapshot.revision);
    listener(snapshot);
  }
  return { remainder, revision };
}

export type HubConnectionStatus = "connecting" | "online";

export function subscribeToHub(
  onConnection: (connection: HubConnection) => void,
  listener: (snapshot: HubSnapshot) => void,
  onStatus: (status: HubConnectionStatus) => void,
  retryOwner = false,
  onStartupIssue?: (code: string) => void,
) {
  const controller = new AbortController();

  void (async () => {
    while (!controller.signal.aborted) {
      try {
        onStatus("connecting");
        const connection = await getHubConnection(retryOwner);
        const snapshot = await getHubSnapshot(connection, controller.signal);
        if (controller.signal.aborted) break;

        // A full snapshot is the cursor boundary for this connection. This also
        // handles Core restarts whose new listener has a lower revision number.
        let revision = snapshot.revision;
        onConnection(connection);
        listener(snapshot);
        onStatus("online");

        const response = await fetch(
          `${connection.endpoint}/v1/snapshots/stream?after=${revision}`,
          {
            headers: authorizedHeaders(connection),
            signal: controller.signal,
          },
        );
        if (!response.ok || !response.body) {
          throw new Error(`hub_snapshot_stream_http_${response.status}`);
        }
        const reader = response.body.getReader();
        try {
          const decoder = new TextDecoder();
          let buffer = "";
          while (!controller.signal.aborted) {
            const { done, value } = await reader.read();
            if (done) break;
            buffer += decoder.decode(value, { stream: true });
            const parsed = snapshotsFromSseChunk(buffer, listener);
            buffer = parsed.remainder;
            revision = Math.max(revision, parsed.revision ?? revision);
          }
        } finally {
          try {
            await reader.cancel();
          } catch {
            // The stream can already be errored or cancelled during teardown.
          }
          try {
            reader.releaseLock();
          } catch {
            // A failed read may already have released the stream lock.
          }
        }
      } catch (error) {
        if (controller.signal.aborted) break;
        if (typeof error === "string" && error.startsWith("core_") && onStartupIssue) {
          onStartupIssue(error);
          return;
        }
        console.error("Поток снимков PetCrew временно недоступен", error);
      }
      if (controller.signal.aborted) break;
      onStatus("connecting");
      await new Promise<void>((resolve) => {
        const finish = () => {
          window.clearTimeout(timer);
          controller.signal.removeEventListener("abort", finish);
          resolve();
        };
        const timer = window.setTimeout(finish, 1000);
        controller.signal.addEventListener("abort", finish, { once: true });
      });
    }
  })();

  return () => controller.abort();
}

export async function acknowledgeHubAgent(connection: HubConnection, key: string) {
  const response = await fetch(`${connection.endpoint}/v1/acknowledgements`, {
    method: "POST",
    headers: {
      ...authorizedHeaders(connection),
      "Content-Type": "application/json",
    },
    body: JSON.stringify({ key }),
  });
  if (!response.ok) throw new Error(`hub_acknowledgement_http_${response.status}`);
  return (await response.json()) as HubSnapshot;
}

export async function resetHubMonitor(connection: HubConnection) {
  const response = await fetch(`${connection.endpoint}/v1/monitor/reset`, {
    method: "POST",
    headers: authorizedHeaders(connection),
  });
  if (!response.ok) throw new Error(`hub_monitor_reset_http_${response.status}`);
  return (await response.json()) as HubSnapshot;
}

export function openCodexThread(threadId: string) {
  return invoke<void>("open_codex_thread", { threadId });
}

export function openOpenCodeProject(directory: string) {
  return invoke<void>("open_opencode_project", { directory });
}

export interface RelayHealth {
  healthy: boolean;
  relay_ready: boolean;
  opencode_ready: boolean;
}

export function getRelayHealth() {
  return invoke<RelayHealth>("get_relay_health");
}

export function recoverRelay() {
  return invoke<RelayHealth>("recover_relay");
}

export interface CodexRestartResult {
  old_pid: number;
  new_pid: number;
  snapshot_path: string;
  route: "targeted_attempt" | "desktop_restarted";
  target_pid: number | null;
}

export interface CodexPressureResult {
  rpc_request_evidence?: import("./codex-request-guidance").RequestTraceProjection;
  desktop_pid: number;
  app_server_pid: number;
  descendant_count: number;
  direct_child_count: number;
  runtime_cohort_count: number;
  direct_child_names: Array<{ name: string; count: number }>;
  recent_signals: string[];
  suspected_thread_ids: string[];
  tool_app_server_count: number;
  orphan_tool_app_server_count: number;
  orphan_tool_app_server_pids: number[];
  inspected_at?: string;
  diagnostic_evidence?: {
    status: "available" | "missing" | "unreadable" | "oversized" | "partial" | "generation_unknown";
    latest_event_at: string | null;
    last_failure: { code: string; occurred_at: string } | null;
  };
  rpc_response_evidence?: {
    status: "recent_response" | "stale_response" | "unknown";
    source_status: "available" | "missing" | "unreadable" | "partial" | "generation_unknown";
    last_response_at: string | null;
    last_method: string | null;
    age_seconds: number | null;
  };
}

export function inspectCodexPressure() {
  return invoke<CodexPressureResult>("inspect_codex_pressure");
}

export interface OrphanCleanupResult {
  snapshot_path: string | null;
  terminated_pids: number[];
}

export function cleanupOrphanToolAppServers() {
  return invoke<OrphanCleanupResult>("cleanup_orphan_tool_app_servers");
}

export function restartCodexDesktop() {
  return invoke<CodexRestartResult>("restart_codex_desktop");
}

export interface AuthRecoveryResult {
  status: "healthy" | "evidence_incomplete" | "replacement_auth_confirmed" | "replacement_awaiting_auth" | "replacement_missing" | "awaiting_user_message" | "desktop_identity_changed";
  desktop_pid: number | null;
  previous_server_pid: number | null;
  replacement_server_pid: number | null;
  snapshot_path: string | null;
  remaining_tool_descendants: number | null;
  detail: string;
}

export function recoverCodexAuth() {
  return invoke<AuthRecoveryResult>("recover_codex_auth");
}

export async function sendHubEvent(connection: HubConnection, event: AgentEventEnvelope) {
  const controller = new AbortController();
  const timeout = window.setTimeout(() => controller.abort(), 1800);
  try {
    const response = await fetch(`${connection.endpoint}/v1/events`, {
      method: "POST",
      headers: {
        Authorization: `Bearer ${connection.token}`,
        "Content-Type": "application/json",
      },
      body: JSON.stringify(event),
      signal: controller.signal,
    });
    if (!response.ok) {
      const errorBody = (await response.json().catch(() => null)) as { error?: string } | null;
      throw new Error(errorBody?.error ?? `hub_http_${response.status}`);
    }
  } finally {
    window.clearTimeout(timeout);
  }
}

function eventProgress(agent: DemoAgent) {
  return {
    ...agent.progress,
    label: agent.current_action || "Выполняет работу",
  };
}

function demoEventType(agent: DemoAgent): AgentEventEnvelope["event_type"] {
  if (agent.phase === "completed") return "agent.completed";
  if (agent.phase === "failed") return "agent.failed";
  if (agent.phase === "cancelled") return "agent.cancelled";
  if (
    agent.phase === "waiting_input" ||
    agent.phase === "waiting_approval" ||
    agent.phase === "blocked"
  ) {
    return "agent.attention_requested";
  }
  if (agent.phase === "queued") return "agent.discovered";
  return "agent.started";
}

function attentionKind(agent: DemoAgent): "input" | "approval" | "blocked" | "failure" {
  if (agent.phase === "waiting_approval") return "approval";
  if (agent.phase === "blocked") return "blocked";
  if (agent.phase === "failed") return "failure";
  return "input";
}

export function createInitialHubEvents(agents: DemoAgent[], runId: string): AgentEventEnvelope[] {
  return agents.map((agent, index) => {
    const occurredAt = new Date(Date.now() + index).toISOString();
    const eventType = demoEventType(agent);
    const payload: EventPayload = {
      project: { id: "petcrew-demo", name: "PetCrew · local hub" },
      task: { title: agent.task },
      phase: agent.phase,
      progress: eventProgress(agent),
      current_action: agent.current_action || agent.result || "Ожидает обновления",
    };

    if (eventType === "agent.attention_requested") {
      payload.attention = {
        kind: attentionKind(agent),
        summary: agent.current_action || "Требуется внимание",
        requested_at: occurredAt,
      };
    }
    if (
      eventType === "agent.completed" ||
      eventType === "agent.failed" ||
      eventType === "agent.cancelled"
    ) {
      payload.result = {
        summary: agent.result || "Сценарий завершён",
        outcome:
          eventType === "agent.completed"
            ? "success"
            : eventType === "agent.failed"
              ? "failure"
              : "cancelled",
        completed_at: occurredAt,
        unread: Boolean(agent.unread),
      };
    }

    return {
      protocol_version: "1.0",
      event_id: `${runId}:initial:${index}`,
      sequence: 1,
      occurred_at: occurredAt,
      provider: "simulator",
      session_id: `local-hub-demo:${runId}`,
      agent_id: `demo:${agent.agent_id}`,
      parent_agent_id: null,
      event_type: eventType,
      payload,
    };
  });
}

export function createAdvanceHubEvents(
  agents: DemoAgent[],
  runId: string,
  stepId: number,
): AgentEventEnvelope[] {
  return agents.flatMap((agent, index) => {
    if (["completed", "failed", "cancelled"].includes(agent.phase)) return [];

    const occurredAt = new Date(Date.now() + index).toISOString();
    const sequence = (agent.last_sequence ?? 0) + 1;
    let eventType: AgentEventEnvelope["event_type"] = "agent.activity";
    let phase: AgentPhase = "working";
    let currentAction = "Продолжает работу через local hub";
    let progress = agent.progress;
    let result: EventPayload["result"];

    if (agent.progress.kind === "steps" && agent.phase === "working") {
      const current = Math.min(agent.progress.current + 1, agent.progress.total);
      progress = { ...agent.progress, current };
      currentAction = `Выполняет шаг ${current} из ${agent.progress.total}`;
      eventType = "agent.progress";
      if (current === agent.progress.total) {
        eventType = "agent.completed";
        phase = "completed";
        result = {
          summary: `Закончил: ${agent.task.toLocaleLowerCase("ru")}`,
          outcome: "success",
          completed_at: occurredAt,
          unread: true,
        };
      }
    } else if (["waiting_input", "waiting_approval", "blocked"].includes(agent.phase)) {
      eventType = "agent.attention_resolved";
      currentAction = "Внимание обработано, продолжает работу";
    } else if (agent.phase === "queued" || agent.phase === "planning") {
      eventType = "agent.started";
      currentAction = "Начал выполнять задачу";
    }

    return [
      {
        protocol_version: "1.0",
        event_id: `${runId}:sequence:${sequence}:step:${stepId}:${agent.agent_id}`,
        sequence,
        occurred_at: occurredAt,
        provider: "simulator",
        session_id: agent.session_id || `local-hub-demo:${runId}`,
        agent_id: agent.agent_id,
        parent_agent_id: agent.parent_agent_id ?? null,
        event_type: eventType,
        payload: {
          phase,
          progress: { ...progress, label: currentAction },
          current_action: currentAction,
          result,
        },
      },
    ];
  });
}
