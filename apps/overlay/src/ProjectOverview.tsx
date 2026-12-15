import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { ReactNode } from "react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import ProjectsView from "./ProjectsView";
import type { DemoAgent, Density } from "./types";
import {
  formatSourceDate,
  formatTransferTime,
  isClosedTaskStage,
  liveOwnerAttentionRoutes,
  ownerAttentionRoutes,
  matchProjectAgents,
  openOwnerAttentionRoute,
  projectHasAgentLink,
  projectSignals,
  sharedTeamSignals,
  sortOverviewProjects,
  summaryNextStep,
  transferOutcome,
  transferTrace,
} from "./project-overview";
import type { OverviewProject, ProjectOverviewDTO, ProjectSignal, SharedProjectTeam } from "./project-overview";
import { startOverviewRefresh } from "./project-overview-refresh";
import "./project-overview.css";

const SIGNAL_LABEL: Record<ProjectSignal, string> = {
  working: "В работе",
  needs_owner: "Нужна ты",
  coordinator_result: "Результат у координатора",
  handoff_attention: "Передача требует проверки",
  coordinator_wait: "Передача ждёт координатора",
};

function text(value: string | null | undefined, fallback: string): string {
  return value?.trim() || fallback;
}

export function stageLabel(value: string | null | undefined): string {
  const stage = text(value, "Стадия в источнике не указана");
  const known: Record<string, string> = {
    plan: "Планируется",
    planned: "Планируется",
    planning: "Планируется",
    active: "Активный проект",
    working: "Активный проект",
    in_progress: "Активный проект",
    blocked: "Заблокирована",
    paused: "Приостановлена",
    done: "Завершена",
    completed: "Завершена",
  };
  return known[stage.toLocaleLowerCase()] ?? stage;
}

function openTasks(project: OverviewProject) {
  return project.tasks.filter((task) => !isClosedTaskStage(task.stage));
}

function sourceName(path: string): string {
  return path.replace(/\\/g, "/").split("/").filter(Boolean).at(-1) ?? path;
}

function attentionDisplayAgents(agents: DemoAgent[]): DemoAgent[] {
  return agents.map((agent) => agent.phase === "waiting_input" || agent.phase === "waiting_approval"
    ? { ...agent, current_action: agent.phase === "waiting_approval" ? "Ожидает разрешения" : "Ожидает ответа" }
    : agent);
}

function originalAgent(agents: DemoAgent[], displayed: DemoAgent): DemoAgent {
  return agents.find((agent) => agent.agent_id === displayed.agent_id
    && agent.provider === displayed.provider && agent.session_id === displayed.session_id) ?? displayed;
}

function displayGroups(projects: OverviewProject[]) {
  const groups = new Map<string, { label: string; projects: OverviewProject[] }>();
  for (const project of projects) {
    const workspace = project.workspace?.trim().replace(/[\\/]+/g, "/").replace(/\/$/, "").toLocaleLowerCase() ?? "";
    const workspacePeers = workspace ? projects.filter((item) => item.workspace?.trim().replace(/[\\/]+/g, "/").replace(/\/$/, "").toLocaleLowerCase() === workspace) : [];
    const shared = workspacePeers.length > 1;
    const key = shared ? `workspace:${workspace}` : `project:${project.id}`;
    const label = shared ? sourceName(project.workspace ?? "") : project.title || project.project;
    const group = groups.get(key) ?? { label, projects: [] };
    group.projects.push(project);
    groups.set(key, group);
  }
  return [...groups.entries()].map(([key, group]) => ({ key, ...group }));
}

