import { invoke, isTauri } from "@tauri-apps/api/core";
import { useCallback, useEffect, useRef, useState } from "react";
import {
  AccountRow,
  AccountSubscription,
  AccountSnapshot,
  ModelOption,
  canLoadAccountModels,
  formatMoscowDate,
  formatRecordDate,
  chooseAccountModel,
  getAccountModels,
  greetAccount as requestGreeting,
  isAccountsPreview,
  friendlyAccountError,
  readAccountsSnapshot,
  remainingLabel,
  refreshAccount,
  requestAccounts,
} from "./accounts";
import "./accounts.css";
import WeeklyQuotaTrail from "./WeeklyQuotaTrail";

type AccountsPanelProps = { visible: boolean };
type Greeting = { text: string; accountId: string } | null;

function subscriptionEventLabel(kind?: string | null): string {
  if (kind === "renews") return "Продление";
  if (kind === "ends") return "Окончание срока";
  return "Дата уточняется";
}

function subscriptionStatusLabel(status?: string | null): string {
  if (status === "active") return "Активна";
  if (status === "expired") return "Срок истёк";
  return "Статус уточняется";
}

function subscriptionAmount(item: AccountSubscription): string | null {
  if (typeof item.amount !== "number") return null;
  return `${new Intl.NumberFormat("ru-RU", { maximumFractionDigits: 2 }).format(item.amount)}${item.currency ? ` ${item.currency}` : ""}${item.billing_period && item.billing_period !== "unknown" ? ` · ${item.billing_period === "month" ? "в месяц" : item.billing_period === "year" ? "в год" : "период уточняется"}` : ""}`;
}

export function subscriptionEventText(kind?: string | null, date?: string | null): string {
  const label = subscriptionEventLabel(kind);
  const formattedDate = formatRecordDate(date);
  return formattedDate === "Дата уточняется" ? label : `${label} · ${formattedDate}`;
}

export function windowDuration(minutes?: number | null): string | null {
  if (!minutes || minutes <= 0) return null;
  if (minutes % 1440 === 0) {
    const days = minutes / 1440;
    const lastTwo = days % 100;
    const unit = lastTwo >= 11 && lastTwo <= 14 ? "дней" : days % 10 === 1 ? "день" : days % 10 >= 2 && days % 10 <= 4 ? "дня" : "дней";
    return `${days} ${unit}`;
  }
  if (minutes % 60 === 0) {
    const hours = minutes / 60;
    const lastTwo = hours % 100;
    const unit = lastTwo >= 11 && lastTwo <= 14 ? "часов" : hours % 10 === 1 ? "час" : hours % 10 >= 2 && hours % 10 <= 4 ? "часа" : "часов";
    return `${hours} ${unit}`;
  }
  return `${minutes} мин`;
}

function serviceName(row: AccountRow): string {
  return row.service || row.source;
}

function friendlyCapabilityReason(reason?: string | null): string {
  const labels: Record<string, string> = {
    route_unverified: "Маршрут ответа ещё проверяется",
    model_unavailable: "Для аккаунта пока нет доступных моделей",
    credential_unavailable: "Подключение аккаунта пока недоступно",
    quota_source_unbound: "Лимит пока не связан с подтверждённым источником аккаунта",
    codex_model_selection_required: "Загрузите модели и выберите модель",
    unsupported: "Действие пока недоступно для этого аккаунта",
  };
  return reason ? labels[reason] ?? "Действие пока недоступно для этого аккаунта" : "Действие пока недоступно";
}

