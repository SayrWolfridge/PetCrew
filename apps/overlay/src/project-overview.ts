import type { AgentPhase, DemoAgent } from "./types";
import { hasInputAttention } from "./model";

export interface OverviewTask {
  id: string;
  title: string;
  stage?: string | null;
  owner?: string | null;
  attention?: string | null;
  next_action?: string | null;
  blocker?: string | null;
  updated?: string | null;
  source_path: string;
  codex_thread_id?: string | null;
  opencode_session_id?: string | null;
}

export interface OverviewProject {
  id: string;
  project: string;
  title: string;
  workspace?: string | null;
  stage?: string | null;
  last_change?: string | null;
  next_action?: string | null;
  owner?: string | null;
  attention?: string | null;
  blocker?: string | null;
  updated?: string | null;
  source_path: string;
  codex_thread_id?: string | null;
  opencode_session_id?: string | null;
  tasks: OverviewTask[];
  coordinator_transfers?: CoordinatorTransfer[];
}

export interface CoordinatorTransfer {
  provider: "codex" | "opencode";
  source_thread_id: string;
  agent_id: string | null;
  session_id: string | null;
  completion_id: string;
  terminal_phase: "completed" | "failed" | "cancelled";
  completed_at: string;
  updated_at: string;
  state: "accepted" | "return_pending" | "retry_waiting" | "delivery_uncertain" | "working";
  source_wake_retry?: "awaiting_retry" | "retry_prepared" | null;
  terminal_recovery?: "terminal_signal_recovered" | null;
}

export interface TransferTrace {
  delay: string | null;
  action: string;
  outcome: string;
}

export interface ProjectOverviewDTO {
  schema_version: 1;
  read_at: string;
  projects: OverviewProject[];
  diagnostics: { code: string; count: number }[];
}

export type ProjectSignal = "working" | "needs_owner" | "coordinator_result" | "handoff_attention" | "coordinator_wait";

export interface OwnerAttentionRoute {
  key: string;
  label: string;
  target: string | null;
  actionLabel?: string;
  agent?: DemoAgent;
}

export interface SharedProjectTeam {
  workspace: string;
  projects: OverviewProject[];
  agents: DemoAgent[];
}

const UUID_PATTERN = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const CLOSED_TASK_STAGES = new Set(["done", "completed", "cancelled", "archived"]);

export function isClosedTaskStage(stage: string | null | undefined): boolean {
  return CLOSED_TASK_STAGES.has(clean(stage).toLocaleLowerCase());
}

function validCodexThreadId(value: string | null | undefined): string | null {
  const candidate = clean(value);
  return UUID_PATTERN.test(candidate) ? candidate : null;
}

export function liveOwnerAttentionRoutes(agents: DemoAgent[]): OwnerAttentionRoute[] {
  return agents.filter((agent) => agent.phase === "waiting_input" || agent.phase === "waiting_approval" || hasInputAttention(agent))
    .map((agent) => {
      const navigation = agent.navigation;
      const rawTarget = navigation?.target?.trim() ?? "";
      const codexTarget = agent.provider === "codex" && navigation?.kind === "task"
        ? validCodexThreadId(rawTarget)
        : null;
      const opencodeTarget = agent.provider === "opencode" && navigation?.kind === "provider" && rawTarget
        ? rawTarget
        : null;
      const target = codexTarget ?? opencodeTarget;
      const reason = agent.phase === "waiting_approval" ? "Нужно разрешение" : "Нужен ответ";
      return {
        key: `live:${agent.provider}:${agent.agent_id}:${agent.session_id ?? ""}`,
        label: `${reason} · ${agent.task.trim() || "Задача"}`,
        target,
        actionLabel: agent.provider === "opencode" ? "Открыть проект в OpenCode" : "Открыть задачу в Codex",
        agent,
      };
    });
}

export function openOwnerAttentionRoute(route: OwnerAttentionRoute, onOpen: (agent: DemoAgent) => void, project?: OverviewProject): void {
  if (route.agent) {
    if (route.target) onOpen(route.agent);
    return;
  }
  if (!route.target || !project) return;
  onOpen({
    agent_id: `project-attention:${route.key}`,
    provider: "codex",
    project: project.project,
    task: route.label,
    phase: "working",
    progress: { kind: "indeterminate", source: "unavailable" },
    current_action: route.label,
    navigation: { kind: "task", label: route.label, target: route.target },
  });
}

