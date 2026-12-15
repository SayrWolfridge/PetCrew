import { describe, expect, it, vi } from "vitest";
import {
  chooseAccountModel,
  assertPreviewReadableAction,
  canLoadAccountModels,
  formatMoscowDate,
  formatRecordDate,
  friendlyAccountError,
  getAccountModels,
  greetAccount,
  readAccountsSnapshot,
  refreshAccount,
  remainingLabel,
  unwrapEnvelope,
} from "./accounts";
import { subscriptionEventText, windowDuration } from "./AccountsPanel";

describe("accounts transport and display helpers", () => {
  it("reads a backend snapshot while filling optional v1 collections", async () => {
    const transport = vi.fn().mockResolvedValue({
      schema_version: 1, refresh_seconds: 300, attempted_at: null,
      accounts: [{ id: "codex:1", service: "Codex", account: "a@example", source: "codex-local", observed_at: null, error_code: null, windows: [] }],
    });
    const result = await readAccountsSnapshot(transport);
    expect(transport).toHaveBeenCalledExactlyOnceWith({ action: "snapshot" });
    expect(result.accounts).toHaveLength(1);
    expect(result.subscriptions).toEqual([]);
    expect(result.refreshing_accounts).toEqual([]);
    expect(result.capabilities).toEqual({});
    expect(result.selected_models).toEqual({});
  });

  it("preserves distinct all-account and per-account refresh scopes", async () => {
    const transport = vi.fn().mockResolvedValue(undefined);
    await refreshAccount(transport, null);
    await refreshAccount(transport, "xiaomi:user-7");
    expect(transport.mock.calls).toEqual([
      [{ action: "refresh", account_id: null }],
      [{ action: "refresh", account_id: "xiaomi:user-7" }],
    ]);
  });

  it("sends one greeting only when the caller explicitly invokes the action", async () => {
    const transport = vi.fn().mockResolvedValue({ response: "Привет" });
    const response = await greetAccount(transport, "go:account-2");
    expect(response).toBe("Привет");
    expect(transport).toHaveBeenCalledExactlyOnceWith({ action: "greet", account_id: "go:account-2" });
  });

  it("allows a provider catalog before greeting capability becomes true", () => {
    expect(canLoadAccountModels({ greet: false, model_options: true, reason: "codex_model_selection_required" })).toBe(true);
    expect(canLoadAccountModels({ greet: false, reason: "quota_source_unbound" })).toBe(false);
    expect(canLoadAccountModels({ greet: true })).toBe(true);
  });

  it("keeps a valid empty completion visible as an acknowledged send", async () => {
    const transport = vi.fn().mockResolvedValue({ response: "  " });
    expect(await greetAccount(transport, "codex:account-1")).toBe("Сообщение отправлено. Обновляем лимиты");
  });

  it("loads model choices and persists the selected model through explicit actions", async () => {
    const transport = vi.fn()
      .mockResolvedValueOnce({ models: [{ id: "mimo-1", label: "MiMo" }] })
      .mockResolvedValueOnce({ account_id: "xiaomi:1", model: "mimo-1" });
    expect(await getAccountModels(transport, "xiaomi:1")).toEqual([{ id: "mimo-1", label: "MiMo" }]);
    await chooseAccountModel(transport, "xiaomi:1", "mimo-1");
    expect(transport.mock.calls).toEqual([
      [{ action: "model_options", account_id: "xiaomi:1" }],
      [{ action: "set_model", account_id: "xiaomi:1", model: "mimo-1" }],
    ]);
  });

  it("unwraps only successful RPC envelopes and converts source codes to readable errors", () => {
    expect(unwrapEnvelope({ id: 3, ok: true, result: { accounts: [] } })).toEqual({ accounts: [] });
    expect(() => unwrapEnvelope({ id: 3, ok: false, error: "auth_expired" })).toThrow("auth_expired");
    expect(friendlyAccountError("auth_expired")).toContain("Сессия истекла");
    expect(friendlyAccountError("unknown_internal_code")).toContain("Не удалось обновить");
    expect(friendlyAccountError("account_identity_stale")).toContain("предыдущему аккаунту");
    expect(friendlyAccountError("identitychanged")).toContain("другой аккаунт");
    expect(friendlyAccountError("toolblocked")).toContain("проверка Codex");
    expect(friendlyAccountError("requestfailed")).toContain("Codex завершился ошибкой");
    expect(friendlyAccountError("worker_timeout")).toContain("Сборщик аккаунтов");
    expect(friendlyAccountError("native_worker_error")).toContain("Сборщик аккаунтов");
    expect(friendlyAccountError("codex_model_selection_required")).toBe("Загрузите модели и выберите модель");
  });

  it("keeps preview transport read-only while allowing saved snapshot and model metadata", () => {
    expect(() => assertPreviewReadableAction("snapshot")).not.toThrow();
    expect(() => assertPreviewReadableAction("model_options")).not.toThrow();
    for (const action of ["refresh", "set_model", "greet", "bind_xiaomi_key"] as const) {
      expect(() => assertPreviewReadableAction(action)).toThrow("preview_only");
    }
  });

  it("formats exact credits, percentages, and Moscow timestamps", () => {
    expect(remainingLabel({ label: "credits", used_percent: null, remaining_percent: 75, remaining: 1250, limit: 5000, unit: "токенов" })).toContain("75%");
    expect(remainingLabel({ label: "weekly", used_percent: 34.5, remaining_percent: 65.5 })).toContain("65,5%");
    expect(formatMoscowDate("2026-10-08T09:00:00Z")).toContain("12:00");
    expect(formatRecordDate("2026-10-08")).toBe("08.10.2026");
    expect(formatRecordDate(null)).toBe("Дата уточняется");
  });

  it("renders compact usage periods and one label for unknown subscription dates", () => {
    expect(windowDuration(10_080)).toBe("7 дней");
    expect(windowDuration(300)).toBe("5 часов");
    expect(windowDuration(90)).toBe("90 мин");
    expect(subscriptionEventText("unknown", null)).toBe("Дата уточняется");
    expect(subscriptionEventText("ends", "2026-10-30")).toBe("Окончание срока · 30.10.2026");
  });
});
