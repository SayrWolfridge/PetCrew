import { invoke, isTauri } from "@tauri-apps/api/core";
import { useEffect, useState } from "react";
import { openCodexThread } from "./hub";
import "./background-checks.css";

type BackgroundCheck = {
  check_id: string;
  title: string;
  schedule: string;
  target_thread_id: string;
  state: "active" | "inactive" | "stopping";
};

const labels: Record<BackgroundCheck["state"], string> = {
  active: "Активна",
  inactive: "Неактивна",
  stopping: "Останавливается",
};

export function BackgroundChecksPanel({ visible }: { visible: boolean }) {
  const [checks, setChecks] = useState<BackgroundCheck[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [pending, setPending] = useState<string | null>(null);

  useEffect(() => {
    if (!visible || pending) return;
    let mounted = true;
    async function refresh() {
      try {
        const result = isTauri() ? await invoke<BackgroundCheck[]>("list_background_checks") : [];
        if (mounted) setChecks(result);
      } catch {
        if (mounted) setError("Не удалось прочитать фоновые проверки.");
      }
    }
    void refresh();
    const timer = window.setInterval(() => void refresh(), 3000);
    return () => {
      mounted = false;
      window.clearInterval(timer);
    };
  }, [visible, pending]);

  async function setEnabled(check: BackgroundCheck, enabled: boolean) {
    setPending(check.check_id);
    setError(null);
    try {
      const command = enabled ? "enable_background_check" : "disable_background_check";
      setChecks(await invoke<BackgroundCheck[]>(command, { checkId: check.check_id }));
    } catch {
      setError(enabled ? "Не удалось включить проверку." : "Не удалось отключить проверку.");
    } finally {
      setPending(null);
    }
  }

  return (
    <section hidden={!visible} aria-label="Фоновые проверки" className="background-checks">
      {error && <p role="alert">{error}</p>}
      {!checks && !error && <p role="status">Загружаем проверки…</p>}
      {checks?.length === 0 && <p>Зарегистрированных проверок пока нет.</p>}
      {checks && checks.length > 0 && (
        <ul>
          {checks.map(check => (
            <li key={check.check_id}>
              <div>
                <h2>{check.title}</h2>
                <p>{check.schedule}</p>
              </div>
              <span className="background-checks__state" data-state={check.state} role="status">{labels[check.state]}</span>
              <div className="background-checks__actions">
                <button type="button" onClick={() => {
                  void openCodexThread(check.target_thread_id).catch(() => setError("Не удалось открыть чат Codex."));
                }}>Открыть чат</button>
                {check.state === "active" && (
                  <button type="button" disabled={pending !== null} onClick={() => void setEnabled(check, false)}>
                    {pending === check.check_id ? "Отключаем…" : "Отключить"}
                  </button>
                )}
                {check.state === "inactive" && (
                  <button type="button" disabled={pending !== null} onClick={() => void setEnabled(check, true)}>
                    {pending === check.check_id ? "Включаем…" : "Включить"}
                  </button>
                )}
              </div>
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}