export default function AccountsPanel({ visible }: AccountsPanelProps) {
  const [snapshot, setSnapshot] = useState<AccountSnapshot | null>(null);
  const [loading, setLoading] = useState(false);
  const [sourceError, setSourceError] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const [models, setModels] = useState<Record<string, ModelOption[]>>({});
  const [modelsLoading, setModelsLoading] = useState<string | null>(null);
  const [greeting, setGreeting] = useState<Greeting>(null);
  const [greetingBusy, setGreetingBusy] = useState<string | null>(null);
  const [refreshBusy, setRefreshBusy] = useState<string | null>(null);
  const [loginOpened, setLoginOpened] = useState(false);
  const [xiaomiBusy, setXiaomiBusy] = useState(false);
  const [bindConfirmId, setBindConfirmId] = useState<string | null>(null);
  const snapshotBusy = useRef(false);
  const hasSnapshot = useRef(false);
  const loadedModels = useRef(new Set<string>());
  const preview = isAccountsPreview();

  const loadSnapshot = useCallback(async () => {
    if (snapshotBusy.current) return;
    snapshotBusy.current = true;
    setLoading((current) => current || !hasSnapshot.current);
    try {
      const next = await readAccountsSnapshot();
      hasSnapshot.current = true;
      setSnapshot(next);
      setSourceError(null);
    } catch (error) {
      setSourceError(error instanceof Error ? friendlyAccountError(error.message) ?? "Не удалось прочитать аккаунты" : "Не удалось прочитать аккаунты");
    } finally {
      snapshotBusy.current = false;
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    if (!visible) return;
    void loadSnapshot();
    const timer = window.setInterval(() => void loadSnapshot(), 5_000);
    return () => window.clearInterval(timer);
  }, [visible, loadSnapshot]);

  useEffect(() => {
    if (!visible || !snapshot) return;
    for (const account of snapshot.accounts) {
      if (!canLoadAccountModels(snapshot.capabilities?.[account.id])) continue;
      if (!snapshot.selected_models?.[account.id] || loadedModels.current.has(account.id)) continue;
      loadedModels.current.add(account.id);
      void loadModels(account.id);
    }
  }, [snapshot, visible]);

  const refreshAll = async () => {
    setRefreshBusy("all");
    setActionError(null);
    try {
      await refreshAccount(requestAccounts, null);
      await loadSnapshot();
    } catch (error) {
      setActionError(friendlyAccountError(error instanceof Error ? error.message : null) ?? "Не удалось запустить обновление всех аккаунтов");
    } finally {
      setRefreshBusy(null);
    }
  };

  const refreshOne = async (accountId: string) => {
    setRefreshBusy(accountId);
    setActionError(null);
    try {
      await refreshAccount(requestAccounts, accountId);
      await loadSnapshot();
    } catch (error) {
      setActionError(friendlyAccountError(error instanceof Error ? error.message : null) ?? "Не удалось обновить аккаунт");
    } finally {
      setRefreshBusy(null);
    }
  };

  const loadModels = async (accountId: string) => {
    loadedModels.current.add(accountId);
    setModelsLoading(accountId);
    setActionError(null);
    try {
      const available = await getAccountModels(requestAccounts, accountId);
      setModels((current) => ({ ...current, [accountId]: available }));
    } catch (error) {
      setActionError(friendlyAccountError(error instanceof Error ? error.message : null) ?? "Не удалось получить список моделей");
    } finally {
      setModelsLoading(null);
    }
  };

  const saveModel = async (accountId: string, model: string) => {
    setActionError(null);
    try {
      await chooseAccountModel(requestAccounts, accountId, model);
      setSnapshot((current) => current ? { ...current, selected_models: { ...current.selected_models, [accountId]: model } } : current);
      await loadSnapshot();
    } catch (error) {
      setActionError(friendlyAccountError(error instanceof Error ? error.message : null) ?? "Не удалось сохранить модель");
    }
  };

  const greet = async (accountId: string) => {
    setGreetingBusy(accountId);
    setGreeting(null);
    setActionError(null);
    try {
      const response = await requestGreeting(requestAccounts, accountId);
      await loadSnapshot();
      setGreeting({ accountId, text: response });
    } catch (error) {
      setActionError(friendlyAccountError(error instanceof Error ? error.message : null) ?? "Не удалось получить ответ модели");
    } finally {
      setGreetingBusy(null);
    }
  };

  const openXiaomiLogin = async () => {
    setXiaomiBusy(true);
    setActionError(null);
    try {
      if (!isTauri()) throw new Error("native_unavailable");
      await invoke("accounts_open_xiaomi_login");
      setLoginOpened(true);
    } catch (error) {
      setActionError(friendlyAccountError(error instanceof Error ? error.message : null) ?? "Не удалось открыть окно входа Xiaomi");
    } finally {
      setXiaomiBusy(false);
    }
  };

  const finishXiaomiLogin = async () => {
    setXiaomiBusy(true);
    setActionError(null);
    try {
      if (!isTauri()) throw new Error("native_unavailable");
      const result = await invoke<boolean | { connected: boolean }>("accounts_finish_xiaomi_login");
      setLoginOpened(false);
      const connected = result === true || (typeof result === "object" && result.connected === true);
      if (!connected) setActionError("Сервис не подтвердил подключение сессии Xiaomi");
      await loadSnapshot();
    } catch (error) {
      setActionError(friendlyAccountError(error instanceof Error ? error.message : null) ?? "Не удалось подключить сессию Xiaomi");
    } finally {
      setXiaomiBusy(false);
    }
  };

  const bindXiaomiKey = async (accountId: string) => {
    setActionError(null);
    try {
      await requestAccounts({ action: "bind_xiaomi_key", account_id: accountId });
      setBindConfirmId(null);
      await loadSnapshot();
    } catch (error) {
      setActionError(friendlyAccountError(error instanceof Error ? error.message : null) ?? "Не удалось связать аккаунт с ключом Xiaomi из OpenCode");
    }
  };

  return (
    <section className="accounts-panel" aria-label="Аккаунты и подписки" hidden={!visible}>
      <header className="accounts-panel__header">
        <div>
          <span className="eyebrow">источники и лимиты</span>
          <h2>Аккаунты</h2>
        </div>
        <button className="accounts-button accounts-button--primary" type="button" onClick={() => void refreshAll()} disabled={preview || !isTauri() || refreshBusy !== null || loading || Boolean(snapshot?.refreshing_accounts.length)} title={preview ? "В предпросмотре доступны только сохранённые данные" : undefined}>
          {refreshBusy === "all" ? "Обновляем…" : "Обновить все"}
        </button>
      </header>

      {preview ? <p className="accounts-notice accounts-notice--preview" role="status">Предпросмотр · сохранённый снимок</p> : !isTauri() ? <p className="accounts-notice" role="status">Данные аккаунтов появятся в запущенном Monitor</p> : null}
      {sourceError ? <p className="accounts-notice accounts-notice--error" role="status">{sourceError}</p> : null}
      {actionError ? <p className="accounts-notice accounts-notice--error" role="alert">{actionError}</p> : null}

      {snapshot?.accounts.length ? <WeeklyQuotaTrail accounts={snapshot.accounts} preview={preview} /> : null}

      <div className="accounts-xiaomi">
        <div><strong>Xiaomi MiMo</strong><span>Подключение сессии через отдельное окно входа</span></div>
        {!loginOpened ? (
          <button className="accounts-button" type="button" onClick={() => void openXiaomiLogin()} disabled={!isTauri() || xiaomiBusy}>{xiaomiBusy ? "Открываем…" : "Войти"}</button>
        ) : (
          <button className="accounts-button" type="button" onClick={() => void finishXiaomiLogin()} disabled={xiaomiBusy}>{xiaomiBusy ? "Подключаем…" : "Подключить сессию"}</button>
        )}
      </div>

      {loading && !snapshot ? <div className="accounts-empty" role="status">Читаем данные аккаунтов…</div> : null}
      {!loading && !snapshot?.accounts.length ? <div className="accounts-empty">Пока нет подключённых аккаунтов</div> : null}

      <div className="accounts-list" aria-live="polite">
        {snapshot?.accounts.map((account) => {
          const capability = snapshot.capabilities?.[account.id];
          const subscriptions = snapshot.subscriptions?.filter((item) => item.account_id === account.id) ?? [];
          const sharedAccountNames = (snapshot.source_sharing?.[account.source] ?? [])
            .filter((id) => id !== account.id)
            .map((id) => snapshot.accounts.find((other) => other.id === id)?.account)
            .filter((name): name is string => Boolean(name));
          const refreshing = snapshot.refreshing_accounts?.includes(account.id) || refreshBusy === account.id;
          const options = models[account.id] ?? [];
          const selectedModel = snapshot.selected_models?.[account.id] ?? "";
          const canGreet = capability?.greet === true && Boolean(selectedModel) && options.some((option) => option.id === selectedModel);
          return (
            <article className="account-card" key={account.id}>
              <div className="account-card__heading">
                <div className="account-card__identity">
                  <span className="account-card__service">{serviceName(account)}</span>
                  <strong>{account.label || account.account}</strong>
                  <span className="account-card__muted">{account.account}{account.plan ? ` · ${account.plan}` : ""}</span>
                </div>
                <button className="accounts-button accounts-button--small" type="button" onClick={() => void refreshOne(account.id)} disabled={preview || !isTauri() || refreshBusy !== null || refreshing || capability?.refresh === false} title={preview ? "В предпросмотре доступны только сохранённые данные" : capability?.refresh === false ? friendlyCapabilityReason(capability.reason) : undefined}>
                  {refreshing ? "Обновляем…" : "Обновить"}
                </button>
              </div>
              {friendlyAccountError(account.error_code) ? <p className="account-card__error" role="status">{friendlyAccountError(account.error_code)}</p> : null}
              <div className="account-windows">
                {account.windows.length ? account.windows.map((window, index) => (
                  <div className="account-window" key={`${window.label}-${index}`}>
                    <div className="account-window__top"><strong>{window.label}</strong><span>{remainingLabel(window)}</span></div>
                    <div className="account-window__meta">
                      {windowDuration(window.window_minutes) ? <span>Период · {windowDuration(window.window_minutes)}</span> : null}
                      <span>Сброс · {formatMoscowDate(window.resets_at)} МСК</span>
                    </div>
                    {typeof window.remaining_percent === "number" ? <div className="account-window__meter" role="img" aria-label={`${remainingLabel(window)} в окне ${window.label}`}><span style={{ width: `${Math.max(0, Math.min(100, window.remaining_percent))}%` }} /></div> : null}
                  </div>
                )) : <p className="account-card__muted">Лимиты пока не получены</p>}
              </div>
              <div className="account-card__details">
                {account.observed_at ? <span>Проверено · {formatMoscowDate(account.observed_at)} МСК</span> : null}
                {account.period_ends_at ? <span>Пакет до · {formatRecordDate(account.period_ends_at)}</span> : null}
                {account.plan ? <span>План · {account.plan}</span> : null}
                {sharedAccountNames.length ? <span>Общий источник · {sharedAccountNames.join(", ")}</span> : null}
              </div>
              {subscriptions.map((item) => <div className="account-subscription" key={item.id}>
                <div><strong>{item.service}{item.plan ? ` · ${item.plan}` : ""}</strong><span>{subscriptionStatusLabel(item.status)}</span></div>
                <p>{item.account}{item.users?.length ? ` · ${item.users.join(", ")}` : ""}</p>
                <p>{subscriptionEventText(item.event_kind, item.event_date)}{subscriptionAmount(item) ? ` · ${subscriptionAmount(item)}` : ""}</p>
              </div>)}
              <div className="account-card__actions">
                <button className="accounts-button accounts-button--small" type="button" onClick={() => void loadModels(account.id)} disabled={!canLoadAccountModels(capability) || modelsLoading === account.id || (!isTauri() && !preview)} title={!canLoadAccountModels(capability) ? friendlyCapabilityReason(capability?.reason) : undefined}>{modelsLoading === account.id ? "Загружаем модели…" : options.length ? "Обновить модели" : "Загрузить модели"}</button>
                {options.length || selectedModel ? (
                  <label className="account-model"><span>Модель</span><select aria-label={`Модель для ${serviceName(account)}`} value={selectedModel} disabled={preview || !canLoadAccountModels(capability)} onChange={(event) => void saveModel(account.id, event.currentTarget.value)}>
                    <option value="">Выберите модель</option>
                    {selectedModel && !options.some((option) => option.id === selectedModel) ? <option value={selectedModel}>{selectedModel} · сохранённая</option> : null}
                    {options.map((option) => <option key={option.id} value={option.id}>{option.label}</option>)}
                  </select></label>
                ) : <span className="account-card__muted">{canLoadAccountModels(capability) ? "Выберите модель" : friendlyCapabilityReason(capability?.reason)}</span>}
                <button className="accounts-button accounts-button--small accounts-button--greet" type="button" onClick={() => void greet(account.id)} disabled={preview || !isTauri() || !canGreet || greetingBusy !== null} title={preview ? "В предпросмотре нет запросов к модели" : !capability?.greet ? friendlyCapabilityReason(capability?.reason) : !selectedModel ? "Сначала выберите модель" : undefined}>
                  {greetingBusy === account.id ? "Ждём ответ…" : "Как дела?"}
                </button>
              </div>
              {capability?.greet !== true ? <p className="account-card__muted account-card__capability">{friendlyCapabilityReason(capability?.reason)}</p> : null}
              {capability?.bind_xiaomi_key ? <div className="account-key-link">
                {bindConfirmId === account.id ? <>
                  <p>Подтвердите: этот аккаунт использует уже подключённый в OpenCode ключ Xiaomi.</p>
                  <button className="accounts-button accounts-button--small" type="button" disabled={preview || !isTauri()} onClick={() => void bindXiaomiKey(account.id)}>Подтвердить связь</button>
                  <button className="accounts-button accounts-button--small" type="button" onClick={() => setBindConfirmId(null)}>Отмена</button>
                </> : <button className="accounts-button accounts-button--small" type="button" onClick={() => setBindConfirmId(account.id)}>Связать с ключом OpenCode</button>}
              </div> : null}
              {greeting?.accountId === account.id ? <div className="account-reply"><strong>Ответ модели</strong><p>{greeting.text}</p></div> : null}
            </article>
          );
        })}
      </div>
      {snapshot?.subscriptions?.some((item) => !item.account_id || !snapshot.accounts.some((account) => account.id === item.account_id)) ? <section className="subscriptions-list" aria-label="Подписки">
        <div className="subscriptions-list__header"><h3>Подписки</h3><span>реестр</span></div>
        {snapshot.subscriptions.filter((item) => !item.account_id || !snapshot.accounts.some((account) => account.id === item.account_id)).map((item) => <article className="account-subscription" key={item.id}>
          <div><strong>{item.service}{item.plan ? ` · ${item.plan}` : ""}</strong><span>{subscriptionStatusLabel(item.status)}</span></div>
          <p>{item.account}{item.users?.length ? ` · ${item.users.join(", ")}` : ""}</p>
          <p>{subscriptionEventText(item.event_kind, item.event_date)}{subscriptionAmount(item) ? ` · ${subscriptionAmount(item)}` : ""}</p>
        </article>)}
      </section> : null}
      {snapshot?.attempted_at ? <p className="accounts-footer">Обновление источников · {formatMoscowDate(snapshot.attempted_at)} · интервал чтения {Math.round(snapshot.refresh_seconds / 60)} мин</p> : null}
    </section>
  );
}