export function ProjectCard({
  project,
  agents,
  sharedTeam = null,
  density,
  nowMillis,
  readAt,
  onAcknowledge,
  onOpen,
  onPickup,
}: {
  project: OverviewProject;
  agents: DemoAgent[];
  sharedTeam?: SharedProjectTeam | null;
  density: Density;
  nowMillis: number;
  readAt: string;
  onAcknowledge: (agent: DemoAgent) => void;
  onOpen: (agent: DemoAgent) => void;
  onPickup: (agent: DemoAgent) => void;
}) {
  const signals = projectSignals(project, agents);
  const tasks = openTasks(project);
  const attentionRoutes = ownerAttentionRoutes(project, agents);
  const detailsRef = useRef<HTMLDetailsElement>(null);
  const summary = summaryNextStep(project);
  const transfers = project.coordinator_transfers ?? [];
  const latestTransfer = transfers[0];
  const latestTrace = latestTransfer ? transferTrace(latestTransfer) : null;
  const transferAgents = [...agents, ...(sharedTeam?.agents ?? [])];
  const transferTitle = (transfer: (typeof transfers)[number]) => transferAgents.find((agent) =>
    agent.agent_id === transfer.agent_id && agent.session_id === transfer.session_id && agent.provider === transfer.provider
    && agent.phase === transfer.terminal_phase && agent.updated_at
    && Date.parse(agent.updated_at) === Date.parse(transfer.completed_at))?.task;
  return (
    <article className="project-overview-card">
      <header className="project-overview-card__head">
        <h3>{project.title || project.project}</h3>
        <time>{formatSourceDate(project.updated)}</time>
      </header>
      <dl className="project-overview-card__fields">
        <div><dt>Где мы</dt><dd className="project-overview-card__summary-text">{stageLabel(project.stage)}{project.last_change ? ` · ${project.last_change}` : ""}</dd></div>
        <div><dt>Что мешает</dt><dd className="project-overview-card__summary-text">{summary.blocker}</dd></div>
        <div className="project-overview-card__next"><dt>Следующий шаг</dt><dd><span className="project-overview-card__summary-text">{summary.action}</span><span className={summary.owner === "Исполнитель пока не указан" ? "project-overview-card__owner project-overview-card__owner--gap" : "project-overview-card__owner"}>{summary.owner}</span>{summary.fromFreshTask ? <small className="project-overview-card__task-source">Задача: {sourceName(summary.sourcePath)} · {formatSourceDate(summary.updated)}</small> : null}</dd></div>
      </dl>
      {latestTransfer ? <section className={`project-overview-card__transfer${latestTransfer.terminal_phase === "failed" || latestTransfer.state === "delivery_uncertain" ? " project-overview-card__transfer--problem" : latestTransfer.state === "accepted" ? "" : " project-overview-card__transfer--waiting"}`} aria-label="Последняя передача координатору">
        <span className="project-overview-card__transfer-route">{latestTransfer.provider === "opencode" ? "OpenCode" : "Codex"} → координатор проекта</span>
        {transferTitle(latestTransfer) ? <span className="project-overview-card__transfer-title">{transferTitle(latestTransfer)}</span> : null}
        <dl className="project-overview-card__transfer-trace" aria-label="Ход передачи">
          {latestTrace?.delay ? <div><dt>Задержка</dt><dd>{latestTrace.delay}</dd></div> : null}
          <div><dt>Действие</dt><dd>{latestTrace?.action}</dd></div>
          <div><dt>Итог</dt><dd>{latestTrace?.outcome}</dd></div>
        </dl>
        <time dateTime={latestTransfer.updated_at}>{formatTransferTime(latestTransfer.updated_at)}</time>
      </section> : null}
      {sharedTeam ? <p className="project-overview-card__shared-link">Команда показана под карточками проекта</p> : null}
      {signals.length > 0 ? <div className="project-overview-card__signals" aria-label="Сигналы проекта">
        {signals.map((signal) => <span key={signal} className={`project-overview-card__signal project-overview-card__signal--${signal}`}>{SIGNAL_LABEL[signal]}</span>)}
      </div> : null}
      {attentionRoutes.length === 1 ? <div className="project-overview-card__attention-actions">
        <AttentionAction route={attentionRoutes[0]} project={project} onOpen={onOpen} />
      </div> : attentionRoutes.length > 1 ? <div className="project-overview-card__attention-actions">
        <button type="button" onClick={() => { if (detailsRef.current) detailsRef.current.open = true; }}>
          Показать действия · {attentionRoutes.length}
        </button>
      </div> : null}
      <details ref={detailsRef} className="project-overview-card__details">
        <summary>Подробности · открытых задач: {tasks.length} · {sharedTeam && agents.length === 0
          ? `общая команда: ${sharedTeam.agents.length}`
          : `агентов: ${agents.length}${sharedTeam ? ` · общая команда: ${sharedTeam.agents.length}` : ""}`}</summary>
        <div className="project-overview-card__detail-body">
          {sharedTeam ? <p className="project-overview-card__shared-note">Команда показана под карточками проекта.</p> : null}
          <h4>Цель и стадия</h4>
          <p>{text(project.title, project.project)}</p>
          <p>Стадия: {text(project.stage, "В источнике не указана стадия")}</p>
          {project.last_change ? <p>Последнее изменение: {project.last_change}</p> : null}
          <p>Что мешает: {text(project.blocker, "Блокер в записи плана отсутствует")}</p>
          <p>Следующий шаг: {summary.action} · {summary.owner}</p>
          {transfers.length > 0 ? <section aria-label="Передачи координатору">
            <h4>Последние передачи координатору</h4>
            <ul>{transfers.map((transfer) => <li key={transfer.completion_id}>
              <strong>{transfer.provider === "opencode" ? "OpenCode" : "Codex"} → координатор проекта</strong>
              {transferTitle(transfer) ? <p>{transferTitle(transfer)}</p> : null}
              {transferTrace(transfer).delay ? <p>Задержка: {transferTrace(transfer).delay}</p> : null}
              <p>Действие: {transferTrace(transfer).action}</p>
              <p>Итог: {transferOutcome(transfer)} · {formatTransferTime(transfer.updated_at)}</p>
              <button type="button" onClick={() => onOpen({
                agent_id: `project-transfer:${transfer.completion_id}`,
                provider: "codex", project: project.project, task: "Передача координатору", phase: "completed",
                progress: { kind: "indeterminate", source: "unavailable" }, current_action: transferOutcome(transfer),
                navigation: { kind: "task", label: "Открыть чат координатора", target: transfer.source_thread_id },
              })}>Открыть чат координатора</button>
            </li>)}</ul>
          </section> : null}
          {project.attention ? <p>Внимание: {project.attention}</p> : null}
          <h4>Что осталось</h4>
          {tasks.length ? <ul>{tasks.map((task) => <li key={task.id}>
            <strong>{task.title}</strong>{task.stage ? ` · ${task.stage}` : ""}
            {task.owner ? <span> · {task.owner}</span> : <span className="project-overview-card__owner--gap"> · Исполнитель пока не указан</span>}
            {task.blocker ? <p>Мешает: {task.blocker}</p> : null}
            {task.next_action ? <p>Далее: {task.next_action}</p> : null}
            {task.attention ? <p>Внимание: {task.attention}</p> : null}
            <small>{sourceName(task.source_path)} · {formatSourceDate(task.updated)}</small>
          </li>)}</ul> : <p>Открытые задачи в источнике не указаны.</p>}
          {attentionRoutes.length > 0 ? <section className="project-overview-card__attention-list" aria-label="Действия по запросу пользователя">
            <h4>Нужна ты</h4>
            <ul>{attentionRoutes.map((route) => <li key={route.key}>
              <span>{route.label}</span>
              {route.target ? <AttentionAction route={route} project={project} onOpen={onOpen} /> : <RouteGap route={route} />}
            </li>)}</ul>
          </section> : null}
          <h4>Текущие агенты</h4>
          {agents.length ? <ProjectsView
            agents={attentionDisplayAgents(agents)}
            density={density}
            nowMillis={nowMillis}
            onAcknowledge={(displayAgent) => onAcknowledge(originalAgent(agents, displayAgent))}
            onOpen={(displayAgent) => onOpen(originalAgent(agents, displayAgent))}
            onPickup={(displayAgent) => onPickup(originalAgent(agents, displayAgent))}
          /> : sharedTeam ? <p>Участники общей команды показаны один раз в её раскрытии.</p> : <p>Сейчас нет сопоставленных карточек агентов.</p>}
          <p className="project-overview-card__source">Источник: {sourceName(project.source_path)} · обновлён {formatSourceDate(project.updated)}. Срез прочитан {formatSourceDate(readAt)}.</p>
        </div>
      </details>
    </article>
  );
}

