import type { AgentPhase, DemoAgent, Provider } from "./types";
import { hasInputAttention } from "./model";

export const PROJECT_UNNAMED = "Без проекта";
export const UNREAD_FAILED_REASON = "Непрочитанная ошибка";

export type ProjectRowLink = "root" | "child" | "flat";

export interface ProjectRow {
  agent: DemoAgent;
  identity: string;
  rowId: string;
  depth: number;
  parentRowId: string | null;
  link: ProjectRowLink;
}

export interface ProjectSummary {
  total: number;
  working: number;
  attention: number;
  unreadResults: number;
  latestUpdatedAt: number | null;
}

export interface ProjectSection {
  project: string;
  rows: ProjectRow[];
  summary: ProjectSummary;
}

const TERMINAL_PHASES: ReadonlySet<AgentPhase> = new Set(["completed", "failed", "cancelled"]);

const ATTENTION_REASONS: Partial<Record<AgentPhase, string>> = {
  waiting_input: "Нужен ответ",
  waiting_approval: "Нужно разрешение",
  blocked: "Заблокирован",
};

export function agentIdentity(agent: DemoAgent): string {
  return agent.key ?? agent.agent_id;
}

export function projectLabel(agent: DemoAgent): string {
  return agent.project.trim() || PROJECT_UNNAMED;
}

export function isTerminalAgent(agent: DemoAgent): boolean {
  return TERMINAL_PHASES.has(agent.phase);
}

export function isWorkingAgent(agent: DemoAgent): boolean {
  return agent.phase === "working" || agent.phase === "planning";
}

export function isAttentionAgent(agent: DemoAgent): boolean {
  return (
    hasInputAttention(agent)
    || agent.phase === "waiting_input"
    || agent.phase === "waiting_approval"
    || agent.phase === "blocked"
    || (agent.phase === "failed" && Boolean(agent.unread))
  );
}

export function attentionReason(agent: DemoAgent): string | null {
  if (hasInputAttention(agent)) return "Нужен ответ";
  if (agent.phase === "failed") return agent.unread ? UNREAD_FAILED_REASON : null;
  return ATTENTION_REASONS[agent.phase] ?? null;
}

export function isUnreadResultAgent(agent: DemoAgent): boolean {
  return isTerminalAgent(agent) && Boolean(agent.unread);
}

export function latestValidUpdatedAt(agent: DemoAgent): number | null {
  const raw = agent.updated_at;
  if (typeof raw !== "string" || raw.trim() === "") return null;
  const millis = Date.parse(raw);
  return Number.isFinite(millis) ? millis : null;
}

function declaredParentRef(agent: DemoAgent): string | null {
  const parent = agent.parent_agent_id;
  return typeof parent === "string" && parent.trim().length > 0 ? parent.trim() : null;
}

function scopeKey(provider: Provider, project: string, identity: string): string {
  return `${provider}\u0000${project}\u0000${identity}`;
}

interface IndexedAgent {
  agent: DemoAgent;
  index: number;
  identity: string;
  label: string;
  scope: string;
}

function summarize(agents: DemoAgent[]): ProjectSummary {
  let working = 0;
  let attention = 0;
  let unreadResults = 0;
  let latestUpdatedAt: number | null = null;
  for (const agent of agents) {
    if (isWorkingAgent(agent)) working += 1;
    if (isAttentionAgent(agent)) attention += 1;
    if (isUnreadResultAgent(agent)) unreadResults += 1;
    const millis = latestValidUpdatedAt(agent);
    if (millis !== null && (latestUpdatedAt === null || millis > latestUpdatedAt)) {
      latestUpdatedAt = millis;
    }
  }
  return { total: agents.length, working, attention, unreadResults, latestUpdatedAt };
}

