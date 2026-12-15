import { useMemo, useState } from "react";
import { AgentCard } from "./components";
import {
  attentionReason,
  isAttentionAgent,
  isUnreadResultAgent,
  projectSections,
} from "./projects-view";
import type { ProjectSection } from "./projects-view";
import type { DemoAgent, Density } from "./types";
import "./projects-view.css";

export const PROJECT_PLAN_FALLBACK = "План проекта пока не подключён";
export const PROJECT_ORPHAN_NOTE = "связь с родителем требует уточнения";

const ATTENTION_ORDER = ["Нужен ответ", "Нужно разрешение", "Заблокирован", "Непрочитанная ошибка"];

export interface ProjectsViewProps {
  agents: DemoAgent[];
  density: Density;
  nowMillis: number;
  showPlanFallback?: boolean;
  onAcknowledge: (agent: DemoAgent) => void;
  onOpen: (agent: DemoAgent) => void;
  onPickup: (agent: DemoAgent) => void;
}

function canOpenAgent(agent: DemoAgent): boolean {
  return Boolean(
    agent.navigation?.target
      && (agent.navigation.kind === "task"
        || (agent.provider === "opencode" && agent.navigation.kind === "provider")),
  );
}

export function freshnessLabel(updatedAtMillis: number | null, nowMillis: number): string {
  if (updatedAtMillis === null) return "давность неизвестна";
  const deltaMinutes = Math.floor(Math.max(0, nowMillis - updatedAtMillis) / 60_000);
  if (deltaMinutes < 1) return "меньше минуты назад";
  if (deltaMinutes < 60) return `${deltaMinutes} мин назад`;
  const hours = Math.floor(deltaMinutes / 60);
  if (hours < 24) return `${hours} ч назад`;
  return `${Math.floor(hours / 24)} дн назад`;
}

function reasonCounts(section: ProjectSection): { reason: string; count: number }[] {
  const counts = new Map<string, number>();
  for (const row of section.rows) {
    const reason = attentionReason(row.agent);
    if (reason === null) continue;
    counts.set(reason, (counts.get(reason) ?? 0) + 1);
  }
  return [...counts.entries()]
    .map(([reason, count]) => ({ reason, count }))
    .sort((left, right) => (
      ATTENTION_ORDER.indexOf(left.reason) - ATTENTION_ORDER.indexOf(right.reason)
    ));
}

export default function ProjectsView({
  agents,
  density,
  nowMillis,
  showPlanFallback = true,
  onAcknowledge,
  onOpen,
  onPickup,
}: ProjectsViewProps) {
  const [collapsedProjects, setCollapsedProjects] = useState<ReadonlySet<string>>(
    () => new Set<string>(),
  );
  const sections = useMemo(() => projectSections(agents), [agents]);

  const toggleProject = (project: string) => {
    setCollapsedProjects((current) => {
      const next = new Set(current);
      if (next.has(project)) next.delete(project);
      else next.add(project);
      return next;
    });
  };

  return (
    <div className="projects-view">
      {sections.map((section) => {
        const collapsed = collapsedProjects.has(section.project);
        const attentionAgents = section.rows
          .map((row) => row.agent)
          .filter((agent) => isAttentionAgent(agent));
        const unreadAgents = section.rows
          .map((row) => row.agent)
          .filter((agent) => isUnreadResultAgent(agent));
        const reasons = reasonCounts(section);
        const openable = attentionAgents.find(canOpenAgent) ?? null;

        return (
          <section
            className={`projects-section${collapsed ? " projects-section--collapsed" : ""}`}
            key={section.project}
          >
            <button
              className="projects-section__header"
              type="button"
              aria-expanded={!collapsed}
              onClick={() => toggleProject(section.project)}
            >
              <span className="projects-section__chevron" aria-hidden="true">›</span>
              <strong className="projects-section__name">{section.project}</strong>
              <span className="projects-section__total">{section.summary.total}</span>
              <span className="projects-section__counts">
                {section.summary.working > 0 ? (
                  <span className="projects-section__count projects-section__count--working">
                    работают {section.summary.working}
                  </span>
                ) : null}
                {section.summary.attention > 0 ? (
                  <span className="projects-section__count projects-section__count--attention">
                    внимание {section.summary.attention}
                  </span>
                ) : null}
                {section.summary.unreadResults > 0 ? (
                  <span className="projects-section__count projects-section__count--results">
                    результаты {section.summary.unreadResults}
                  </span>
                ) : null}
              </span>
            </button>

            <div className="projects-section__meta">
              <span className="projects-section__freshness">
                последнее событие: {freshnessLabel(section.summary.latestUpdatedAt, nowMillis)}
              </span>
              {reasons.length > 0 ? (
                <span className="projects-section__reasons">
                  {reasons.map(({ reason, count }) => (
                    <span className="projects-section__reason" key={reason}>
                      {reason} · {count}
                    </span>
                  ))}
                </span>
              ) : null}
              <div className="projects-section__actions">
                {section.summary.attention > 0 ? (
                  <button
                    className="projects-section__action"
                    type="button"
                    disabled={!openable}
                    title={openable
                      ? "Открыть задачу, которая ждёт решения"
                      : "Нет карточки с открытой задачей"}
                    onClick={() => {
                      if (openable) onOpen(openable);
                    }}
                  >
                    Открыть задачу
                  </button>
                ) : null}
                {section.summary.unreadResults > 0 ? (
                  <button
                    className="projects-section__action"
                    type="button"
                    title={`Отметить прочитанными: ${unreadAgents.length}`}
                    onClick={() => {
                      for (const agent of unreadAgents) onAcknowledge(agent);
                    }}
                  >
                    Отметить прочитанными
                  </button>
                ) : null}
              </div>
              {showPlanFallback ? <span className="projects-section__plan">{PROJECT_PLAN_FALLBACK}</span> : null}
            </div>

            {!collapsed ? (
              <div className="projects-section__cards">
                {section.rows.map((row) => (
                  <div
                    className="projects-section__row"
                    key={row.rowId}
                    style={row.depth > 0
                      ? { marginInlineStart: `${Math.min(row.depth, 4) * 10}px` }
                      : undefined}
                  >
                    {row.depth > 0 ? (
                      <span className="projects-section__branch" aria-hidden="true">↳</span>
                    ) : null}
                    <AgentCard
                      agent={row.agent}
                      density={density}
                      onAcknowledge={onAcknowledge}
                      onOpen={onOpen}
                      onPickup={onPickup}
                      nowMillis={nowMillis}
                    />
                    {row.link === "flat" && row.agent.parent_agent_id ? (
                      <span className="projects-section__orphan">{PROJECT_ORPHAN_NOTE}</span>
                    ) : null}
                  </div>
                ))}
              </div>
            ) : null}
          </section>
        );
      })}
    </div>
  );
}
