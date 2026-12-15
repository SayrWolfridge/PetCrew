import { describe, expect, it, vi } from "vitest";
import { formatSourceDate, ownerAttentionRoutes, liveOwnerAttentionRoutes, matchProjectAgents, openOwnerAttentionRoute, ownerLabel, projectHasAgentLink, projectSignals, sortOverviewProjects, summaryNextStep } from "./project-overview";
import type { OverviewProject } from "./project-overview";
import type { DemoAgent } from "./types";

function project(overrides: Partial<OverviewProject> & Pick<OverviewProject, "id" | "project">): OverviewProject {
  return { title: overrides.project, source_path: `projects/${overrides.id}.md`, tasks: [], ...overrides };
}
function agent(overrides: Partial<DemoAgent> & Pick<DemoAgent, "agent_id">): DemoAgent {
  return { provider: "codex", project: "", task: "Задача", phase: "working", progress: { kind: "indeterminate", source: "unavailable" }, current_action: "Работает", ...overrides };
}

describe("project overview matching", () => {
  it("prefers exact thread/session IDs to project-name fallback", () => {
    const projects = [
      project({ id: "exact", project: "Other", codex_thread_id: "thread-1" }),
      project({ id: "name", project: "Alpha", workspace: "C:/Demo/Alpha" }),
    ];
    const result = matchProjectAgents(projects, [agent({ agent_id: "a", project: "Alpha", session_id: "thread-1" })]);
    expect(result.byProject.get("exact")?.map((item) => item.agent_id)).toEqual(["a"]);
    expect(result.byProject.get("name")).toEqual([]);
  });

  it("uses a unique case-insensitive workspace basename and retains ambiguous cards separately", () => {
    const projects = [project({ id: "one", project: "A", workspace: "C:/Demo/Alpha" })];
    const unique = matchProjectAgents(projects, [agent({ agent_id: "a", project: "alpha" })]);
    expect(unique.byProject.get("one")).toHaveLength(1);
    const ambiguous = matchProjectAgents([...projects, project({ id: "two", project: "B", workspace: "D:/Else/Alpha" })], [agent({ agent_id: "b", project: "Alpha" })]);
    expect(ambiguous.unmatched.map((item) => item.agent_id)).toEqual(["b"]);
  });

  it("routes exact-ID ambiguity to one shared workspace team and keeps it visible under active filters", () => {
    const projects = [
      project({ id: "monitor", project: "PetCrew Monitor", workspace: "C:/Demo/PetCrew", codex_thread_id: "same-thread" }),
      project({ id: "relay", project: "PetCrew Relay", workspace: "c:\\Demo\\petcrew\\", codex_thread_id: "same-thread" }),
    ];
    const person = agent({ agent_id: "working", project: "PetCrew", session_id: "same-thread", phase: "working" });
    const result = matchProjectAgents(projects, [person]);

    expect(result.byProject.get("monitor")).toEqual([]);
    expect(result.byProject.get("relay")).toEqual([]);
    expect(result.unmatched).toEqual([]);
    expect(result.sharedTeams).toHaveLength(1);
    expect(result.sharedTeams[0].projects.map(({ id }) => id)).toEqual(["monitor", "relay"]);
    expect(result.sharedTeams[0].agents.map(({ agent_id }) => agent_id)).toEqual(["working"]);
    expect(projectHasAgentLink("monitor", result)).toBe(true);
    expect(projectHasAgentLink("relay", result)).toBe(true);
  });

  it("groups label and basename ambiguity only when every candidate has the same nonempty workspace", () => {
    const sameWorkspace = [
      project({ id: "a", project: "PetCrew Monitor", workspace: "C:/Demo/PetCrew" }),
      project({ id: "b", project: "PetCrew Relay", workspace: "c:/Demo/petcrew/" }),
    ];
    const grouped = matchProjectAgents(sameWorkspace, [
      agent({ agent_id: "label", project: "PetCrew" }),
      agent({ agent_id: "basename", project: "petcrew", session_id: "unmatched-session" }),
    ]);
    expect(grouped.sharedTeams).toHaveLength(1);
    expect(grouped.sharedTeams[0].agents.map(({ agent_id }) => agent_id)).toEqual(["label", "basename"]);
    expect(grouped.unmatched).toEqual([]);

    const splitWorkspace = matchProjectAgents([
      project({ ...sameWorkspace[0], codex_thread_id: "ambiguous-thread" }),
      project({ id: "other", project: "PetCrew Relay", workspace: "D:/Else/PetCrew", codex_thread_id: "ambiguous-thread" }),
    ], [agent({ agent_id: "ambiguous", project: "PetCrew" })]);
    expect(splitWorkspace.sharedTeams).toEqual([]);
    expect(splitWorkspace.unmatched.map(({ agent_id }) => agent_id)).toEqual(["ambiguous"]);
    const exactSplitWorkspace = matchProjectAgents([
      project({ ...sameWorkspace[0], codex_thread_id: "cross-thread" }),
      project({ id: "other", project: "Else", workspace: "D:/Else/PetCrew", codex_thread_id: "cross-thread" }),
    ], [agent({ agent_id: "exact-cross", session_id: "cross-thread" })]);
    expect(exactSplitWorkspace.sharedTeams).toEqual([]);
    expect(exactSplitWorkspace.unmatched.map(({ agent_id }) => agent_id)).toEqual(["exact-cross"]);
  });

  it("keeps a unique exact match assigned to its project", () => {
    const projects = [
      project({ id: "one", project: "PetCrew Monitor", workspace: "C:/Demo/PetCrew", codex_thread_id: "thread" }),
      project({ id: "two", project: "PetCrew Relay", workspace: "C:/Demo/PetCrew", codex_thread_id: "other" }),
    ];
    const result = matchProjectAgents(projects, [agent({ agent_id: "a", session_id: "thread" })]);
    expect(result.byProject.get("one")?.map(({ agent_id }) => agent_id)).toEqual(["a"]);
    expect(result.sharedTeams).toEqual([]);
    expect(result.unmatched).toEqual([]);
  });

  it("retains a unique project agent beside a separate shared-team agent", () => {
    const projects = [
      project({ id: "one", project: "PetCrew Monitor", workspace: "C:/Demo/PetCrew", codex_thread_id: "shared" }),
      project({ id: "two", project: "PetCrew Relay", workspace: "C:/Demo/PetCrew", codex_thread_id: "shared" }),
    ];
    const result = matchProjectAgents(projects, [
      agent({ agent_id: "shared-agent", session_id: "shared" }),
      agent({ agent_id: "unique-agent", session_id: "one-only", project: "PetCrew Monitor" }),
    ]);
    expect(result.sharedTeams[0].agents.map(({ agent_id }) => agent_id)).toEqual(["shared-agent"]);
    expect(result.byProject.get("one")?.map(({ agent_id }) => agent_id)).toEqual(["unique-agent"]);
    expect(result.byProject.get("two")).toEqual([]);
    expect(result.unmatched).toEqual([]);
  });

  it("does not fuzzy-match project names or drop agents without a match", () => {
    const result = matchProjectAgents([project({ id: "one", project: "Alpha" })], [agent({ agent_id: "a", project: "Alpha project" })]);
    expect(result.unmatched).toHaveLength(1);
  });
});