export function projectSections(agents: DemoAgent[]): ProjectSection[] {
  const entries: IndexedAgent[] = agents.map((agent, index) => {
    const identity = agentIdentity(agent);
    const label = projectLabel(agent);
    return { agent, index, identity, label, scope: scopeKey(agent.provider, label, identity) };
  });

  const identityOccurrences = new Map<string, number>();
  const rowIds: string[] = entries.map((entry) => {
    const occurrence = identityOccurrences.get(entry.identity) ?? 0;
    identityOccurrences.set(entry.identity, occurrence + 1);
    return JSON.stringify([entry.identity, occurrence]);
  });

  const byScope = new Map<string, number[]>();
  const agentIdByScope = new Map<string, number[]>();
  for (const entry of entries) {
    const bucket = byScope.get(entry.scope);
    if (bucket) bucket.push(entry.index);
    else byScope.set(entry.scope, [entry.index]);

    const agentIdScope = scopeKey(entry.agent.provider, entry.label, entry.agent.agent_id);
    const agentIdBucket = agentIdByScope.get(agentIdScope);
    if (agentIdBucket) agentIdBucket.push(entry.index);
    else agentIdByScope.set(agentIdScope, [entry.index]);
  }

  const ambiguous = new Set<number>();
  for (const bucket of byScope.values()) {
    if (bucket.length > 1) for (const index of bucket) ambiguous.add(index);
  }

  const resolvedParent = new Map<number, number>();
  for (const entry of entries) {
    if (ambiguous.has(entry.index)) continue;
    const parentRef = declaredParentRef(entry.agent);
    if (parentRef === null) continue;
    if (parentRef === entry.identity || parentRef === entry.agent.agent_id) continue;
    const candidates = new Set<number>();
    for (const index of byScope.get(scopeKey(entry.agent.provider, entry.label, parentRef)) ?? []) {
      candidates.add(index);
    }
    for (const index of agentIdByScope.get(scopeKey(entry.agent.provider, entry.label, parentRef)) ?? []) {
      candidates.add(index);
    }
    if (candidates.size !== 1) continue;
    const parentIndex = [...candidates][0];
    if (parentIndex === entry.index || ambiguous.has(parentIndex)) continue;
    resolvedParent.set(entry.index, parentIndex);
  }

  const cyclic = new Set<number>();
  const settled = new Set<number>();
  for (const entry of entries) {
    if (settled.has(entry.index)) continue;
    const path: number[] = [];
    const onPath = new Set<number>();
    let cursor: number | undefined = entry.index;
    while (cursor !== undefined && !settled.has(cursor) && !onPath.has(cursor)) {
      onPath.add(cursor);
      path.push(cursor);
      cursor = resolvedParent.get(cursor);
    }
    if (cursor !== undefined && onPath.has(cursor)) {
      const start = path.indexOf(cursor);
      for (let position = start; position < path.length; position += 1) cyclic.add(path[position]);
    }
    for (const index of path) settled.add(index);
  }

  const treeParent = new Map<number, number>();
  for (const [index, parent] of resolvedParent) {
    if (!cyclic.has(index)) treeParent.set(index, parent);
  }

  const children = new Map<number, number[]>();
  for (const entry of entries) {
    const parent = treeParent.get(entry.index);
    if (parent === undefined) continue;
    const bucket = children.get(parent);
    if (bucket) bucket.push(entry.index);
    else children.set(parent, [entry.index]);
  }

  const depthCache = new Map<number, number>();
  const depthOf = (index: number): number => {
    const existing = depthCache.get(index);
    if (existing !== undefined) return existing;
    const chain: number[] = [];
    let cursor: number | undefined = index;
    while (cursor !== undefined && !depthCache.has(cursor)) {
      chain.push(cursor);
      cursor = treeParent.get(cursor);
    }
    let depth = cursor === undefined ? -1 : (depthCache.get(cursor) as number);
    for (let position = chain.length - 1; position >= 0; position -= 1) {
      depth += 1;
      depthCache.set(chain[position], depth);
    }
    return depthCache.get(index) as number;
  };

  const ordered: number[] = [];
  for (const entry of entries) {
    if (treeParent.has(entry.index)) continue;
    const stack: number[] = [entry.index];
    while (stack.length > 0) {
      const index = stack.pop() as number;
      ordered.push(index);
      const kids = children.get(index);
      if (kids) {
        for (let position = kids.length - 1; position >= 0; position -= 1) stack.push(kids[position]);
      }
    }
  }

  const rowsByIndex = new Map<number, ProjectRow>();
  for (const index of ordered) {
    const entry = entries[index];
    const parent = treeParent.get(index);
    const declared = declaredParentRef(entry.agent);
    rowsByIndex.set(index, {
      agent: entry.agent,
      identity: entry.identity,
      rowId: rowIds[index],
      depth: depthOf(index),
      parentRowId: parent === undefined ? null : rowIds[parent],
      link: parent !== undefined ? "child" : declared === null ? "root" : "flat",
    });
  }

  const rowsByProject = new Map<string, ProjectRow[]>();
  for (const index of ordered) {
    const entry = entries[index];
    const row = rowsByIndex.get(index) as ProjectRow;
    const bucket = rowsByProject.get(entry.label);
    if (bucket) bucket.push(row);
    else rowsByProject.set(entry.label, [row]);
  }

  return [...rowsByProject.entries()]
    .map(([project, rows]) => ({
      project,
      rows,
      summary: summarize(rows.map((row) => row.agent)),
    }))
    .sort((left, right) => {
      if (right.summary.attention !== left.summary.attention) {
        return right.summary.attention - left.summary.attention;
      }
      if (right.summary.unreadResults !== left.summary.unreadResults) {
        return right.summary.unreadResults - left.summary.unreadResults;
      }
      if (right.summary.total !== left.summary.total) {
        return right.summary.total - left.summary.total;
      }
      return left.project.localeCompare(right.project, "ru");
    });
}
