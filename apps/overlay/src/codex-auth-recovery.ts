import type { AuthRecoveryResult } from './hub';

export const AUTH_RECOVERY_WARNING =
  'Восстановить авторизацию Codex? Монитор сохранит снимок и завершит зависший App Server. Текущие ходы могут прерваться. Окно Codex, Bridge и Core останутся работать';

export async function requestAuthRecovery(
  confirm: (message: string) => boolean,
  recover: () => Promise<AuthRecoveryResult>,
  onStart: () => void,
): Promise<AuthRecoveryResult | null> {
  if (!confirm(AUTH_RECOVERY_WARNING)) return null;
  onStart();
  return recover();
}

export function formatAuthRecovery(result: AuthRecoveryResult): string {
  const outcomes: Record<AuthRecoveryResult['status'], string> = {
    healthy: 'Зависание авторизации сейчас не подтверждено. Рабочие процессы сохранены',
    evidence_incomplete: 'Для адресного восстановления нужны полные данные текущего App Server. Рабочие процессы сохранены',
    replacement_auth_confirmed: 'Новый App Server ответил на проверку авторизации. Окно Codex продолжает работать',
    replacement_awaiting_auth: 'Новый App Server запущен. Ожидается свежий ответ авторизации; повторите проверку нагрузки',
    replacement_missing: 'Выбранный App Server завершён. Ожидается его запуск со стороны Codex; окно Codex сохранено',
    awaiting_user_message: 'Отправьте «продолжай» один раз в нужном чате Codex. Если Codex перестанет отвечать, закройте и снова откройте приложение',
    desktop_identity_changed: 'Во время проверки изменился процесс окна Codex. Сверьте его состояние и повторите проверку нагрузки',
  };
  const message = outcomes[result.status] ?? 'Состояние восстановления требует проверки журнала диагностики';
  const identities = `Desktop PID: ${result.desktop_pid ?? '—'}; прежний App Server: ${result.previous_server_pid ?? '—'}`
    + (result.replacement_server_pid === null ? '' : `; новый App Server: ${result.replacement_server_pid}`);
  const snapshot = result.snapshot_path ? ` Снимок: ${result.snapshot_path}.` : '';
  const children = (result.remaining_tool_descendants ?? 0) > 0
    ? ` Сохранены дочерние процессы: ${result.remaining_tool_descendants}; их принадлежность проверяется отдельно.` : '';
  return `${message}. ${identities}.${snapshot}${children}`;
}

export function formatAuthRecoveryError(error: unknown): string {
  const value = String(error instanceof Error ? error.message : error);
  if (/timed out/.test(value)) return 'Проверка процессов Windows превысила отведённое время. Сверьте этап в журнале диагностики и повторите проверку нагрузки';
  if (/already|lock unavailable|Another Codex recovery action is active/.test(value)) return 'Восстановление авторизации уже выполняется. Дождитесь результата текущей операции';
  if (/identity|birth|path/.test(value)) return 'Изменилась или недоступна точная принадлежность процесса Codex. Повторите проверку нагрузки; подробности — в журнале диагностики';
  return 'Восстановление авторизации остановлено на проверке безопасности. Откройте журнал диагностики, чтобы уточнить этап';
}