describe("project overview signals and gaps", () => {
  it("shows plan work and Owner attention independently", () => {
    expect(projectSignals(project({ id: "p", project: "Alpha", stage: "planning", attention: "Owner" }), [])).toEqual(["needs_owner"]);
    expect(projectSignals(project({ id: "p", project: "Alpha", stage: "done" }), [agent({ agent_id: "active", phase: "working" })])).toEqual(["working"]);
    expect(projectSignals(project({ id: "p", project: "Alpha", stage: "working" }), [])).toEqual([]);
  });
  it("surfaces explicit Owner attention on a task alongside its next action", () => {
    const task = { id: "t", title: "Ожидает решение", source_path: "tasks/t.md", attention: "Owner", next_action: "Принять группу" };
    expect(projectSignals(project({ id: "p", project: "Alpha", tasks: [task] }), [])).toEqual(["needs_owner"]);
  });
  it("ignores Owner attention on every closed task stage for signals, priority, and next-step selection", () => {
    const closedStages = ["done", "completed", "cancelled", "archived"];
    const closedTasks = closedStages.map((stage, index) => ({
      id: `closed-${index}`, title: stage, stage, attention: "Owner", source_path: `${stage}.md`,
      updated: "2026-10-18", next_action: `Действие ${stage}`,
    }));
    const closedAttention = project({ id: "z-closed", project: "Zulu", updated: "2026-10-17", tasks: closedTasks });
    expect(projectSignals(closedAttention, [])).toEqual([]);
    expect(summaryNextStep(closedAttention).fromFreshTask).toBe(false);

    const ordinary = project({ id: "a-ordinary", project: "Alpha", updated: "2026-10-17" });
    expect(sortOverviewProjects([closedAttention, ordinary], []).map((item) => item.id)).toEqual(["a-ordinary", "z-closed"]);
  });
  it("surfaces unread terminal results and does not infer staleness from age", () => {
    const old = agent({ agent_id: "old", phase: "completed", unread: true, updated_at: "2000-01-01" });
    expect(projectSignals(project({ id: "p", project: "Alpha", stage: "unknown", updated: "2000-01-01" }), [old])).toEqual(["coordinator_result"]);
  });
  it("uses coordination states as structured handoff signals and suppresses accepted old unread", () => {
    const p = project({ id: "p", project: "Alpha" });
    const terminal = agent({ agent_id: "terminal", phase: "completed", unread: true });
    expect(projectSignals(p, [{ ...terminal, coordination: { state: "accepted", transport: "desktop_queue" } }])).toEqual([]);
    expect(projectSignals(p, [{ ...terminal, coordination: { state: "return_pending", transport: "headless" } }])).toEqual(["coordinator_result"]);
    expect(projectSignals(p, [agent({ agent_id: "manual", coordination: { state: "manual_pickup", transport: "manual" } })])).toEqual(["working", "handoff_attention"]);
    expect(projectSignals(p, [agent({ agent_id: "uncertain", coordination: { state: "delivery_uncertain", transport: "unknown" } })])).toEqual(["working", "handoff_attention"]);
    expect(projectSignals(p, [agent({ agent_id: "retry", coordination: { state: "retry_waiting", transport: "desktop_queue" } })])).toEqual(["working", "coordinator_wait"]);
  });
  it("preserves unknown owner and missing source date explicitly", () => {
    expect(ownerLabel("  ")).toBe("Исполнитель пока не указан");
    expect(ownerLabel(null)).toBe("Исполнитель пока не указан");
    expect(formatSourceDate(null)).toBe("дата в источнике отсутствует");
  });
});