function AttentionAction({ route, project, onOpen }: {
  route: ReturnType<typeof ownerAttentionRoutes>[number];
  project: OverviewProject;
  onOpen: (agent: DemoAgent) => void;
}) {
  if (!route.target) return <RouteGap route={route} />;
  const provider = route.agent?.provider === "opencode" ? "OpenCode" : "Codex";
  return <button type="button" onClick={() => openOwnerAttentionRoute(route, onOpen, project)}>{route.label} · {route.actionLabel ?? `Открыть в ${provider}`}</button>;
}

function RouteGap({ route }: { route: ReturnType<typeof ownerAttentionRoutes>[number] }) {
  return <span className="project-overview-card__route-gap">Маршрут {route.agent?.provider === "opencode" ? "OpenCode" : "Codex"} не указан</span>;
}

export interface ProjectOverviewProps {
  agents: DemoAgent[];
  hasActiveFilter: boolean;
  children?: ReactNode;
  density: Density;
  nowMillis: number;
  onAcknowledge: (agent: DemoAgent) => void;
  onOpen: (agent: DemoAgent) => void;
  onPickup: (agent: DemoAgent) => void;
}

export default function ProjectOverview(props: ProjectOverviewProps) {
  const [snapshot, setSnapshot] = useState<ProjectOverviewDTO | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [watchUnavailable, setWatchUnavailable] = useState(false);
  const refreshRef = useRef<(() => void) | null>(null);
  const watchStatusRevision = useRef(0);
  useEffect(() => {
    const session = startOverviewRefresh<ProjectOverviewDTO>({
      listen: async (onEvent) => {
        let unlistenStatus: (() => void) | undefined;
        try {
          unlistenStatus = await listen<{ available: boolean }>("petcrew-project-overview-watch-status", (event) => {
            watchStatusRevision.current += 1;
            setWatchUnavailable(!event.payload.available);
          });
        } catch { setWatchUnavailable(true); }
        let unlistenInvalidated: (() => void) | undefined;
        try {
          unlistenInvalidated = await listen<{ version: number; generation: number }>("petcrew-project-overview-invalidated", (event) => onEvent(event.payload));
        } catch (cause) {
          unlistenStatus?.();
          setWatchUnavailable(true);
          throw cause;
        }
        const statusRevision = watchStatusRevision.current;
        try {
          const available = await invoke<boolean>("get_project_overview_watch_status");
          if (unlistenStatus && statusRevision === watchStatusRevision.current) setWatchUnavailable(!available);
        } catch { setWatchUnavailable(true); }
        return () => { unlistenInvalidated?.(); unlistenStatus?.(); };
      },
      read: () => invoke<ProjectOverviewDTO>("get_project_overview"),
      accept: (result) => result.schema_version === 1 && Array.isArray(result.projects),
      onSnapshot: (result) => { setSnapshot(result); setError(null); },
      onError: () => setError("Не удалось обновить сводку. Проверьте доступность источника _control и нажмите «Обновить сводку»."),
      onLoading: setLoading,
    });
    refreshRef.current = session.refresh;
    return () => { session.dispose(); refreshRef.current = null; };
  }, []);
  const links = useMemo(() => matchProjectAgents(snapshot?.projects ?? [], props.agents), [snapshot, props.agents]);
  const projects = useMemo(() => sortOverviewProjects(snapshot?.projects ?? [], props.agents), [snapshot, props.agents]);
  const visibleProjects = projects.filter((project) => !props.hasActiveFilter || projectHasAgentLink(project.id, links));
  const groups = displayGroups(visibleProjects);
  return <section className="project-overview" aria-label="Сводка по проектам">
    <header className="project-overview__header">
      <div><h2>Проекты</h2><p>{snapshot ? `Источник прочитан ${formatSourceDate(snapshot.read_at)}` : "Сводка проектов"}</p></div>
      <button type="button" onClick={() => refreshRef.current?.()} disabled={loading} aria-busy={loading}>{loading ? "Обновляю…" : "Обновить сводку"}</button>
    </header>
    {error ? <p className="project-overview__message" role="status">{error}{snapshot ? " Показан последний успешный снимок." : ""}</p> : null}
    {watchUnavailable ? <p className="project-overview__message" role="status">Автоматическое обновление недоступно. Обновляйте сводку кнопкой «Обновить сводку».</p> : null}
    {snapshot?.diagnostics.length ? <p className="project-overview__message" role="status">Источник вернул диагностические записи: {snapshot.diagnostics.reduce((sum, item) => sum + item.count, 0)}.</p> : null}
    {groups.length ? <div className="project-overview__grid">{groups.map((group) => <section className={group.projects.length > 1 ? "project-overview__workspace-group" : "project-overview__single"} key={group.key}>
      {group.projects.length > 1 ? <h3>{group.label}</h3> : null}
      <div className="project-overview__group-grid">
        {group.projects.map((project) => {
          const sharedTeam = links.sharedTeams.find((team) => team.projects.some((member) => member.id === project.id)) ?? null;
          return <ProjectCard
            key={project.id}
            project={project}
            agents={links.byProject.get(project.id) ?? []}
            sharedTeam={sharedTeam}
            density={props.density}
            nowMillis={props.nowMillis}
            readAt={snapshot?.read_at ?? ""}
            onAcknowledge={props.onAcknowledge}
            onOpen={props.onOpen}
            onPickup={props.onPickup}
          />;
        })}
      </div>
      {links.sharedTeams.filter((team) => team.projects.some((project) => group.projects.some((member) => member.id === project.id)))
        .map((team) => <SharedTeamDisclosure key={team.workspace} team={team} density={props.density} nowMillis={props.nowMillis}
          onAcknowledge={props.onAcknowledge} onOpen={props.onOpen} onPickup={props.onPickup} />)}
    </section>)}</div> : error ? null : <p className="project-overview__empty">{snapshot ? "В источнике пока нет проектных карточек." : "Загружаю проектные карточки…"}</p>}
    {!snapshot && error && props.children ? <section className="project-overview__fallback"><h3>Текущие карточки команды</h3>{props.children}</section> : null}
    {props.hasActiveFilter && projects.length > 0 && visibleProjects.length === 0 && !links.unmatched.length ? <p className="project-overview__empty">У выбранного фильтра нет совпадающих проектных карточек.</p> : null}
    {snapshot && links.unmatched.length ? <section className="project-overview__unmatched"><h3>Агенты без однозначной связи с проектом · {links.unmatched.length}</h3><ProjectsView agents={links.unmatched} density={props.density} nowMillis={props.nowMillis} onAcknowledge={props.onAcknowledge} onOpen={props.onOpen} onPickup={props.onPickup} /></section> : null}
  </section>;
}

