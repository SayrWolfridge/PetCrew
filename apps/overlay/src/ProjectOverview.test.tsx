import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import { ProjectCard, SharedTeamDisclosure, stageLabel } from "./ProjectOverview";
import ProjectsView, { PROJECT_PLAN_FALLBACK } from "./ProjectsView";
import type { OverviewProject, SharedProjectTeam } from "./project-overview";
import type { DemoAgent } from "./types";

const sample: OverviewProject = {
  id: "alpha",
  project: "Alpha",
  title: "Альфа",
  stage: "working",
  last_change: "Этап подтверждён",
  blocker: "Блокер в записи плана отсутствует",
  next_action: "Проверить результат",
  owner: null,
  updated: "2026-10-17T12:00:00Z",
  source_path: "projects/alpha.md",
  tasks: [],
};

const sharedAgent: DemoAgent = {
  agent_id: "shared-worker",
  provider: "codex",
  project: "PetCrew",
  task: "Проверить общий прогресс",
  phase: "working",
  progress: { kind: "indeterminate", source: "unavailable" },
  current_action: "Проверяет проект",
};

const sharedTeam: SharedProjectTeam = {
  workspace: "c:/Demo/petcrew",
  projects: [
    { ...sample, workspace: "C:/Demo/PetCrew" },
    { ...sample, id: "relay", project: "PetCrew Relay", title: "PetCrew Relay", workspace: "c:/Demo/petcrew" },
  ],
  agents: [sharedAgent],
};

describe("ProjectCard", () => {
  it("translates known workflow stages into concise Russian labels and retains unknown source text", () => {
    expect(stageLabel("planning")).toBe("Планируется");
    expect(stageLabel("working")).toBe("Активный проект");
    expect(stageLabel("in_progress")).toBe("Активный проект");
    expect(stageLabel("blocked")).toBe("Заблокирована");
    expect(stageLabel("Результат проверяет Owner")).toBe("Результат проверяет Owner");
  });

  it("renders the three compact fields and leaves details closed initially", () => {
    const html = renderToStaticMarkup(<ProjectCard
      project={sample}
      agents={[]}
      density="compact"
      nowMillis={Date.now()}
      readAt="2026-10-18T12:00:00Z"
      onAcknowledge={vi.fn()}
      onOpen={vi.fn()}
      onPickup={vi.fn()}
    />);
    expect(html).toContain("Где мы");
    expect(html).toContain("Что мешает");
    expect(html).toContain("Следующий шаг");
    expect(html).toContain("Исполнитель пока не указан");
    expect(html).toContain("Подробности");
    expect(html).not.toContain("<details open");
  });

  it("renders an explicit route gap for a malformed or missing destination", () => {
    const html = renderToStaticMarkup(<ProjectCard
      project={{ ...sample, attention: "Owner", codex_thread_id: "bad-route" }}
      agents={[]}
      density="compact"
      nowMillis={Date.now()}
      readAt="2026-10-18T12:00:00Z"
      onAcknowledge={vi.fn()}
      onOpen={vi.fn()}
      onPickup={vi.fn()}
    />);
    expect(html).toContain("Маршрут Codex не указан");
    expect(html).toContain("aria-label=\"Действия по запросу пользователя\"");
    expect(html).not.toContain("<details open");
  });

  it("renders a valid Codex destination as a native keyboard button", () => {
    const html = renderToStaticMarkup(<ProjectCard
      project={{ ...sample, attention: "Owner", codex_thread_id: "019a1000-0000-7000-8000-000000000001" }}
      agents={[]}
      density="compact"
      nowMillis={Date.now()}
      readAt="2026-10-18T12:00:00Z"
      onAcknowledge={vi.fn()}
      onOpen={vi.fn()}
      onPickup={vi.fn()}
    />);
    expect(html).toContain('<button type="button"');
    expect(html).toContain("Проект: Альфа · Открыть в Codex");
  });

  it("renders current live questions with safe labels and explicit missing-provider routes", () => {
    const live = { ...sharedAgent, phase: "waiting_approval" as const, task: "Сверить сумму", current_action: "Approve raw prompt body", navigation: { kind: "task" as const, label: "Task", target: "019a1000-0000-7000-8000-000000000001" } };
    const html = renderToStaticMarkup(<ProjectCard
      project={sample}
      agents={[live, { ...live, agent_id: "gap", provider: "opencode", task: "Выбрать вариант", navigation: null }]}
      density="compact" nowMillis={Date.now()} readAt="2026-10-18T12:00:00Z"
      onAcknowledge={vi.fn()} onOpen={vi.fn()} onPickup={vi.fn()}
    />);
    expect(html).toContain("Нужно разрешение · Сверить сумму · Открыть задачу в Codex");
    expect(html).toContain("Нужно разрешение · Выбрать вариант");
    expect(html).toContain("Маршрут OpenCode не указан");
    expect(html).not.toContain("<div class=\"agent__action\">Approve raw prompt body</div>");
    expect(html).toContain("Ожидает разрешения");
  });

  it("opens the details list for several attention routes instead of choosing one", () => {
    const html = renderToStaticMarkup(<ProjectCard
      project={{ ...sample, codex_thread_id: "019a1000-0000-7000-8000-000000000001", tasks: [
        { id: "a", title: "А", attention: "Owner", source_path: "a.md" },
        { id: "b", title: "Б", attention: "Owner", source_path: "b.md" },
      ] }}
      agents={[]}
      density="compact"
      nowMillis={Date.now()}
      readAt="2026-10-18T12:00:00Z"
      onAcknowledge={vi.fn()}
      onOpen={vi.fn()}
      onPickup={vi.fn()}
    />);
    expect(html).toContain("Показать действия · 2");
    expect(html).toContain("Задача: А · Открыть в Codex");
    expect(html).toContain("Задача: Б · Открыть в Codex");
  });

  it("counts only open task stages in the details summary", () => {
    const html = renderToStaticMarkup(<ProjectCard
      project={{ ...sample, tasks: [
        ...["done", "completed", "cancelled", "archived"].map((stage, index) => ({ id: `closed-${index}`, title: stage, stage, source_path: `${stage}.md` })),
        { id: "open", title: "Открытая", stage: "working", source_path: "open.md" },
      ] }}
      agents={[]}
      density="compact"
      nowMillis={Date.now()}
      readAt="2026-10-18T12:00:00Z"
      onAcknowledge={vi.fn()}
      onOpen={vi.fn()}
      onPickup={vi.fn()}
    />);
    expect(html).toContain("Подробности · открытых задач: 1");
  });

  it("distinguishes project agents from shared-team membership in a closed card", () => {
    const html = renderToStaticMarkup(<ProjectCard
      project={sample}
      agents={[]}
      sharedTeam={sharedTeam}
      density="compact"
      nowMillis={Date.now()}
      readAt="2026-10-18T12:00:00Z"
      onAcknowledge={vi.fn()}
      onOpen={vi.fn()}
      onPickup={vi.fn()}
    />);
    expect(html).toContain("Подробности · открытых задач: 0 · общая команда: 1");
    expect(html).toContain("Команда показана под карточками проекта");
    expect(html).not.toContain("Нет сопоставленных карточек");
  });

  it("uses the recognized project owner prefix in both compact and detail next-step text", () => {
    const html = renderToStaticMarkup(<ProjectCard
      project={{ ...sample, owner: null, next_action: "Codex: проверить маршрут" }}
      agents={[]}
      density="compact"
      nowMillis={Date.now()}
      readAt="2026-10-18T12:00:00Z"
      onAcknowledge={vi.fn()}
      onOpen={vi.fn()}
      onPickup={vi.fn()}
    />);
    expect(html).toContain("проверить маршрут");
    expect(html).toContain("Codex");
    expect(html).toContain("Следующий шаг: проверить маршрут · Codex");
    expect(html).not.toContain("project-overview-card__owner--gap");
  });
});

