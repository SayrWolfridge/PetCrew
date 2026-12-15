import type { CodexPressureResult } from "./hub";
import { requestTraceGuidance } from "./codex-request-guidance";

export const CODEX_RESTART_WARNING =
  "Аварийно восстановить Codex? PetCrew сначала сохранит снимок процессов и попробует завершить только доказанно зависший дочерний процесс. Если такой процесс не найден, он принудительно завершит весь Codex и откроет снова. Все текущие ходы могут прерваться; незавершённую работу и транскрипты может потребоваться восстановить.";

export async function requestCodexRestart(
  confirm: (message: string) => boolean,
  restart: () => Promise<unknown>,
  onStart: () => void,
): Promise<"cancelled" | "restarted"> {
  if (!confirm(CODEX_RESTART_WARNING)) return "cancelled";
  onStart();
  await restart();
  return "restarted";
}

export interface CodexPressureGuidance {
  message: string;
  suspectedThreadId: string | null;
}

export function codexPressureGuidance(result: CodexPressureResult): CodexPressureGuidance {
  const signalLabels: Record<string, string> = {
    request_pressure: "частые запросы",
    appserver_timeout: "таймаут App Server",
    model_list_child_exit_timeout: "таймаут списка моделей",
    model_list_refresh_timeout: "таймаут обновления списка моделей",
    codex_api_dns_failure: "не разрешается адрес сервиса Codex",
    codex_api_access_denied: "сервис Codex отклонил доступ",
    codex_api_connection_lost: "соединение с сервисом Codex оборвалось",
    codex_api_connection_failure: "ошибка соединения с сервисом Codex",
    codex_api_attestation_timeout: "таймаут проверки доступа к Codex",
    queue_admission_rejected: "отказ очереди",
    turn_input_integrity_error: "повреждённый ход задачи",
  };
  const sourceLabels: Record<string, string> = {
    available: "доступна",
    missing: "данные отсутствуют",
    unreadable: "ошибка чтения",
    oversized: "превышен предел чтения",
    partial: "доступна частично",
    generation_unknown: "поколение процесса неизвестно",
  };
  const date = (value: string | null | undefined) => {
    const parsed = value ? new Date(value) : null;
    return parsed && Number.isFinite(parsed.getTime()) ? parsed.toISOString() : "дата неизвестна";
  };
  const diagnostic = result.diagnostic_evidence;
  const requestTrace = requestTraceGuidance(result.rpc_request_evidence, result.app_server_pid, result.inspected_at ?? "");
  const rpc = result.rpc_response_evidence;
  const responseMethods = ["model/list", "account/read", "config/read", "thread/list", "thread/read"];
  const failure = diagnostic?.last_failure;
  const signals = result.recent_signals.length > 0
    ? ` За последние 10 минут: ${result.recent_signals.map((signal) => signalLabels[signal] ?? "технический сигнал").join(", ")}.`
    : " Сигналов в выборке за последние 10 минут: 0.";
  const diagnosticText = ` Диагностика: ${sourceLabels[diagnostic?.status ?? ""] ?? "доступность неизвестна"}.`
    + (diagnostic?.latest_event_at ? ` Последнее событие: ${date(diagnostic.latest_event_at)}.` : "")
    + (failure ? ` Последняя зафиксированная ошибка: ${signalLabels[failure.code] ?? "технический сбой"}, ${date(failure.occurred_at)}.` : "");
  const rpcText = rpc && ["recent_response", "stale_response"].includes(rpc.status)
    && rpc.last_response_at && rpc.last_method && responseMethods.includes(rpc.last_method)
    ? ` Последний подтверждённый ответ сервера: ${rpc.last_method}, ${date(rpc.last_response_at)}`
      + `, давность ${rpc.age_seconds ?? "неизвестна"} с${rpc.status === "stale_response" ? "; ответ старше 120 с" : "; ответ в пределах 120 с"}.`
    : " Свежих данных об ответе сервера нет.";
  const summary = (requestTrace.hasIssue ? requestTrace.text.trimStart() + " " : "") + `Desktop PID: ${result.desktop_pid}; App Server PID: ${result.app_server_pid}. `
    + `Время проверки: ${result.inspected_at ? date(result.inspected_at) : "неизвестно"}. `
    + `App Server: ${result.direct_child_count} прямых дочерних процессов, `
    + `${result.runtime_cohort_count} комплектов инструментов, `
    + `${result.descendant_count} потомков всего. `
    + `Tool-серверов: ${result.tool_app_server_count}, `
    + `доказанных сирот: ${result.orphan_tool_app_server_count}.${signals}${diagnosticText}${rpcText}`
    + ` Источник ответов: ${sourceLabels[rpc?.source_status ?? ""] ?? "доступность неизвестна"}.` + (requestTrace.hasIssue ? "" : requestTrace.text);
  const manualRecovery = "Если Codex перестал отвечать, используйте «Аварийно восстановить Codex» для снимка и восстановления интерфейса.";
  const suspectedThreadId = result.suspected_thread_ids[0] ?? null;
  if (requestTrace.action === "check_tunnel") return { suspectedThreadId: null,
    message: `${summary} Проверьте соединение с сервисом Codex: смените туннель и повторите проверку нагрузки.` };
  if (requestTrace.action === "check_sign_in") return { suspectedThreadId: null,
    message: `${summary} Проверьте вход в аккаунт Codex и доступ к сервису, затем повторите проверку нагрузки.` };
  const observedSignals = [...result.recent_signals, ...(failure ? [failure.code] : [])];
  const externalConnectionFailure = observedSignals.some((signal) => [
    "codex_api_dns_failure",
    "codex_api_access_denied",
    "codex_api_connection_lost",
    "codex_api_connection_failure",
  ].includes(signal));
  if (externalConnectionFailure) {
    return {
      suspectedThreadId: null,
      message: `${summary} Зафиксирован сбой соединения или доступа к сервису Codex. `
        + `Доступ к внешнему сервису проверяется отдельно. ${manualRecovery}`,
    };
  }
  if (observedSignals.some((signal) => [
    "model_list_refresh_timeout",
    "codex_api_attestation_timeout",
  ].includes(signal))) {
    return {
      suspectedThreadId: null,
      message: `${summary} Зафиксирован таймаут списка моделей или проверки доступа. ${manualRecovery}`,
    };
  }
  if (suspectedThreadId) {
    return {
      suspectedThreadId,
      message: `${summary} Обнаружена повторяющаяся ошибка задачи ${suspectedThreadId}. `
        + `Откройте её и остановите текущий ход. ${manualRecovery}`,
    };
  }
  if (result.orphan_tool_app_server_count > 0) {
    return {
      suspectedThreadId: null,
      message: `${summary} Найдены доказанные сироты; можно использовать «Убрать сироты». ${manualRecovery}`,
    };
  }
  const hardFailure = observedSignals.some((signal) => [
    "appserver_timeout",
    "model_list_child_exit_timeout",
    "queue_admission_rejected",
  ].includes(signal));
  if (hardFailure) {
    return {
      suspectedThreadId: null,
      message: `${summary} Зафиксирован сбой App Server или очереди. ${manualRecovery}`,
    };
  }
  if (result.recent_signals.includes("request_pressure")) {
    return {
      suspectedThreadId: null,
      message: `${summary} Зафиксированы частые запросы. При рабочем интерфейсе продолжайте работу. ${manualRecovery}`,
    };
  }
  return {
    suspectedThreadId: null,
    message: `${summary} ${manualRecovery}`,
  };
}
