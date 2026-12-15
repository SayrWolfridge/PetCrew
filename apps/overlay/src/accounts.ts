import { invoke } from "@tauri-apps/api/core";

export type QuotaWindow = {
  label: string;
  used_percent: number | null;
  remaining_percent: number | null;
  window_minutes?: number | null;
  resets_at?: string | null;
  remaining?: number | null;
  limit?: number | null;
  credit_remaining?: number | null;
  credit_limit?: number | null;
  unit?: string | null;
};

export type AccountRow = {
  id: string;
  service: string;
  account: string;
  label?: string;
  plan?: string;
  source: string;
  observed_at: string | null;
  period_ends_at?: string | null;
  error_code: string | null;
  windows: QuotaWindow[];
};

export type AccountSubscription = {
  id: string;
  service: string;
  account: string;
  users?: string[];
  plan?: string | null;
  status?: string | null;
  event_kind?: string | null;
  event_date?: string | null;
  account_id?: string | null;
  amount?: number | null;
  currency?: string | null;
  billing_period?: string | null;
  observed_at?: string | null;
  manual_updated_at?: string | null;
};

export type AccountCapability = {
  greet: boolean;
  model_options?: boolean;
  refresh?: boolean;
  reason?: string | null;
  connect_xiaomi?: boolean;
  bind_xiaomi_key?: boolean;
};

export type AccountSnapshot = {
  schema_version: number;
  refresh_seconds: number;
  attempted_at: string | null;
  accounts: AccountRow[];
  subscriptions: AccountSubscription[];
  refreshing_accounts: string[];
  capabilities: Record<string, AccountCapability>;
  selected_models: Record<string, string | null>;
  source_sharing?: Record<string, string[]>;
  preview_model_options?: Record<string, ModelOption[]>;
};

export type ModelOption = { id: string; label: string };
export type AccountsRequest =
  | { action: "snapshot" }
  | { action: "refresh"; account_id: string | null }
  | { action: "model_options"; account_id: string }
  | { action: "set_model"; account_id: string; model: string }
  | { action: "greet"; account_id: string }
  | { action: "bind_xiaomi_key"; account_id: string };

export type AccountsTransport = (request: AccountsRequest) => Promise<unknown>;

let previewSnapshot: AccountSnapshot | null = null;

export function isAccountsPreview(): boolean {
  return new URLSearchParams(window.location.search).get("accounts_preview") === "1";
}

export function assertPreviewReadableAction(action: AccountsRequest["action"]): void {
  if (action !== "snapshot" && action !== "model_options") throw new Error("preview_only");
}

export function unwrapEnvelope(value: unknown): unknown {
  if (typeof value !== "object" || value === null || !("ok" in value)) return value;
  const envelope = value as { ok?: unknown; result?: unknown; error?: unknown };
  if (envelope.ok !== true) throw new Error(typeof envelope.error === "string" ? envelope.error : "request_failed");
  return envelope.result;
}

export async function requestAccounts(request: AccountsRequest): Promise<unknown> {
  if (isAccountsPreview()) {
    assertPreviewReadableAction(request.action);
    if (request.action === "snapshot") {
      const response = await fetch("/accounts-preview.json", { cache: "no-store" });
      if (!response.ok) throw new Error("preview_snapshot_unavailable");
      previewSnapshot = await response.json() as AccountSnapshot;
      return previewSnapshot;
    }
    if (request.action === "model_options") {
      const models = previewSnapshot?.preview_model_options?.[request.account_id] ?? [];
      return { account_id: request.account_id, models };
    }
    throw new Error("preview_only");
  }
  const value = await invoke<unknown>("accounts_request", { request });
  return unwrapEnvelope(value);
}

export async function readAccountsSnapshot(transport: AccountsTransport = requestAccounts): Promise<AccountSnapshot> {
  const value = await transport({ action: "snapshot" });
  if (!value || typeof value !== "object" || !Array.isArray((value as AccountSnapshot).accounts)) {
    throw new Error("invalid_snapshot");
  }
  const snapshot = value as AccountSnapshot;
  return {
    ...snapshot,
    subscriptions: Array.isArray(snapshot.subscriptions) ? snapshot.subscriptions : [],
    refreshing_accounts: Array.isArray(snapshot.refreshing_accounts) ? snapshot.refreshing_accounts : [],
    capabilities: snapshot.capabilities ?? {},
    selected_models: snapshot.selected_models ?? {},
  };
}