export function ownerAttentionRoutes(project: OverviewProject, agents: DemoAgent[] = []): OwnerAttentionRoute[] {
  const coordinator = validCodexThreadId(project.codex_thread_id);
  const routes: OwnerAttentionRoute[] = [];
  if (clean(project.attention).toLocaleLowerCase() === "owner") {
    routes.push({ key: `project:${project.id}`, label: `Проект: ${project.title || project.project}`, target: coordinator });
  }
  for (const task of project.tasks) {
    if (isClosedTaskStage(task.stage)
      || clean(task.attention).toLocaleLowerCase() !== "owner") continue;
    routes.push({
      key: `task:${task.id}`,
      label: `Задача: ${task.title}`,
      target: validCodexThreadId(task.codex_thread_id) ?? coordinator,
    });
  }
  return [...routes, ...liveOwnerAttentionRoutes(agents)];
}

export interface SummaryNextStep {
  action: string;
  blocker: string;
  owner: string;
  sourcePath: string;
  updated: string;
  fromFreshTask: boolean;
}

const TERMINAL_PHASES: ReadonlySet<AgentPhase> = new Set(["completed", "failed", "cancelled"]);

function clean(value: string | null | undefined): string {
  return value?.trim() ?? "";
}

function normalized(value: string): string {
  return value.trim().replace(/[\\/]+/g, "/").replace(/\/$/, "").toLocaleLowerCase();
}

function basename(value: string): string {
  return normalized(value).split("/").filter(Boolean).at(-1) ?? "";
}

function explicitMatches(project: OverviewProject, agent: DemoAgent): boolean {
  const ids = [agent.session_id, agent.navigation?.target].filter((value): value is string => Boolean(value));
  const references = [project.codex_thread_id, project.opencode_session_id,
    ...project.tasks.flatMap((task) => [task.codex_thread_id, task.opencode_session_id])]
    .filter((value): value is string => Boolean(value));
  return ids.some((id) => references.includes(id));
}

function normalizedWorkspace(project: OverviewProject): string {
  return normalized(clean(project.workspace));
}

export function matchProjectAgents(projects: OverviewProject[], agents: DemoAgent[]) {
  const byProject = new Map<string, DemoAgent[]>();
  const unmatched: DemoAgent[] = [];
  const sharedTeams = new Map<string, SharedProjectTeam>();
  for (const project of projects) byProject.set(project.id, []);

  const assignAmbiguous = (agent: DemoAgent, candidates: OverviewProject[]): boolean => {
    if (candidates.length < 2) return false;
    const workspaces = new Set(candidates.map(normalizedWorkspace));
    const workspace = [...workspaces][0];
    if (!workspace || workspaces.size !== 1) return false;
    const team = sharedTeams.get(workspace) ?? { workspace, projects: [], agents: [] };
    const projectIds = new Set(team.projects.map((project) => project.id));
    for (const candidate of candidates) {
      if (!projectIds.has(candidate.id)) team.projects.push(candidate);
    }
    if (!team.agents.some((member) => member.agent_id === agent.agent_id)) team.agents.push(agent);
    sharedTeams.set(workspace, team);
    return true;
  };

  for (const agent of agents) {
    const exact = projects.filter((project) => explicitMatches(project, agent));
    if (exact.length === 1) {
      byProject.get(exact[0].id)?.push(agent);
      continue;
    }
    if (exact.length > 1) {
      if (!assignAmbiguous(agent, exact)) unmatched.push(agent);
      continue;
    }

    const label = normalized(agent.project);
    const candidates = projects.filter((project) => {
      const projectCode = normalized(project.project);
      const workspaceName = basename(clean(project.workspace));
      return Boolean(label) && (label === projectCode || label === workspaceName);
    });
    if (candidates.length === 1) byProject.get(candidates[0].id)?.push(agent);
    else if (!assignAmbiguous(agent, candidates)) unmatched.push(agent);
  }
  return { byProject, unmatched, sharedTeams: [...sharedTeams.values()] };
}

export function projectHasAgentLink(projectId: string, links: ReturnType<typeof matchProjectAgents>): boolean {
  return (links.byProject.get(projectId)?.length ?? 0) > 0
    || links.sharedTeams.some((team) => team.agents.length > 0 && team.projects.some((project) => project.id === projectId));
}

export function sharedTeamSignals(team: SharedProjectTeam): ProjectSignal[] {
  return [...new Set(team.projects.flatMap((project) => projectSignals(project, team.agents)))];
}

