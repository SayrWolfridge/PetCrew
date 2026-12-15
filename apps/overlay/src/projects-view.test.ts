import { describe, expect, it } from "vitest";
import {
  attentionReason,
  isAttentionAgent,
  isUnreadResultAgent,
  isWorkingAgent,
  latestValidUpdatedAt,
  PROJECT_UNNAMED,
  projectLabel,
  projectSections,
} from "./projects-view";
import type { DemoAgent } from "./types";

function agent(overrides: Partial<DemoAgent> & { agent_id: string }): DemoAgent {
  return {
    provider: "codex",
    project: "PetCrew",
    task: "Задача",
    phase: "working",
    progress: { kind: "indeterminate", source: "unavailable" },
    current_action: "Работает",
    ...overrides,
  };
}

const HIERARCHY_PARENT = agent({
  agent_id: "parent",
  key: "codex:session:parent",
  task: "Родительская задача",
});
const HIERARCHY_CHILD = agent({
  agent_id: "child",
  key: "codex:session:child",
  parent_agent_id: "codex:session:parent",
  task: "Дочерняя задача",
  phase: "completed",
  unread: true,
  result: "Готово",
  updated_at: "2026-10-16T10:00:00Z",
});
const MISSING_PARENT_CHILD = agent({
  agent_id: "orphan",
  key: "codex:session:orphan",
  parent_agent_id: "codex:session:gone",
  project: "Relay",
  task: "Задача без родителя",
});
const DUPLICATE_ONE = agent({
  agent_id: "dup",
  key: "codex:session:dup",
  project: "Relay",
  task: "Первая копия",
});
const DUPLICATE_TWO = agent({
  agent_id: "dup",
  key: "codex:session:dup",
  project: "Relay",
  task: "Вторая копия",
  phase: "blocked",
});
const DUPLICATE_CHILD = agent({
  agent_id: "dup-child",
  key: "codex:session:dup-child",
  parent_agent_id: "codex:session:dup",
  project: "Relay",
  task: "Дочерняя копия",
  phase: "waiting_input",
});
const CYCLE_A = agent({
  agent_id: "cycle-a",
  key: "codex:session:cycle-a",
  project: "Cycle",
  parent_agent_id: "codex:session:cycle-b",
  task: "Кольцо А",
});
const CYCLE_B = agent({
  agent_id: "cycle-b",
  key: "codex:session:cycle-b",
  project: "Cycle",
  parent_agent_id: "codex:session:cycle-a",
  task: "Кольцо Б",
});
const CYCLE_CHILD = agent({
  agent_id: "cycle-child",
  key: "codex:session:cycle-child",
  project: "Cycle",
  parent_agent_id: "codex:session:cycle-a",
  task: "Ребёнок кольца",
});
const CROSS_PROVIDER_PARENT = agent({
  agent_id: "shared",
  key: "codex:session:shared",
  project: "Cross",
  task: "Родитель в codex",
});
const CROSS_PROVIDER_SAME_ID = agent({
  agent_id: "shared",
  key: "opencode:session:shared",
  provider: "opencode",
  project: "Cross",
  task: "Тот же id в opencode",
});
const CROSS_PROVIDER_CHILD = agent({
  agent_id: "cross-child",
  key: "opencode:session:cross-child",
  provider: "opencode",
  project: "Cross",
  parent_agent_id: "shared",
  task: "Ребёнок ищет родителя среди одноимённых",
});
const CROSS_PROVIDER_ONLY_PARENT = agent({
  agent_id: "codex-only",
  key: "codex:session:codex-only",
  project: "Cross",
  task: "Родитель только в codex",
});
const CROSS_PROVIDER_ORPHAN = agent({
  agent_id: "oc-orphan",
  key: "opencode:session:oc-orphan",
  provider: "opencode",
  project: "Cross",
  parent_agent_id: "codex-only",
  task: "Ищет codex-родителя из opencode",
});
const CROSS_PROJECT_CHILD = agent({
  agent_id: "cross-project-child",
  key: "codex:session:cross-project-child",
  project: "Other",
  parent_agent_id: "codex:session:shared",
  task: "Ищет родителя в другом проекте",
});
const UNNAMED_AGENT = agent({
  agent_id: "no-project",
  key: "codex:session:no-project",
  project: "   ",
  task: "Задача без проекта",
  phase: "failed",
  unread: true,
});
const UNREAD_DONE = agent({
  agent_id: "unread-done",
  key: "codex:session:unread-done",
  project: "PetCrew",
  phase: "completed",
  unread: true,
  result: "Принес результат",
  updated_at: "2026-10-16T12:00:00Z",
});
const STALE_TIME = agent({
  agent_id: "stale-time",
  key: "codex:session:stale-time",
  project: "Freshness",
  phase: "completed",
  updated_at: "2026-10-15T08:30:00Z",
});
const UNKNOWN_TIME = agent({
  agent_id: "unknown-time",
  key: "codex:session:unknown-time",
  project: "Freshness",
  phase: "working",
});
const BROKEN_TIME = agent({
  agent_id: "broken-time",
  key: "codex:session:broken-time",
  project: "Freshness",
  phase: "completed",
  updated_at: "вчера вечером",
});
const FUTURE_TIME = agent({
  agent_id: "future-time",
  key: "codex:session:future-time",
  project: "Freshness",
  phase: "completed",
  updated_at: "2026-10-16T09:00:00Z",
});
const PLANNING_AGENT = agent({
  agent_id: "planning",
  key: "codex:session:planning",
  project: "PetCrew",
  phase: "planning",
});
const WAITING_APPROVAL = agent({
  agent_id: "approval",
  key: "codex:session:approval",
  project: "PetCrew",
  phase: "waiting_approval",
});
const WAITING_INPUT = agent({
  agent_id: "input",
  key: "codex:session:input",
  project: "PetCrew",
  phase: "waiting_input",
});
const BLOCKED_AGENT = agent({
  agent_id: "blocked",
  key: "codex:session:blocked",
  project: "PetCrew",
  phase: "blocked",
});
const UNREAD_FAILED = agent({
  agent_id: "unread-failed",
  key: "codex:session:unread-failed",
  project: "PetCrew",
  phase: "failed",
  unread: true,
});

