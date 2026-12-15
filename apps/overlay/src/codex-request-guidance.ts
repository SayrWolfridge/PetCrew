export interface RequestTraceProjection {
  status: string;
  gap: boolean;
  pending: Array<{
    method: string; request_key: string; received_at: string; age_seconds: number;
    handling_pid: number | null; connection_id: number | null; process_key: string | null; wait_owner_status: string;
  }>;
  recent_failures: Array<{ method?: string | null; request_key?: string | null; occurred_at: string; code: string }>;
  network: Array<{
    code: string; service: string; hostname?: string | null; occurred_at: string;
    request_key?: string | null; association: string; action: string;
  }>;
}

const methods = new Set(["getAuthStatus", "plugin/list", "plugin/installed", "model/list", "account/read",
  "config/read", "configRequirements/read", "thread/list", "thread/read", "thread/turns/list",
  "thread/items/list", "thread/resume", "mcpServerStatus/list"]);
const hosts = new Set(["chatgpt.com", "api.openai.com", "auth.openai.com", "ab.chatgpt.com"]);
const codes: Record<string, string> = {
  dns_failure: "ошибка DNS", connection_failure: "ошибка соединения", connection_reset: "обрыв соединения",
  proxy_failure: "ошибка прокси", account_transport_failure: "ошибка соединения с аккаунтом",
  access_denied: "отказ доступа", unauthorized: "требуется вход", request_timeout: "таймаут запроса",
};
const fresh = (value: string, inspectedAt: string) => {
  const age = (Date.parse(inspectedAt) - Date.parse(value)) / 1000;
  return Number.isFinite(age) && age >= 0 && age <= 600;
};

export function requestTraceGuidance(trace: RequestTraceProjection | undefined, appServerPid: number, inspectedAt: string) {
  if (!trace) return { text: "", action: null, hasIssue: false };
  const source = ["available", "partial", "missing", "unreadable", "generation_unknown"].includes(trace.status)
    ? trace.status : "unreadable";
  const sourceText = source === "available" && !trace.gap ? "доступна" : source === "missing"
    ? "данные отсутствуют" : source === "generation_unknown" ? "ожидает подтверждения поколения процесса" : "доступна частично";
  const pending = (trace.pending ?? []).filter(row => methods.has(row.method)
    && /^[a-f0-9]{64}$/.test(row.request_key) && row.handling_pid === appServerPid
    && row.connection_id !== null && Number.isInteger(row.connection_id) && row.connection_id >= 0
    && Number.isFinite(row.age_seconds) && row.age_seconds >= 30
    && Number.isFinite(Date.parse(row.received_at)) && Date.parse(row.received_at) <= Date.parse(inspectedAt)
    && Math.abs((Date.parse(inspectedAt) - Date.parse(row.received_at)) / 1000 - row.age_seconds) <= 2).slice(0, 3);
  const waits = pending.map(row => `${row.method}, ID ${row.request_key.slice(0, 12)}, ожидание ${Math.floor(row.age_seconds)} с, `
    + `запрос принял PID ${row.handling_pid}, соединение ${row.connection_id}; владелец блокировки пока неизвестен.`);
  const failures = (trace.recent_failures ?? []).filter(row => row.method && methods.has(row.method)
    && fresh(row.occurred_at, inspectedAt)).slice(0, 3);
  const network = (trace.network ?? []).filter(row => Object.hasOwn(codes, row.code)
    && fresh(row.occurred_at, inspectedAt))
    .sort((a, b) => Date.parse(b.occurred_at) - Date.parse(a.occurred_at)).slice(0, 3);
  const netText = network.map(row => `${codes[row.code]}${row.hostname && hosts.has(row.hostname) ? ` (${row.hostname})` : ""}; `
    + `${row.association === "explicit_request" && row.request_key && /^[a-f0-9]{64}$/.test(row.request_key)
      ? `связано с запросом ${row.request_key.slice(0, 12)}` : "отдельное событие в текущем временном окне"}.`).join(" ");
  const actionable = network.find(row => row.code !== "request_timeout");
  const action = actionable && ["dns_failure", "connection_failure", "connection_reset", "proxy_failure", "account_transport_failure"].includes(actionable.code)
    ? "check_tunnel" : actionable && ["access_denied", "unauthorized"].includes(actionable.code) ? "check_sign_in" : null;
  return {
    text: ` Диагностика запросов: ${sourceText}.` + (waits.length ? ` Длительные запросы: ${waits.join(" ")}` : "")
      + (failures.length ? ` Ошибки операций: ${failures.map(row => row.method).join(", ")}.` : "")
      + (netText ? ` Сеть и доступ: ${netText}` : ""),
    action,
    hasIssue: waits.length > 0 || failures.length > 0 || network.length > 0,
  };
}
