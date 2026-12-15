import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import { ProjectCard } from "./ProjectOverview";
import { hasAcceptedTransfer, projectSignals, sortOverviewProjects, transferOutcome, transferTrace } from "./project-overview";
import type { CoordinatorTransfer, OverviewProject } from "./project-overview";
import type { DemoAgent } from "./types";

const transfer = {
  provider: "opencode", source_thread_id: "01a00000-0000-7000-8000-1f159f67708b",
  agent_id: "root:exact", session_id: "session:exact", completion_id: `completion:${"a".repeat(64)}`,
  terminal_phase: "completed", completed_at: "2026-11-07T08:11:13.183Z",
  updated_at: "2026-11-07T08:12:59Z", state: "accepted",
} satisfies CoordinatorTransfer;
const project: OverviewProject = {
  id: "petcrew", title: "PetCrew", project: "PetCrew", source_path: "projects/petcrew.md", tasks: [],
  coordinator_transfers: [transfer],
};
const agent: DemoAgent = {
  agent_id: transfer.agent_id, session_id: transfer.session_id, provider: "opencode", project: "PetCrew",
  task: "Проверка подхвата передачи", phase: "completed", unread: true, updated_at: transfer.completed_at,
  progress: { kind: "indeterminate", source: "unavailable" }, current_action: "Закончил работу",
};