describe("Owner attention navigation", () => {
  const coordinator = "019a1000-0000-7000-8000-000000000001";
  const taskThread = "019a1000-0000-7000-8000-000000000002";

  it("uses an open attention task thread first, then the explicit project coordinator route", () => {
    const routes = ownerAttentionRoutes(project({
      id: "p", project: "Alpha", codex_thread_id: coordinator,
      tasks: [
        { id: "one", title: "Первая", attention: "Owner", codex_thread_id: taskThread, source_path: "one.md" },
        { id: "two", title: "Вторая", attention: "Owner", codex_thread_id: "untrusted", source_path: "two.md" },
      ],
    }));
    expect(routes.map(({ target }) => target)).toEqual([taskThread, coordinator]);
  });

  it("includes project attention, excludes all closed task stages, and keeps missing routes explicit", () => {
    const routes = ownerAttentionRoutes(project({
      id: "p", project: "Alpha", attention: "Owner", codex_thread_id: "bad-id",
      tasks: [
        ...["done", "completed", "cancelled", "archived"].map((stage, index) => ({ id: `closed-${index}`, title: stage, attention: "Owner", stage, source_path: `${stage}.md` })),
        { id: "open", title: "Открытая", attention: "Owner", source_path: "open.md", codex_thread_id: "also-bad" },
      ],
    }));
    expect(routes).toEqual([
      { key: "project:p", label: "Проект: Alpha", target: null },
      { key: "task:open", label: "Задача: Открытая", target: null },
    ]);
  });

  it("raises live answer and approval routes from current matched Codex and OpenCode phases", () => {
    const codex = agent({ agent_id: "c", provider: "codex", task: "Проверить расчёт", phase: "waiting_input", current_action: "Личный вопрос: сырой текст" });
    const opencode = agent({ agent_id: "o", provider: "opencode", task: "Обновить карточку", phase: "waiting_approval", navigation: { kind: "provider", label: "OpenCode project", target: "C:/Demo/PetCrew" } });
    const routes = ownerAttentionRoutes(project({ id: "p", project: "Alpha" }), [
      { ...codex, navigation: { kind: "task", label: "Codex task", target: taskThread } }, opencode,
    ]);
    expect(routes.map(({ label, target }) => [label, target])).toEqual([
      ["Нужен ответ · Проверить расчёт", taskThread],
      ["Нужно разрешение · Обновить карточку", "C:/Demo/PetCrew"],
    ]);
    expect(routes.map(({ label }) => label).join(" ")).not.toContain("Личный вопрос");
    expect(projectSignals(project({ id: "p", project: "Alpha" }), [codex])).toContain("needs_owner");
  });

  it("opens the exact original agent object and keeps provider navigation intact", () => {
    for (const [provider, kind, target] of [["codex", "task", taskThread], ["opencode", "provider", "C:/Demo/PetCrew"]] as const) {
      const original = agent({ agent_id: `${provider}-waiting`, provider, phase: "waiting_input", navigation: { kind, label: "Exact", target } });
      const route = liveOwnerAttentionRoutes([original])[0];
      const onOpen = vi.fn();
      openOwnerAttentionRoute(route, onOpen);
      expect(onOpen).toHaveBeenCalledTimes(1);
      expect(onOpen).toHaveBeenCalledWith(original);
    }
  });

  it("routes active and terminal async questions through the existing exact chat navigation", () => {
    for (const phase of ["working", "completed"] as const) {
      const original = agent({ agent_id: `async-${phase}`, phase, input_attention: { pending_count: 2 }, navigation: { kind: "task", label: "Exact chat", target: taskThread } });
      const route = liveOwnerAttentionRoutes([original])[0];
      const onOpen = vi.fn();
      expect(route.label).toContain("Нужен ответ");
      openOwnerAttentionRoute(route, onOpen);
      expect(onOpen).toHaveBeenCalledWith(original);
    }
  });

  it("accepts only a UUID Codex task route or the OpenCode project-provider route", () => {
    const candidates = [
      agent({ agent_id: "codex-bad", provider: "codex", phase: "waiting_input", navigation: { kind: "task", label: "task", target: "simulator-session" } }),
      agent({ agent_id: "codex-wrong-kind", provider: "codex", phase: "waiting_input", navigation: { kind: "provider", label: "provider", target: taskThread } }),
      agent({ agent_id: "opencode-task", provider: "opencode", phase: "waiting_input", navigation: { kind: "task", label: "task", target: "session-exact" } }),
      agent({ agent_id: "opencode-provider", provider: "opencode", phase: "waiting_input", navigation: { kind: "provider", label: "project", target: "C:/Demo/PetCrew" } }),
      agent({ agent_id: "simulator", provider: "simulator", phase: "waiting_input", navigation: { kind: "task", label: "task", target: taskThread } }),
    ];
    expect(liveOwnerAttentionRoutes(candidates).map(({ target }) => target)).toEqual([null, null, null, "C:/Demo/PetCrew", null]);
    expect(liveOwnerAttentionRoutes(candidates)[3].actionLabel).toBe("Открыть проект в OpenCode");
  });

  it("keeps invalid routes visible, excludes unrelated/nonwaiting agents, and clears on a newer phase", () => {
    const waiting = agent({ agent_id: "waiting", project: "Alpha", session_id: "thread-a", phase: "waiting_input", navigation: null });
    const unrelated = agent({ agent_id: "other", project: "Elsewhere", phase: "waiting_approval" });
    const projects = [project({ id: "p", project: "Alpha", codex_thread_id: "thread-a" })];
    const linked = matchProjectAgents(projects, [waiting, unrelated]);
    const routes = ownerAttentionRoutes(projects[0], linked.byProject.get("p") ?? []);
    expect(routes.map(({ target }) => target)).toEqual([null]);
    const onOpen = vi.fn();
    openOwnerAttentionRoute(routes[0], onOpen, projects[0]);
    expect(onOpen).not.toHaveBeenCalled();
    expect(ownerAttentionRoutes(projects[0], [{ ...waiting, phase: "working" }])).toEqual([]);
    expect(ownerAttentionRoutes(projects[0], [{ ...waiting, phase: "idle" }])).toEqual([]);
  });

  it("keeps live questions distinct and preserves static plan routes after live phases clear", () => {
    const p = project({ id: "p", project: "Alpha", attention: "Owner" });
    const questions = ["a", "b"].map((id) => agent({ agent_id: id, phase: "waiting_approval", navigation: { kind: "task", label: id, target: `session-${id}` } }));
    expect(ownerAttentionRoutes(p, questions)).toHaveLength(3);
    expect(ownerAttentionRoutes(p, questions.map((item) => ({ ...item, phase: "completed" as const })))).toHaveLength(1);
    expect(projectSignals(p, questions.map((item) => ({ ...item, phase: "working" as const })))).toContain("needs_owner");
  });
});