const PROJECTION_INPUT: DemoAgent[] = [
  HIERARCHY_PARENT,
  HIERARCHY_CHILD,
  PLANNING_AGENT,
  WAITING_APPROVAL,
  WAITING_INPUT,
  BLOCKED_AGENT,
  UNREAD_FAILED,
  UNREAD_DONE,
  MISSING_PARENT_CHILD,
  DUPLICATE_ONE,
  DUPLICATE_TWO,
  DUPLICATE_CHILD,
  CYCLE_A,
  CYCLE_B,
  CYCLE_CHILD,
  CROSS_PROVIDER_PARENT,
  CROSS_PROVIDER_SAME_ID,
  CROSS_PROVIDER_CHILD,
  CROSS_PROVIDER_ONLY_PARENT,
  CROSS_PROVIDER_ORPHAN,
  CROSS_PROJECT_CHILD,
  UNNAMED_AGENT,
  STALE_TIME,
  UNKNOWN_TIME,
  BROKEN_TIME,
  FUTURE_TIME,
];

function sectionOf(sections: ReturnType<typeof projectSections>, project: string) {
  const section = sections.find((item) => item.project === project);
  if (!section) throw new Error(`section ${project} not found`);
  return section;
}

describe("projects projection — grouping", () => {
  it("returns no sections for an empty snapshot", () => {
    expect(projectSections([])).toEqual([]);
  });

  it("groups by the exact project string and names the empty project", () => {
    const sections = projectSections(PROJECTION_INPUT);
    const projects = sections.map((section) => section.project);

    expect(projects).toContain("PetCrew");
    expect(projects).toContain("Relay");
    expect(projects).toContain("Без проекта");
    expect(projects).not.toContain("");
    expect(projectLabel(UNNAMED_AGENT)).toBe(PROJECT_UNNAMED);
    expect(projectLabel(agent({ agent_id: "x", project: " Remote " }))).toBe("Remote");
  });

  it("keeps every input card exactly once across all sections", () => {
    const sections = projectSections(PROJECTION_INPUT);
    const rowIds = sections.flatMap((section) => section.rows.map((row) => row.rowId));

    expect(rowIds).toHaveLength(PROJECTION_INPUT.length);
    expect(new Set(rowIds).size).toBe(PROJECTION_INPUT.length);
    const identities = sections.flatMap((section) => section.rows.map((row) => row.identity));
    expect(identities).toContain("codex:session:dup");
    expect(identities.filter((identity) => identity === "codex:session:dup")).toHaveLength(2);
  });

  it("puts attention-heavy projects first", () => {
    const sections = projectSections([
      agent({ agent_id: "calm", project: "Calm", phase: "completed" }),
      agent({ agent_id: "loud", project: "Loud", phase: "blocked" }),
    ]);

    expect(sections.map((section) => section.project)).toEqual(["Loud", "Calm"]);
  });

  it("keeps duplicate row keys unique when an identity contains a generated suffix", () => {
    const rows = projectSections([
      agent({ agent_id: "a" }),
      agent({ agent_id: "a" }),
      agent({ agent_id: "a#1" }),
    ]).flatMap((section) => section.rows);
    expect(new Set(rows.map((row) => row.rowId)).size).toBe(3);
  });
});

