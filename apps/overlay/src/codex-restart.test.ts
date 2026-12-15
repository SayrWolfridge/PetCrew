import { describe, expect, it } from "vitest";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { CodexRestartControl } from "./codex-restart-control";
import { codexPressureGuidance, requestCodexRestart } from "./codex-restart";
import type { CodexPressureResult } from "./hub";

function pressure(overrides: Partial<CodexPressureResult> = {}): CodexPressureResult {
  return {
    desktop_pid: 1,
    app_server_pid: 2,
    descendant_count: 3,
    direct_child_count: 2,
    runtime_cohort_count: 1,
    direct_child_names: [],
    recent_signals: [],
    suspected_thread_ids: [],
    tool_app_server_count: 0,
    orphan_tool_app_server_count: 0,
    orphan_tool_app_server_pids: [],
    ...overrides,
  };
}

describe("manual Codex Desktop restart", () => {
  it("renders the whole-app action with a disabled busy state", () => {
    const render = (busy: boolean) => renderToStaticMarkup(createElement(CodexRestartControl, {
      busy,
      inspecting: false,
      cleaning: false,
      suspectedThreadId: null,
      onInspect: () => undefined,
      onCleanup: () => undefined,
      onOpenSuspected: () => undefined,
      onRestart: () => undefined,
      authRecovering: false,
      onAuthRecovery: () => undefined,
    }));
    expect(render(false)).toContain("Проверить нагрузку");
    expect(render(false)).toContain("Убрать сироты");
    expect(render(false)).toContain("Аварийно восстановить Codex");
    expect(render(false)).toContain("Сохранит снимок и восстановит Codex");
    expect(render(false)).not.toContain("Перезапустить App Server");
    expect(render(true)).toContain("disabled");
    expect(render(true)).toContain("Восстанавливаю…");
  });

  it("shows a distinct read-only inspection busy state", () => {
    const html = renderToStaticMarkup(createElement(CodexRestartControl, {
      busy: false,
      inspecting: true,
      cleaning: false,
      suspectedThreadId: null,
      onInspect: () => undefined,
      onCleanup: () => undefined,
      onOpenSuspected: () => undefined,
      onRestart: () => undefined,
      authRecovering: false,
      onAuthRecovery: () => undefined,
    }));
    expect(html).toContain("Проверяю…");
    expect(html.match(/disabled/g)?.length).toBe(4);
  });

  it("offers navigation when inspection identifies a looping task", () => {
    const threadId = "01a00000-0000-7000-8000-c92c59d480fc";
    const html = renderToStaticMarkup(createElement(CodexRestartControl, {
      busy: false,
      inspecting: false,
      cleaning: false,
      suspectedThreadId: threadId,
      onInspect: () => undefined,
      onCleanup: () => undefined,
      onOpenSuspected: () => undefined,
      onRestart: () => undefined,
      authRecovering: false,
      onAuthRecovery: () => undefined,
    }));
    expect(html).toContain("Открыть зацикленную задачу");
    expect(html).toContain(threadId);
  });

  it("explains why orphan cleanup cannot repair a live App Server failure", () => {
    const guidance = codexPressureGuidance(pressure({ recent_signals: ["appserver_timeout"] }));
    expect(guidance.suspectedThreadId).toBeNull();
    expect(guidance.message).toContain("Зафиксирован сбой App Server или очереди");
    expect(guidance.message).toContain("Аварийно восстановить Codex");
  });

  it("identifies external API failure before blaming a local task or process", () => {
    const guidance = codexPressureGuidance(pressure({
      recent_signals: [
        "codex_api_dns_failure",
        "codex_api_access_denied",
        "model_list_refresh_timeout",
        "codex_api_attestation_timeout",
        "turn_input_integrity_error",
      ],
      suspected_thread_ids: ["01a00000-0000-7000-8000-c92c59d480fc"],
    }));
    expect(guidance.suspectedThreadId).toBeNull();
    expect(guidance.message).toContain("не разрешается адрес сервиса Codex");
    expect(guidance.message).toContain("сервис Codex отклонил доступ");
    expect(guidance.message).toContain("сбой соединения или доступа");
    expect(guidance.message).toContain("Доступ к внешнему сервису проверяется отдельно");
  });

  it("does not confuse online model refresh timeout with a stuck model child", () => {
    const guidance = codexPressureGuidance(pressure({
      recent_signals: ["model_list_refresh_timeout"],
    }));
    expect(guidance.message).toContain("таймаут обновления списка моделей");
    expect(guidance.message).toContain("Зафиксирован таймаут списка моделей или проверки доступа");
  });

  it("prioritizes an evidenced looping task over broader pressure signals", () => {
    const threadId = "01a00000-0000-7000-8000-c92c59d480fc";
    const guidance = codexPressureGuidance(pressure({
      recent_signals: ["turn_input_integrity_error", "request_pressure"],
      suspected_thread_ids: [threadId],
    }));
    expect(guidance.suspectedThreadId).toBe(threadId);
    expect(guidance.message).toContain(`ошибка задачи ${threadId}`);
    expect(guidance.message).toContain("остановите текущий ход");
  });

  it("directs proven orphans to the guarded cleanup", () => {
    const guidance = codexPressureGuidance(pressure({ orphan_tool_app_server_count: 2 }));
    expect(guidance.message).toContain("можно использовать «Убрать сироты»");
  });

  it("shows unknown response evidence for an older binary with empty warnings and live PIDs", () => {
    const message = codexPressureGuidance(pressure()).message;
    expect(message).toContain("Desktop PID: 1; App Server PID: 2");
    expect(message).toContain("Время проверки: неизвестно");
    expect(message).toContain("Диагностика: доступность неизвестна");
    expect(message).toContain("Свежих данных об ответе сервера нет");
    expect(message).toContain("доказанных сирот: 0");
    expect(message).toContain("Аварийно восстановить Codex");
    expect(message).not.toMatch(/всё хорошо|Признаков зависания|healthy/);
  });

  it.each(["missing", "unreadable", "oversized", "partial", "generation_unknown"] as const)(
    "displays diagnostic source status %s", (status) => {
      const message = codexPressureGuidance(pressure({
        inspected_at: "2026-10-07T20:10:00Z",
        diagnostic_evidence: { status, latest_event_at: null, last_failure: null },
      })).message;
      expect(message).toContain("Время проверки: 2026-10-07T20:10:00.000Z");
      expect(message).toContain("Свежих данных об ответе сервера нет");
      expect(message).not.toContain("Признаков зависания");
    },
  );

  it.each([
    ["recent_response", 30, "ответ в пределах 120 с"],
    ["stale_response", 900, "ответ старше 120 с"],
  ] as const)("shows dated %s evidence with its age", (status, age, freshness) => {
    const message = codexPressureGuidance(pressure({
      rpc_response_evidence: { status, source_status: "available", last_response_at: "2026-10-07T20:00:00Z",
        last_method: "model/list", age_seconds: age },
    })).message;
    expect(message).toContain("Последний подтверждённый ответ сервера: model/list, 2026-10-07T20:00:00.000Z");
    expect(message).toContain(`давность ${age} с`);
    expect(message).toContain(freshness);
    expect(message).toContain("Аварийно восстановить Codex");
  });

  it("retains a historical access failure despite a recent generic response", () => {
    const message = codexPressureGuidance(pressure({
      diagnostic_evidence: { status: "partial", latest_event_at: "2026-10-07T19:00:00Z",
        last_failure: { code: "codex_api_access_denied", occurred_at: "2026-10-07T19:00:00Z" } },
      rpc_response_evidence: { status: "recent_response", source_status: "available", last_response_at: "2026-10-07T20:00:00Z",
        last_method: "model/list", age_seconds: 30 },
    })).message;
    expect(message).toContain("Последняя зафиксированная ошибка: сервис Codex отклонил доступ, 2026-10-07T19:00:00.000Z");
    expect(message).toContain("Диагностика: доступна частично");
    expect(message).toContain("Последний подтверждённый ответ сервера: model/list");
    expect(message).toContain("Доступ к внешнему сервису проверяется отдельно");
    expect(message).not.toMatch(/доступ восстановлен|всё хорошо|Признаков зависания/);
  });

  it("keeps a dated older App Server failure visible", () => {
    const message = codexPressureGuidance(pressure({
      diagnostic_evidence: { status: "available", latest_event_at: "2026-10-07T19:00:00Z",
        last_failure: { code: "appserver_timeout", occurred_at: "2026-10-07T19:00:00Z" } },
    })).message;
    expect(message).toContain("таймаут App Server, 2026-10-07T19:00:00.000Z");
    expect(message).toContain("Зафиксирован сбой App Server или очереди");
  });

  it("retains task navigation priority over orphans and local failures", () => {
    const threadId = "01a00000-0000-7000-8000-c92c59d480fc";
    const guidance = codexPressureGuidance(pressure({
      recent_signals: ["appserver_timeout"], suspected_thread_ids: [threadId], orphan_tool_app_server_count: 2,
    }));
    expect(guidance.suspectedThreadId).toBe(threadId);
    expect(guidance.message).toContain(`ошибка задачи ${threadId}`);
  });

  it("retains orphan cleanup priority over broader local failure", () => {
    const guidance = codexPressureGuidance(pressure({ recent_signals: ["appserver_timeout"], orphan_tool_app_server_count: 2 }));
    expect(guidance.message).toContain("можно использовать «Убрать сироты»");
  });

  it("excludes unsupported raw signal and method text from displayed evidence", () => {
    const sentinel = "PROMPT_TOKEN_SENTINEL_61007";
    const message = codexPressureGuidance(pressure({
      recent_signals: [sentinel],
      diagnostic_evidence: { status: "available", latest_event_at: null, last_failure: { code: sentinel, occurred_at: sentinel } },
      rpc_response_evidence: { status: "recent_response", source_status: "available", last_response_at: sentinel, last_method: sentinel, age_seconds: 1 },
    })).message;
    expect(message).not.toContain(sentinel);
    expect(message).toContain("Свежих данных об ответе сервера нет");
  });

  it("never invokes native restart when the warning is declined", async () => {
    const calls: string[] = [];
    const outcome = await requestCodexRestart(
      (message) => { calls.push(message); return false; },
      async () => { calls.push("restart"); },
      () => { calls.push("start"); },
    );
    expect(outcome).toBe("cancelled");
    expect(calls).toHaveLength(1);
    expect(calls[0]).toContain("весь Codex");
    expect(calls[0]).toContain("принудительно завершит");
    expect(calls[0]).toContain("Все текущие ходы могут прерваться");
  });

  it("invokes once only after confirmation", async () => {
    const calls: string[] = [];
    const outcome = await requestCodexRestart(
      () => { calls.push("confirm"); return true; },
      async () => { calls.push("restart"); },
      () => { calls.push("start"); },
    );
    expect(outcome).toBe("restarted");
    expect(calls).toEqual(["confirm", "start", "restart"]);
  });
});