describe("project overview ordering", () => {
  it("orders explicit attention, handoff, work, unread result, plan and done without task-array priority", () => {
    const projects = [
      project({ id: "done", project: "Done", stage: "completed", updated: "2026-10-18" }),
      project({ id: "other", project: "Other", stage: "unknown" }),
      project({ id: "plan", project: "Plan", stage: "planning" }),
      project({ id: "result", project: "Result" }),
      project({ id: "work", project: "Work", stage: "done" }),
      project({ id: "handoff", project: "Handoff", stage: "done" }),
      project({ id: "owner", project: "Owner", tasks: [{ id: "t", title: "Сначала в массиве", source_path: "t.md", attention: "Owner" }] }),
    ];
    const agents = [
      agent({ agent_id: "working", project: "Work", phase: "working" }),
      agent({ agent_id: "uncertain", project: "Handoff", phase: "completed", coordination: { state: "delivery_uncertain", transport: "unknown" } }),
      agent({ agent_id: "unread", project: "Result", phase: "completed", unread: true }),
    ];
    expect(sortOverviewProjects(projects, agents).map((item) => item.id)).toEqual(["owner", "handoff", "work", "result", "plan", "other", "done"]);
  });

  it("sorts equal-priority projects by newest source date and then stable title/id", () => {
    const projects = [
      project({ id: "a", project: "Alpha", title: "Alpha", updated: "2026-10-10" }),
      project({ id: "z", project: "Zulu", title: "Zulu", updated: "2026-10-10" }),
      project({ id: "new", project: "Newest", title: "Newest", updated: "2026-10-18" }),
    ];
    expect(sortOverviewProjects(projects, []).map((item) => item.id)).toEqual(["new", "a", "z"]);
  });

  it("applies shared-team working and handoff priority to every participating project", () => {
    const projects = [
      project({ id: "work-a", project: "Worker A", workspace: "C:/Demo/WorkTeam", stage: "done" }),
      project({ id: "work-b", project: "Worker B", workspace: "C:/Demo/WorkTeam", stage: "done" }),
      project({ id: "handoff-a", project: "Handoff A", workspace: "D:/Demo/HandoffTeam", stage: "done" }),
      project({ id: "handoff-b", project: "Handoff B", workspace: "D:/Demo/HandoffTeam", stage: "done" }),
      project({ id: "ordinary", project: "Ordinary", stage: "active" }),
    ];
    const agents = [
      agent({ agent_id: "shared-work", project: "WorkTeam", phase: "working" }),
      agent({ agent_id: "shared-handoff", project: "HandoffTeam", phase: "completed", coordination: { state: "delivery_uncertain", transport: "unknown" } }),
    ];
    const ids = sortOverviewProjects(projects, agents).map(({ id }) => id);
    expect(ids.slice(0, 2).sort()).toEqual(["handoff-a", "handoff-b"]);
    expect(ids.slice(2, 4).sort()).toEqual(["work-a", "work-b"]);
    expect(ids[4]).toBe("ordinary");
  });
});