describe("projects projection — hierarchy", () => {
  it("attaches a child to an unambiguous same-provider same-project parent", () => {
    const section = sectionOf(projectSections(PROJECTION_INPUT), "PetCrew");
    const parent = section.rows.find((row) => row.agent.agent_id === "parent");
    const child = section.rows.find((row) => row.agent.agent_id === "child");

    expect(parent?.link).toBe("root");
    expect(parent?.depth).toBe(0);
    expect(child?.link).toBe("child");
    expect(child?.depth).toBe(1);
    expect(child?.parentRowId).toBe(parent?.rowId);
    expect(section.rows.map((row) => row.agent.agent_id).indexOf("child"))
      .toBeGreaterThan(section.rows.map((row) => row.agent.agent_id).indexOf("parent"));
  });

  it("keeps a child visible when its parent was filtered out", () => {
    const section = sectionOf(projectSections(PROJECTION_INPUT), "Relay");
    const orphan = section.rows.find((row) => row.agent.agent_id === "orphan");

    expect(orphan).toBeDefined();
    expect(orphan?.link).toBe("flat");
    expect(orphan?.depth).toBe(0);
    expect(orphan?.parentRowId).toBeNull();
  });

  it("renders duplicate identities flat without dropping either card", () => {
    const section = sectionOf(projectSections(PROJECTION_INPUT), "Relay");
    const copies = section.rows.filter((row) => row.identity === "codex:session:dup");
    const child = section.rows.find((row) => row.agent.agent_id === "dup-child");

    expect(copies).toHaveLength(2);
    expect(copies[0].rowId).not.toBe(copies[1].rowId);
    expect(copies.every((row) => row.depth === 0 && row.parentRowId === null)).toBe(true);
    expect(copies.map((row) => row.agent.task).sort()).toEqual(["Вторая копия", "Первая копия"]);
    expect(child?.link).toBe("flat");
    expect(child?.depth).toBe(0);
    expect(child?.parentRowId).toBeNull();
  });

  it("keeps both cycle members and their child visible without duplication", () => {
    const section = sectionOf(projectSections(PROJECTION_INPUT), "Cycle");
    const ids = section.rows.map((row) => row.agent.agent_id);
    const first = section.rows.find((row) => row.agent.agent_id === "cycle-a");
    const second = section.rows.find((row) => row.agent.agent_id === "cycle-b");
    const child = section.rows.find((row) => row.agent.agent_id === "cycle-child");

    expect(ids.sort()).toEqual(["cycle-a", "cycle-b", "cycle-child"]);
    expect(first?.link).toBe("flat");
    expect(second?.link).toBe("flat");
    expect(first?.depth).toBe(0);
    expect(second?.depth).toBe(0);
    expect(child?.link).toBe("child");
    expect(child?.depth).toBe(1);
    expect(child?.parentRowId).toBe(first?.rowId);
  });

  it("refuses parent links across providers and projects", () => {
    const sections = projectSections(PROJECTION_INPUT);
    const section = sectionOf(sections, "Cross");
    const codexParent = section.rows.find((row) => row.agent.agent_id === "shared" && row.agent.provider === "codex");
    const sameIdOpenCode = section.rows.find((row) => row.agent.key === "opencode:session:shared");
    const child = section.rows.find((row) => row.agent.agent_id === "cross-child");
    const orphan = section.rows.find((row) => row.agent.agent_id === "oc-orphan");
    const codexOnly = section.rows.find((row) => row.agent.agent_id === "codex-only");
    const other = sectionOf(sections, "Other");
    const crossProject = other.rows.find((row) => row.agent.agent_id === "cross-project-child");

    expect(codexParent?.link).toBe("root");
    expect(sameIdOpenCode?.link).toBe("root");
    expect(codexOnly?.link).toBe("root");
    expect(child?.link).toBe("child");
    expect(child?.parentRowId).toBe(sameIdOpenCode?.rowId);
    expect(child?.parentRowId).not.toBe(codexParent?.rowId);
    expect(orphan?.link).toBe("flat");
    expect(orphan?.depth).toBe(0);
    expect(crossProject?.link).toBe("flat");
    expect(crossProject?.depth).toBe(0);
    expect(crossProject?.parentRowId).toBeNull();
  });
});