describe("SharedTeamDisclosure", () => {
  it("keeps live status signals visible outside the initially closed member disclosure", () => {
    const html = renderToStaticMarkup(<SharedTeamDisclosure
      team={sharedTeam}
      density="compact"
      nowMillis={Date.now()}
      onAcknowledge={vi.fn()}
      onOpen={vi.fn()}
      onPickup={vi.fn()}
    />);
    const disclosureEnd = html.indexOf("</details>");
    const visibleSignal = html.indexOf("project-overview-card__signal--working");
    expect(html).toContain("Общая команда · агентов: 1");
    expect(disclosureEnd).toBeGreaterThan(-1);
    expect(visibleSignal).toBeGreaterThan(disclosureEnd);
    expect(html).toContain("Проверяет проект");
    expect(html).not.toContain(PROJECT_PLAN_FALLBACK);
  });

  it("keeps the plan fallback for ProjectsView instances outside the shared-team context", () => {
    const html = renderToStaticMarkup(<ProjectsView
      agents={[sharedAgent]}
      density="compact"
      nowMillis={Date.now()}
      onAcknowledge={vi.fn()}
      onOpen={vi.fn()}
      onPickup={vi.fn()}
    />);
    expect(html).toContain(PROJECT_PLAN_FALLBACK);
  });

  it("shows shared-team questions once with exact provider routes and clears after the phase changes", () => {
    const waiting = { ...sharedAgent, phase: "waiting_input" as const, navigation: { kind: "task" as const, label: "Task", target: "019a1000-0000-7000-8000-000000000001" } };
    const props = { team: { ...sharedTeam, projects: sharedTeam.projects.map((project) => ({ ...project, attention: "Owner" })), agents: [waiting] }, density: "compact" as const, nowMillis: Date.now(), onAcknowledge: vi.fn(), onOpen: vi.fn(), onPickup: vi.fn() };
    const pending = renderToStaticMarkup(<SharedTeamDisclosure {...props} />);
    expect(pending).toContain("Нужен ответ · Проверить общий прогресс · Открыть задачу в Codex");
    expect(pending).not.toContain("Проект: Альфа");
    expect(pending).toContain("Открыть задачу в Codex");
    expect(pending.slice(pending.indexOf("</details>")).indexOf("Открыть задачу в Codex")).toBeGreaterThan(-1);
    const cleared = renderToStaticMarkup(<SharedTeamDisclosure {...props} team={{ ...props.team, agents: [{ ...waiting, phase: "working" }] }} />);
    expect(cleared).not.toContain("Нужен ответ · Проверить общий прогресс");
  });
});