describe("fresh task summary", () => {
  it("uses a single strictly newer open task, its blocker, date/source and explicit actor prefix", () => {
    const result = summaryNextStep(project({
      id: "p",
      project: "Alpha",
      updated: "2026-10-10",
      next_action: "Старый шаг проекта",
      blocker: "Старое препятствие проекта",
      tasks: [{ id: "fresh", title: "Октябрьский итог", source_path: "tasks/october.md", stage: "planned", updated: "2026-10-17", next_action: "Владелец: принять решения", blocker: "Ожидаются бизнес-решения" }],
    }));
    expect(result).toEqual({
      action: "принять решения",
      blocker: "Ожидаются бизнес-решения",
      owner: "Владелец",
      sourcePath: "tasks/october.md",
      updated: "2026-10-17",
      fromFreshTask: true,
    });
  });

  it("keeps project summary when multiple fresh task candidates exist, regardless of order", () => {
    const base = project({ id: "p", project: "Alpha", updated: "2026-10-10", next_action: "Шаг проекта", blocker: "Блокер проекта" });
    const a = { id: "a", title: "A", source_path: "a.md", updated: "2026-10-17", next_action: "Шаг A" };
    const b = { id: "b", title: "B", source_path: "b.md", updated: "2026-10-18", next_action: "Шаг B" };
    expect(summaryNextStep({ ...base, tasks: [a, b] }).action).toBe("Шаг проекта");
    expect(summaryNextStep({ ...base, tasks: [b, a] }).action).toBe("Шаг проекта");
  });

  it("keeps project summary for older tasks and ignores completed fresh tasks", () => {
    const base = project({ id: "p", project: "Alpha", updated: "2026-10-10", next_action: "Шаг проекта" });
    const old = { id: "old", title: "Старая", source_path: "old.md", updated: "2026-10-09", next_action: "Шаг старой задачи" };
    const done = { id: "done", title: "Готово", source_path: "done.md", stage: "done", updated: "2026-10-17", next_action: "Закрытая задача" };
    expect(summaryNextStep({ ...base, tasks: [old] }).action).toBe("Шаг проекта");
    expect(summaryNextStep({ ...base, tasks: [done] }).action).toBe("Шаг проекта");
  });

  it("uses only exact known prefixes as owner when task owner is blank", () => {
    const base = project({ id: "p", project: "Alpha", updated: "2026-10-10", tasks: [{ id: "fresh", title: "Свежая", source_path: "fresh.md", updated: "2026-10-11", next_action: "OpenCode: проверить" }] });
    expect(summaryNextStep(base).owner).toBe("OpenCode");
    expect(summaryNextStep({ ...base, tasks: [{ ...base.tasks[0], next_action: "Mika: проверить" }] }).owner).toBe("Исполнитель пока не указан");
    expect(summaryNextStep({ ...base, tasks: [{ ...base.tasks[0], owner: "Codex", next_action: "OpenCode: проверить" }] })).toMatchObject({ owner: "Codex", action: "OpenCode: проверить" });
  });

  it("uses a recognized project-action prefix as owner while explicit owner wins", () => {
    const base = project({ id: "p", project: "Alpha", next_action: "Codex: проверить маршрут" });
    expect(summaryNextStep(base)).toMatchObject({ action: "проверить маршрут", owner: "Codex" });
    expect(summaryNextStep({ ...base, next_action: "Luna: проверить маршрут" })).toMatchObject({ action: "проверить маршрут", owner: "Luna" });
    expect(summaryNextStep({ ...base, next_action: "Mika: проверить маршрут" })).toMatchObject({ action: "Mika: проверить маршрут", owner: "Исполнитель пока не указан" });
    expect(summaryNextStep({ ...base, owner: "Владелец", next_action: "Codex: проверить маршрут" })).toMatchObject({ action: "Codex: проверить маршрут", owner: "Владелец" });
  });
});

describe("idle phase project signals", () => {
  it("never raises working or result signals from an idle OpenCode card", () => {
    const p = project({ id: "p", project: "Alpha", stage: "unknown" });
    const idle = agent({
      agent_id: "idle-root",
      provider: "opencode",
      project: "Alpha",
      phase: "idle",
      current_action: "Сессия приостановлена в OpenCode",
    });

    expect(projectSignals(p, [idle])).toEqual([]);
  });

  it("reuses the same matched card when the idle root returns to working", () => {
    const projects = [project({ id: "p", project: "Alpha", opencode_session_id: "session-idle" })];
    const idle = agent({
      agent_id: "idle-root",
      provider: "opencode",
      project: "Alpha",
      session_id: "session-idle",
      phase: "idle",
    });
    const working = { ...idle, phase: "working" as const };

    expect(matchProjectAgents(projects, [idle]).byProject.get("p")?.[0].agent_id).toBe("idle-root");
    const resumed = matchProjectAgents(projects, [working]).byProject.get("p") ?? [];
    expect(resumed.map((item) => item.agent_id)).toEqual(["idle-root"]);
    expect(projectSignals(projects[0], resumed)).toEqual(["working"]);
  });
});