export function projectSignals(project: OverviewProject, agents: DemoAgent[]): ProjectSignal[] {
  const signals: ProjectSignal[] = [];
  const transfers = project.coordinator_transfers ?? [];
  if (agents.some((agent) => agent.phase === "planning" || agent.phase === "working"
    || agent.coordination?.state === "working") || transfers.some((t) => t.state === "working")) signals.push("working");
  if (ownerAttentionRoutes(project, agents).length > 0) {
    signals.push("needs_owner");
  }
  if (agents.some((agent) => !hasAcceptedTransfer(project, agent) && (agent.coordination?.state === "return_pending"
    || (agent.coordination?.state !== "accepted" && TERMINAL_PHASES.has(agent.phase) && agent.unread)))
    || transfers.some((t) => t.state === "return_pending")) {
    signals.push("coordinator_result");
  }
  if (agents.some((agent) => agent.coordination?.state === "manual_pickup"
    || agent.coordination?.state === "delivery_uncertain")
    || transfers.some((t) => t.state === "delivery_uncertain")) signals.push("handoff_attention");
  if (agents.some((agent) => agent.coordination?.state === "retry_waiting")
    || transfers.some((t) => t.state === "retry_waiting")) signals.push("coordinator_wait");
  return signals;
}

/** Receipt acceptance and the generic unread flag have independent lifecycles. */
export function hasAcceptedTransfer(project: OverviewProject, agent: DemoAgent): boolean {
  if (!TERMINAL_PHASES.has(agent.phase)) return false;
  const agentTime = Date.parse(agent.updated_at ?? "");
  if (!Number.isFinite(agentTime)) return false;
  return (project.coordinator_transfers ?? []).some((transfer) =>
    transfer.state === "accepted" && transfer.provider === agent.provider
    && transfer.agent_id === agent.agent_id && transfer.session_id === agent.session_id
    && transfer.terminal_phase === agent.phase
    && Date.parse(transfer.completed_at) === agentTime);
}

export function transferOutcome(transfer: CoordinatorTransfer): string {
  if (transfer.state === "accepted") {
    if (transfer.terminal_phase === "failed") return "Координатор принял результат с ошибкой";
    if (transfer.terminal_phase === "cancelled") return "Координатор принял сообщение об остановке";
    return "Ответ прочитан и принят";
  }
  return {
    return_pending: "Ответ доставлен, ожидает приёмки",
    retry_waiting: "Передача ожидает подхвата",
    delivery_uncertain: "Передача требует проверки",
    working: "Координатор обрабатывает ответ",
  }[transfer.state];
}

/** Keep source-wake recovery claims tied only to the exact optional receipt projection. */
export function transferTrace(transfer: CoordinatorTransfer): TransferTrace {
  const sourceWakeRetry = transfer.source_wake_retry;
  const retryPrepared = sourceWakeRetry === "retry_prepared";
  const awaitingRetry = sourceWakeRetry === "awaiting_retry";
  const terminalRecovered = transfer.terminal_recovery === "terminal_signal_recovered";
  const currentWait = transfer.state === "retry_waiting" || transfer.state === "delivery_uncertain";
  const delays = [
    retryPrepared || awaitingRetry ? "Первый запуск передачи сорвался" : null,
    terminalRecovered ? "Пропущен сигнал завершения" : null,
  ].filter((value): value is string => value !== null);
  const delay = delays.length ? delays.join(" · ")
    : currentWait ? "Причина задержки в журнале не указана" : null;
  const sourceWakeAction = retryPrepared
    ? "Координатор подготовил повтор"
    : awaitingRetry ? "Ждёт событийного повтора" : {
      accepted: "Координатор принял ответ",
      return_pending: "Ответ доставлен координатору",
      retry_waiting: "Ожидает событийного повтора",
      delivery_uncertain: "Передача требует проверки",
      working: "Координатор обрабатывает ответ",
    }[transfer.state];
  const action = terminalRecovered
    ? `Координатор проверил завершение и восстановил сигнал${retryPrepared ? "; подготовил повтор" : awaitingRetry ? "; ждёт событийного повтора" : ""}`
    : sourceWakeAction;
  return { delay, action, outcome: transferOutcome(transfer) };
}

export function formatTransferTime(value: string): string {
  const time = Date.parse(value);
  return Number.isFinite(time)
    ? new Intl.DateTimeFormat("ru-RU", { dateStyle: "short", timeStyle: "short" }).format(time)
    : "Время в источнике отсутствует";
}

function planAttention(project: OverviewProject): boolean {
  return ownerAttentionRoutes(project).length > 0;
}