describe("exact transfer outcome", () => {
  it("prioritizes journal-only uncertainty above ordinary active plans", () => {
    const plain = { ...project, id: "plain", stage: "active", coordinator_transfers: [] };
    const uncertain = { ...project, coordinator_transfers: [{ ...transfer, state: "delivery_uncertain" as const }] };
    expect(sortOverviewProjects([plain, uncertain], [])[0].id).toBe(project.id);
  });
  it("withholds a title from another session even if its agent label and time match", () => {
    const html = renderToStaticMarkup(<ProjectCard project={project} agents={[{ ...agent, session_id: "session:other" }]}
      density="compact" nowMillis={Date.now()} readAt={transfer.updated_at}
      onAcknowledge={vi.fn()} onOpen={vi.fn()} onPickup={vi.fn()} />);
    expect(html).not.toContain('class="project-overview-card__transfer-title"');
    expect(html).toContain("Ответ прочитан и принят");
  });
  it("reconciles accepted terminal while preserving the independent unread flag", () => {
    expect(hasAcceptedTransfer(project, agent)).toBe(true);
    expect(projectSignals(project, [agent])).not.toContain("coordinator_result");
    expect(agent.unread).toBe(true);
  });
  it.each([
    { updated_at: "2026-11-07T08:11:14Z" }, { session_id: "session:other" },
    { agent_id: "root:other" }, { provider: "codex" as const },
    { phase: "working" as const }, { updated_at: undefined },
  ])("preserves unrelated or newer activity: %j", (delta) => {
    expect(hasAcceptedTransfer(project, { ...agent, ...delta })).toBe(false);
  });
  it("retains another pending return and simultaneous work and Owner attention", () => {
    const mixed: OverviewProject = { ...project, attention: "Owner", codex_thread_id: transfer.source_thread_id,
      coordinator_transfers: [transfer, { ...transfer, completion_id: `completion:${"b".repeat(64)}`, state: "return_pending" }] };
    expect(projectSignals(mixed, [agent, { ...agent, agent_id: "working", phase: "working" }]))
      .toEqual(["working", "needs_owner", "coordinator_result"]);
  });
  it("shows pending and uncertain native receipts when an agent is absent", () => {
    expect(projectSignals({ ...project, coordinator_transfers: [{ ...transfer, state: "retry_waiting" }] }, []))
      .toEqual(["coordinator_wait"]);
    expect(projectSignals({ ...project, coordinator_transfers: [{ ...transfer, state: "delivery_uncertain" }] }, []))
      .toEqual(["handoff_attention"]);
  });
  it("retains the error/stop outcome after receipt acceptance", () => {
    expect(transferOutcome({ ...transfer, terminal_phase: "failed" })).toContain("с ошибкой");
    expect(transferOutcome({ ...transfer, terminal_phase: "cancelled" })).toContain("об остановке");
  });
  it("keeps ordinary accepted delivery free of recovery claims", () => {
    expect(transferTrace(transfer)).toEqual({
      delay: null,
      action: "Координатор принял ответ",
      outcome: "Ответ прочитан и принят",
    });
  });
  it("shows the exact source-wake failure and prepared retry with the accepted outcome", () => {
    expect(transferTrace({ ...transfer, source_wake_retry: "retry_prepared" })).toEqual({
      delay: "Первый запуск передачи сорвался",
      action: "Координатор подготовил повтор",
      outcome: "Ответ прочитан и принят",
    });
  });
  it("keeps a prepared retry distinct from a pending or uncertain return", () => {
    const pending = transferTrace({ ...transfer, source_wake_retry: "retry_prepared", state: "return_pending" });
    expect(pending.action).toBe("Координатор подготовил повтор");
    expect(pending.outcome).toBe("Ответ доставлен, ожидает приёмки");
    const uncertain = transferTrace({ ...transfer, source_wake_retry: "retry_prepared", state: "delivery_uncertain" });
    expect(uncertain.action).toBe("Координатор подготовил повтор");
    expect(uncertain.outcome).toBe("Передача требует проверки");
  });
  it("uses only the awaiting-retry flag for an unlaunched source retry", () => {
    expect(transferTrace({ ...transfer, source_wake_retry: "awaiting_retry", state: "retry_waiting" })).toEqual({
      delay: "Первый запуск передачи сорвался",
      action: "Ждёт событийного повтора",
      outcome: "Передача ожидает подхвата",
    });
  });
  it.each([
    { state: "accepted" as const, outcome: "Ответ прочитан и принят" },
    { state: "return_pending" as const, outcome: "Ответ доставлен, ожидает приёмки" },
    { state: "delivery_uncertain" as const, outcome: "Передача требует проверки" },
  ])("reports terminal recovery with the actual $state lifecycle", ({ state, outcome }) => {
    expect(transferTrace({ ...transfer, state, terminal_recovery: "terminal_signal_recovered" })).toEqual({
      delay: "Пропущен сигнал завершения",
      action: "Координатор проверил завершение и восстановил сигнал",
      outcome,
    });
  });
  it("keeps terminal recovery and source retry as separate evidence in details", () => {
    const recovered = { ...transfer, source_wake_retry: "retry_prepared" as const,
      terminal_recovery: "terminal_signal_recovered" as const };
    expect(transferTrace(recovered)).toEqual({
      delay: "Первый запуск передачи сорвался · Пропущен сигнал завершения",
      action: "Координатор проверил завершение и восстановил сигнал; подготовил повтор",
      outcome: "Ответ прочитан и принят",
    });
    const html = renderToStaticMarkup(<ProjectCard project={{ ...project, coordinator_transfers: [recovered] }} agents={[]}
      density="compact" nowMillis={Date.now()} readAt={transfer.updated_at}
      onAcknowledge={vi.fn()} onOpen={vi.fn()} onPickup={vi.fn()} />);
    expect(html).toContain("Задержка: Первый запуск передачи сорвался · Пропущен сигнал завершения");
    expect(html).toContain("Действие: Координатор проверил завершение и восстановил сигнал; подготовил повтор");
  });
  it("reports unknown delay only for an active waiting or uncertain transfer", () => {
    expect(transferTrace({ ...transfer, state: "retry_waiting" }).delay).toBe("Причина задержки в журнале не указана");
    expect(transferTrace({ ...transfer, state: "delivery_uncertain" }).delay).toBe("Причина задержки в журнале не указана");
    expect(transferTrace({ ...transfer, state: "return_pending" }).delay).toBeNull();
    expect(transferTrace(transfer).delay).toBeNull();
  });
  it("renders the route, exact matching title, accepted outcome/time and source button", () => {
    const html = renderToStaticMarkup(<ProjectCard project={project} agents={[agent]} density="compact"
      nowMillis={Date.now()} readAt={transfer.updated_at} onAcknowledge={vi.fn()} onOpen={vi.fn()} onPickup={vi.fn()} />);
    expect(html).toContain('aria-label="Последняя передача координатору"');
    expect(html).toContain("OpenCode → координатор проекта");
    expect(html).toContain("Проверка подхвата передачи");
    expect(html).toContain("Ответ прочитан и принят");
    expect(html).toContain("Действие");
    expect(html).toContain("Итог");
    expect(html).not.toContain("Задержка");
    expect(html).toContain('<dl class="project-overview-card__transfer-trace"');
    expect(html).toContain('<dl class="project-overview-card__transfer-trace" aria-label="Ход передачи"><div><dt>Действие</dt>');
    expect(html).toContain('dateTime="2026-11-07T08:12:59Z"');
    expect(html).toContain("Открыть чат координатора");
    expect(html).not.toContain("Результат у координатора");
    expect(html).not.toContain("completion:");
  });
  it.each([
    { state: "accepted" as const, source_wake_retry: "retry_prepared" as const, result: "Ответ прочитан и принят" },
    { state: "return_pending" as const, source_wake_retry: "retry_prepared" as const, result: "Ответ доставлен, ожидает приёмки" },
    { state: "delivery_uncertain" as const, source_wake_retry: "awaiting_retry" as const, result: "Передача требует проверки" },
  ])("renders lifecycle $state alongside retry provenance", (scenario) => {
    const html = renderToStaticMarkup(<ProjectCard project={{ ...project,
      coordinator_transfers: [{ ...transfer, ...scenario }] }} agents={[]}
      density="compact" nowMillis={Date.now()} readAt={transfer.updated_at}
      onAcknowledge={vi.fn()} onOpen={vi.fn()} onPickup={vi.fn()} />);
    expect(html).toContain("Первый запуск передачи сорвался");
    expect(html).toContain(scenario.result);
    expect(html).not.toContain("completion:");
  });
  it("renders the working and Owner action signals with their navigation link", () => {
    const html = renderToStaticMarkup(<ProjectCard project={{ ...project, attention: "Owner",
      codex_thread_id: transfer.source_thread_id }} agents={[{ ...agent, phase: "working" }]}
      density="compact" nowMillis={Date.now()} readAt={transfer.updated_at}
      onAcknowledge={vi.fn()} onOpen={vi.fn()} onPickup={vi.fn()} />);
    expect(html).toContain("В работе");
    expect(html).toContain("Нужна ты");
    expect(html).toContain("Открыть в Codex");
    expect(html).toContain("Последняя передача координатору");
  });
  it("uses the shared team's exact terminal title, leaving disclosure closed", () => {
    const html = renderToStaticMarkup(<ProjectCard project={project} agents={[]}
      sharedTeam={{ workspace: "c:/Demo/petcrew", projects: [project], agents: [agent] }} density="compact"
      nowMillis={Date.now()} readAt={transfer.updated_at} onAcknowledge={vi.fn()} onOpen={vi.fn()} onPickup={vi.fn()} />);
    expect(html).toContain("Проверка подхвата передачи");
    expect(html).not.toContain("<details open");
  });
  it("keeps the existing three-field card when the journal is absent", () => {
    const html = renderToStaticMarkup(<ProjectCard project={{ ...project, coordinator_transfers: undefined }} agents={[]}
      density="compact" nowMillis={Date.now()} readAt={transfer.updated_at}
      onAcknowledge={vi.fn()} onOpen={vi.fn()} onPickup={vi.fn()} />);
    expect(html).not.toContain("Последняя передача координатору");
    expect(html).toContain("Следующий шаг");
  });
});