describe("projects projection — attention and results", () => {
  it("counts totals, working, attention and unread results per project", () => {
    const section = sectionOf(projectSections(PROJECTION_INPUT), "PetCrew");

    expect(section.summary.total).toBe(8);
    expect(section.summary.working).toBe(2);
    expect(section.summary.attention).toBe(4);
    expect(section.summary.unreadResults).toBe(3);
  });

  it("classifies working, attention and unread results from real phases only", () => {
    expect(isWorkingAgent(PLANNING_AGENT)).toBe(true);
    expect(isWorkingAgent(WAITING_INPUT)).toBe(false);
    expect(isAttentionAgent(WAITING_INPUT)).toBe(true);
    expect(isAttentionAgent(WAITING_APPROVAL)).toBe(true);
    expect(isAttentionAgent(BLOCKED_AGENT)).toBe(true);
    expect(isAttentionAgent(UNREAD_FAILED)).toBe(true);
    expect(isAttentionAgent(UNREAD_DONE)).toBe(false);
    expect(isUnreadResultAgent(UNREAD_DONE)).toBe(true);
    expect(isUnreadResultAgent(UNREAD_FAILED)).toBe(true);
    expect(isUnreadResultAgent(HIERARCHY_PARENT)).toBe(false);
  });

  it("names the reason for every attention case", () => {
    expect(attentionReason(WAITING_INPUT)).toBe("Нужен ответ");
    expect(attentionReason(WAITING_APPROVAL)).toBe("Нужно разрешение");
    expect(attentionReason(BLOCKED_AGENT)).toBe("Заблокирован");
    expect(attentionReason(UNREAD_FAILED)).toBe("Непрочитанная ошибка");
    expect(attentionReason(PLANNING_AGENT)).toBeNull();
    expect(attentionReason(UNREAD_DONE)).toBeNull();
  });
});

describe("projects projection — freshness", () => {
  it("keeps missing and invalid timestamps unknown instead of zero", () => {
    const section = sectionOf(projectSections(PROJECTION_INPUT), "Freshness");

    expect(latestValidUpdatedAt(UNKNOWN_TIME)).toBeNull();
    expect(latestValidUpdatedAt(BROKEN_TIME)).toBeNull();
    expect(latestValidUpdatedAt({ ...UNKNOWN_TIME, updated_at: "" })).toBeNull();
    expect(section.summary.latestUpdatedAt).toBe(Date.parse("2026-10-16T09:00:00Z"));
    expect(section.summary.latestUpdatedAt).not.toBe(0);
  });

  it("reports the latest valid updated_at and ignores unknown siblings", () => {
    const sections = projectSections([
      UNKNOWN_TIME,
      { ...UNKNOWN_TIME, agent_id: "late", key: "codex:session:late", updated_at: "2026-10-16T11:00:00Z" },
      { ...UNKNOWN_TIME, agent_id: "broken", key: "codex:session:broken", updated_at: "not-a-date" },
    ]);

    expect(sections[0].summary.latestUpdatedAt).toBe(Date.parse("2026-10-16T11:00:00Z"));
    expect(projectSections([UNKNOWN_TIME, BROKEN_TIME])[0].summary.latestUpdatedAt).toBeNull();
  });
});

describe("projects projection — same title across providers", () => {
  it("keeps equal task titles in different providers as separate rows", () => {
    const title = "Собрать карточки";
    const sections = projectSections([
      agent({ agent_id: "codex-twin", key: "codex:session:twin", task: title }),
      agent({
        agent_id: "opencode-twin",
        key: "opencode:session:twin",
        provider: "opencode",
        task: title,
      }),
    ]);
    const rows = sections.flatMap((section) => section.rows);

    expect(sections).toHaveLength(1);
    expect(rows).toHaveLength(2);
    expect(new Set(rows.map((row) => row.rowId)).size).toBe(2);
    expect(rows.map((row) => row.agent.provider).sort()).toEqual(["codex", "opencode"]);
  });
});

describe("projects projection — idle phase", () => {
  const IDLE_AGENT = agent({
    agent_id: "idle-root",
    key: "opencode:session:idle-root",
    provider: "opencode",
    phase: "idle",
    current_action: "Сессия приостановлена в OpenCode",
  });

  it("excludes idle cards from working, attention and unread signals", () => {
    expect(isWorkingAgent(IDLE_AGENT)).toBe(false);
    expect(isAttentionAgent(IDLE_AGENT)).toBe(false);
    expect(attentionReason(IDLE_AGENT)).toBeNull();
    expect(isUnreadResultAgent(IDLE_AGENT)).toBe(false);
  });

  it("keeps idle rows visible without inflating project signals", () => {
    const section = sectionOf(projectSections([IDLE_AGENT]), "PetCrew");

    expect(section.rows).toHaveLength(1);
    expect(section.summary.total).toBe(1);
    expect(section.summary.working).toBe(0);
    expect(section.summary.attention).toBe(0);
    expect(section.summary.unreadResults).toBe(0);
  });
});