function projectPriority(project: OverviewProject, agents: readonly DemoAgent[]): number {
  const transfers = project.coordinator_transfers ?? [];
  if (planAttention(project)) return 0;
  if (agents.some((agent) => agent.coordination?.state === "manual_pickup"
    || agent.coordination?.state === "delivery_uncertain")
    || transfers.some((t) => t.state === "delivery_uncertain")) return 1;
  if (agents.some((agent) => agent.phase === "planning" || agent.phase === "working"
    || agent.coordination?.state === "working") || transfers.some((t) => t.state === "working")) return 2;
  if (agents.some((agent) => !hasAcceptedTransfer(project, agent) && (agent.coordination?.state === "return_pending"
    || (agent.coordination?.state !== "accepted" && TERMINAL_PHASES.has(agent.phase) && agent.unread)))
    || transfers.some((t) => t.state === "return_pending" || t.state === "retry_waiting")) return 3;
  const stage = clean(project.stage).toLocaleLowerCase();
  if (["plan", "planned", "planning", "active", "working", "in_progress"].includes(stage)) return 4;
  if (["done", "completed", "archived"].includes(stage)) return 6;
  return 5;
}

export function sortOverviewProjects(projects: OverviewProject[], agents: DemoAgent[]): OverviewProject[] {
  const links = matchProjectAgents(projects, agents);
  const linked = links.byProject;
  const priorityAgents = new Map(projects.map((project) => {
    const shared = links.sharedTeams.find((team) => team.projects.some((member) => member.id === project.id))?.agents ?? [];
    return [project.id, [...(linked.get(project.id) ?? []), ...shared]] as const;
  }));
  return [...projects].sort((left, right) => {
    const priority = projectPriority(left, priorityAgents.get(left.id) ?? [])
      - projectPriority(right, priorityAgents.get(right.id) ?? []);
    if (priority) return priority;
    const leftDate = Date.parse(clean(left.updated));
    const rightDate = Date.parse(clean(right.updated));
    const dateDelta = (Number.isFinite(rightDate) ? rightDate : Number.NEGATIVE_INFINITY)
      - (Number.isFinite(leftDate) ? leftDate : Number.NEGATIVE_INFINITY);
    if (dateDelta && Number.isFinite(dateDelta)) return dateDelta;
    const titleOrder = clean(left.title || left.project).localeCompare(clean(right.title || right.project), "ru");
    return titleOrder || left.id.localeCompare(right.id, "en");
  });
}

export function formatSourceDate(value: string | null | undefined): string {
  const raw = clean(value);
  if (!raw) return "дата в источнике отсутствует";
  const timestamp = Date.parse(raw);
  return Number.isFinite(timestamp)
    ? new Intl.DateTimeFormat("ru-RU", { dateStyle: "short" }).format(timestamp)
    : raw;
}

function explicitOwnerPrefix(action: string): { owner: string; action: string } | null {
  const match = action.match(/^(Codex|OpenCode|Владелец|Owner|Сервер|Remote|Luna):\s*/i);
  if (!match) return null;
  const owner = match[1];
  const normalized = owner.toLocaleLowerCase();
  const display = normalized === "owner" ? "Owner" : normalized === "remote" ? "Remote" : owner;
  return { owner: display, action: action.slice(match[0].length).trim() };
}

export function summaryNextStep(project: OverviewProject): SummaryNextStep {
  const projectTime = Date.parse(clean(project.updated));
  const freshTasks = project.tasks.filter((task) => {
    if (isClosedTaskStage(task.stage) || !clean(task.next_action)) return false;
    const taskTime = Date.parse(clean(task.updated));
    return Number.isFinite(projectTime) && Number.isFinite(taskTime) && taskTime > projectTime;
  });
  if (freshTasks.length === 1) {
    const [task] = freshTasks;
    const prefix = explicitOwnerPrefix(task.next_action ?? "");
    return {
      action: prefix && !clean(task.owner) ? prefix.action : clean(task.next_action),
      blocker: clean(task.blocker) || "Блокер в задаче не указан",
      owner: ownerLabel(clean(task.owner) || prefix?.owner),
      sourcePath: task.source_path,
      updated: task.updated ?? "",
      fromFreshTask: true,
    };
  }
  const projectAction = clean(project.next_action);
  const projectPrefix = explicitOwnerPrefix(projectAction);
  const projectOwner = clean(project.owner);
  return {
    action: projectPrefix && !projectOwner ? projectPrefix.action : projectAction || "Следующий шаг в источнике не указан",
    blocker: clean(project.blocker) || "Блокер в записи плана отсутствует",
    owner: ownerLabel(projectOwner || projectPrefix?.owner),
    sourcePath: project.source_path,
    updated: project.updated ?? "",
    fromFreshTask: false,
  };
}

export function ownerLabel(owner: string | null | undefined): string {
  return clean(owner) || "Исполнитель пока не указан";
}