export function friendlyAccountError(code: string | null | undefined): string | null {
  if (!code) return null;
  const labels: Record<string, string> = {
    unavailable: "Источник пока недоступен",
    auth_expired: "Сессия истекла. Обновите вход в сервис",
    xiaomi_login_required: "Войдите в Xiaomi в отдельном окне, затем подключите сессию",
    auth_error: "Сервис отклонил авторизацию",
    unauthorized: "Сервис отклонил авторизацию",
    account_changed: "Аккаунт изменился. Обновите данные",
    account_identity_stale: "Данные относятся к предыдущему аккаунту. Обновите источник",
    identitychanged: "В Codex выбран другой аккаунт. Проверьте текущий вход и обновите источник",
    identity_changed: "В Codex выбран другой аккаунт. Проверьте текущий вход и обновите источник",
    quota_source_unbound: "Лимит пока не связан с подтверждённым источником аккаунта",
    quota_not_reported: "Сервис пока не сообщает лимит",
    profile_unavailable: "Профиль аккаунта пока недоступен",
    rate_limited: "Сервис просит подождать перед обновлением",
    timeout: "Сервис не ответил вовремя",
    worker_timeout: "Сборщик аккаунтов не завершил запрос вовремя",
    rpc_timeout: "Внутренний запрос PetCrew превысил время ожидания",
    native_timeout: "Команда Monitor не завершила запрос вовремя",
    native_worker_error: "Сборщик аккаунтов завершился с ошибкой",
    worker_error: "Сборщик аккаунтов завершился с ошибкой",
    connection: "Соединение с источником недоступно",
    connection_error: "Соединение с источником недоступно",
    toolblocked: "Системная проверка Codex остановила запрос",
    tool_blocked: "Системная проверка Codex остановила запрос",
    requestfailed: "Запрос к Codex завершился ошибкой",
    request_failed: "Запрос к Codex завершился ошибкой",
    codex_model_selection_required: "Загрузите модели и выберите модель",
    schema: "Сервис вернул данные в неизвестном формате",
    invalid_response: "Сервис вернул данные в неизвестном формате",
    preview_only: "В предпросмотре доступны только сохранённые данные и список моделей",
    preview_snapshot_unavailable: "Сохранённый снимок предпросмотра недоступен",
    provider_unavailable: "Сервис временно недоступен",
  };
  return labels[code] ?? "Не удалось обновить данные источника";
}

export function canLoadAccountModels(capability: AccountCapability | undefined): boolean {
  return capability ? capability.model_options ?? capability.greet : true;
}

export function formatMoscowDate(value: string | null | undefined): string {
  if (!value) return "—";
  const date = new Date(value);
  if (!Number.isFinite(date.getTime())) return "—";
  return new Intl.DateTimeFormat("ru-RU", {
    timeZone: "Europe/Moscow", day: "2-digit", month: "2-digit", year: "numeric",
    hour: "2-digit", minute: "2-digit",
  }).format(date);
}

export function formatRecordDate(value: string | null | undefined): string {
  if (!value) return "Дата уточняется";
  const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(value);
  if (match) {
    const date = new Date(Date.UTC(Number(match[1]), Number(match[2]) - 1, Number(match[3])));
    if (date.getUTCFullYear() !== Number(match[1]) || date.getUTCMonth() !== Number(match[2]) - 1 || date.getUTCDate() !== Number(match[3])) return "Дата уточняется";
    return new Intl.DateTimeFormat("ru-RU", { timeZone: "UTC", day: "2-digit", month: "2-digit", year: "numeric" }).format(date);
  }
  return formatMoscowDate(value);
}

export function remainingLabel(window: QuotaWindow): string {
  const remaining = window.credit_remaining ?? window.remaining;
  const limit = window.credit_limit ?? window.limit;
  if (typeof remaining === "number" && typeof limit === "number") {
    const amount = new Intl.NumberFormat("ru-RU", { maximumFractionDigits: 2 }).format(remaining);
    const total = new Intl.NumberFormat("ru-RU", { maximumFractionDigits: 2 }).format(limit);
    const percent = typeof window.remaining_percent === "number"
      ? ` · ${new Intl.NumberFormat("ru-RU", { maximumFractionDigits: 1 }).format(window.remaining_percent)}% осталось`
      : "";
    return `${amount} / ${total}${window.unit ? ` ${window.unit}` : ""}${percent}`;
  }
  if (typeof window.remaining_percent === "number") {
    return `${new Intl.NumberFormat("ru-RU", { maximumFractionDigits: 1 }).format(window.remaining_percent)}% осталось`;
  }
  if (typeof window.used_percent === "number") {
    return `${new Intl.NumberFormat("ru-RU", { maximumFractionDigits: 1 }).format(Math.max(0, 100 - window.used_percent))}% осталось`;
  }
  return "Данные не получены";
}

export async function refreshAccount(
  transport: AccountsTransport,
  accountId: string | null,
): Promise<void> {
  await transport({ action: "refresh", account_id: accountId });
}

export async function greetAccount(transport: AccountsTransport, accountId: string): Promise<string> {
  const result = await transport({ action: "greet", account_id: accountId }) as { response?: unknown };
  return typeof result?.response === "string" && result.response.trim()
    ? result.response
    : "Сообщение отправлено. Обновляем лимиты";
}

export async function getAccountModels(transport: AccountsTransport, accountId: string): Promise<ModelOption[]> {
  const result = await transport({ action: "model_options", account_id: accountId }) as { models?: unknown };
  return Array.isArray(result?.models) ? result.models as ModelOption[] : [];
}

export async function chooseAccountModel(transport: AccountsTransport, accountId: string, model: string): Promise<void> {
  await transport({ action: "set_model", account_id: accountId, model });
}