export function SharedTeamDisclosure({ team, density, nowMillis, onAcknowledge, onOpen, onPickup }: {
  team: SharedProjectTeam;
  density: Density;
  nowMillis: number;
  onAcknowledge: (agent: DemoAgent) => void;
  onOpen: (agent: DemoAgent) => void;
  onPickup: (agent: DemoAgent) => void;
}) {
  const signals = sharedTeamSignals(team);
  const attentionRoutes = liveOwnerAttentionRoutes(team.agents);
  const detailsRef = useRef<HTMLDetailsElement>(null);
  return <section className="project-overview__shared-team" aria-label="Общая команда проектов">
    <details ref={detailsRef}>
      <summary>Общая команда · агентов: {team.agents.length}</summary>
      <div className="project-overview__shared-team-body">
        <p>Участники команды и действия по их карточкам.</p>
      {attentionRoutes.length > 1 ? <section className="project-overview-card__attention-list" aria-label="Действия общей команды по запросу пользователя">
        <h4>Нужна ты</h4>
        <ul>{attentionRoutes.map((route) => <li key={route.key}>
          <span>{route.label}</span>
          {route.target ? <AttentionAction route={route} project={team.projects[0]} onOpen={onOpen} /> : <RouteGap route={route} />}
        </li>)}</ul>
      </section> : null}
      <ProjectsView agents={attentionDisplayAgents(team.agents)} density={density} nowMillis={nowMillis}
        showPlanFallback={false}
        onAcknowledge={(displayAgent) => onAcknowledge(originalAgent(team.agents, displayAgent))}
        onOpen={(displayAgent) => onOpen(originalAgent(team.agents, displayAgent))}
        onPickup={(displayAgent) => onPickup(originalAgent(team.agents, displayAgent))} />
      </div>
    </details>
    {attentionRoutes.length === 1 ? <div className="project-overview-card__attention-actions">
      {attentionRoutes[0].target
        ? <AttentionAction route={attentionRoutes[0]} project={team.projects[0]} onOpen={onOpen} />
        : <RouteGap route={attentionRoutes[0]} />}
    </div> : attentionRoutes.length > 1 ? <div className="project-overview-card__attention-actions">
      <button type="button" onClick={() => { if (detailsRef.current) detailsRef.current.open = true; }}>
        Показать действия · {attentionRoutes.length}
      </button>
    </div> : null}
    {signals.length ? <div className="project-overview-card__signals" aria-label="Сигналы общей команды">
      {signals.map((signal) => <span key={signal} className={`project-overview-card__signal project-overview-card__signal--${signal}`}>{SIGNAL_LABEL[signal]}</span>)}
    </div> : null}
  </section>;
}
