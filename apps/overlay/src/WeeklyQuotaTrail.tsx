import { useEffect, useId, useMemo, useRef, useState } from "react";
import type { FormEvent } from "react";
import { friendlyAccountError, type AccountRow } from "./accounts";
import {
  clearManualGuide,
  durationUntil,
  ingestProviderWeeks,
  moscowDate,
  moscowHour,
  moscowInput,
  moscowStamp,
  moscowTomorrowAtThree,
  normalizeProviderWeek,
  preferWeeklyEntry,
  quotaAmount,
  readTrailStorage,
  removeManualPoint,
  resetTimeline,
  saveManualPoint,
  sustainableHourlyPace,
  todayChart,
  validateManualPoint,
  weeklyEntries,
  writeTrailStorage,
} from "./weekly-quota-trail";
import type { ManualDraft, StorageError, WeeklyEntry } from "./weekly-quota-trail";
import "./weekly-quota-trail.css";

type Props = {
  accounts: AccountRow[];
  now?: number;
  storageKey?: string;
  preview?: boolean;
};

function accountName(entry: WeeklyEntry): string {
  return entry.provider.account.label || entry.provider.account.account;
}

function reserveLabel(entry: WeeklyEntry): string {
  if (entry.value !== null && entry.unit) return quotaAmount(entry.value, entry.unit);
  return "Остаток неизвестен";
}

function resetLabel(entry: WeeklyEntry): string {
  if (entry.resetAt === null) return "Время сброса неизвестно";
  return `${entry.approximate ? "≈ " : ""}${moscowStamp(entry.resetAt)}`;
}

const storageMessages: Record<StorageError, string> = {
  read: "Локальная история недоступна. Новые точки останутся в этом окне до его закрытия.",
  invalid: "Сохранённая история повреждена. Новые точки доступны в этом окне до его закрытия.",
  write: "Не удалось сохранить историю на этом компьютере. Новые точки пока доступны в этом окне.",
};

function RoadRow({ entry, now, resetPosition, selected, onSelect, detailId }: {
  entry: WeeklyEntry;
  now: number;
  resetPosition: number | null;
  selected: boolean;
  onSelect: () => void;
  detailId: string;
}) {
  const error = friendlyAccountError(entry.provider.account.error_code);
  const hasAmount = entry.value !== null;
  return (
    <li className="weekly-trail__road-row" data-account-id={entry.provider.account.id} data-selected={selected}>
      <div className="weekly-trail__road-main">
        <button type="button" className="weekly-trail__account" aria-pressed={selected} aria-controls={detailId} onClick={onSelect}>
          <span>{accountName(entry)}</span>
          <svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true"><path d="m6 4 4 4-4 4" /></svg>
        </button>
        <strong className={hasAmount ? "weekly-trail__amount" : "weekly-trail__unknown"}>{reserveLabel(entry)}</strong>
        {entry.readingSource === "manual" && <span className="weekly-trail__manual-label">Ручной остаток</span>}
      </div>
      <div className="weekly-trail__road-reset">
        {entry.resetAt !== null ? <>
          <time dateTime={new Date(entry.resetAt).toISOString()}>Сброс {resetLabel(entry)}</time>
          <span className={entry.resetAt <= now ? "weekly-trail__warning" : undefined}>
            {durationUntil(entry.resetAt, now)}{entry.resetSource === "manual" ? " · вручную" : ""}
          </span>
        </> : <span>{resetLabel(entry)}</span>}
      </div>
      {(entry.observedAt !== null || error || entry.provider.hasWindow) && <div className="weekly-trail__status">
        {entry.observedAt !== null
          ? <time dateTime={new Date(entry.observedAt).toISOString()}>
            {entry.readingSource === "manual" ? "Запись " : "Данные на "}{moscowStamp(entry.observedAt)}
          </time>
          : <span>Время проверки неизвестно</span>}
        {entry.stale && <span className="weekly-trail__warning">Данные источника старше 10 мин</span>}
        {error && <span className="weekly-trail__warning">{error}</span>}
      </div>}
      {resetPosition !== null && <div className="weekly-trail__reset-rail" aria-hidden="true">
        <span className="weekly-trail__reset-marker" data-approximate={entry.approximate}
          style={{ left: `${resetPosition}%` }} />
      </div>}
    </li>
  );
}

function QuotaChart({ entry, now }: { entry: WeeklyEntry; now: number }) {
  const id = useId();
  const chart = todayChart(entry, now);
  const unit = entry.unit ?? "%";
  const paceUnit = unit === "%" ? "п. п." : unit;
  const pace = sustainableHourlyPace(entry.value, entry.resetAt, now);
  const { points, first, last, start, end, guideValue, guideEnd, scale, change } = chart;
  const x = (time: number) => 1000 * (time - start) / (end - start);
  const y = (value: number) => 140 * (1 - value / scale);
  const middle = Math.floor((start + end) / 120_000) * 60_000;
  const changeText = change === null || !first ? null : change === 0
    ? `Остаток с ${moscowHour(first.observedAt)} не изменился`
    : `С ${moscowHour(first.observedAt)} остаток ${change > 0 ? "уменьшился" : "увеличился"} на ${quotaAmount(Math.abs(change), paceUnit)}`;
  const facts = first && last
    ? `Первая отметка ${moscowHour(first.observedAt)}, ${quotaAmount(first.value, unit)}.${
        points.length > 1 ? ` Последняя ${moscowHour(last.observedAt)}, ${quotaAmount(last.value, unit)}.` : ""
      }`
    : "За сегодня в текущем цикле нет отметок.";
  const guideText = "Пунктир показывает равномерный расход от первой отметки до нуля к сбросу.";

  return (
    <div className="weekly-trail__chart-content">
      <p className="weekly-trail__pace">
        {pace === null ? "Темп до сброса пока не рассчитан" : `Равномерный темп до сброса · ${quotaAmount(pace, paceUnit)}/ч`}
      </p>
      {!first ? <p className="weekly-trail__empty">{entry.manualAvailable
        ? "За сегодня в текущем цикле пока нет отметок."
        : "График появится, когда будут данные недельного окна."}</p> : <figure className="weekly-trail__figure">
        <div className="weekly-trail__graph">
          <div className="weekly-trail__y-labels" aria-hidden="true"><span>{quotaAmount(scale, unit)}</span><span>0</span></div>
          <div className="weekly-trail__canvas">
            <svg viewBox="0 0 1000 140" preserveAspectRatio="none" role="img" aria-labelledby={`${id}-title ${id}-desc`}>
              <title id={`${id}-title`}>Недельный остаток сегодня · {accountName(entry)} · {moscowDate(now)} МСК</title>
              <desc id={`${id}-desc`}>{facts}{changeText ? ` ${changeText}.` : ""}{guideValue !== null ? ` ${guideText} Это ориентир темпа.` : ""}</desc>
              <path className="weekly-trail__grid" d="M0 0H1000M0 70H1000M0 140H1000M0 0V140M500 0V140M1000 0V140" />
              {guideValue !== null && guideEnd !== null && <path
                className="weekly-trail__guide-line"
                d={`M${x(first.observedAt)} ${y(first.value)}L${x(guideEnd)} ${y(guideValue)}`}
              />}
              {points.length > 1 && <polyline
                className="weekly-trail__fact-line"
                points={points.map((point) => `${x(point.observedAt)},${y(point.value)}`).join(" ")}
              />}
            </svg>
            {points.map((point) => <span
              key={`${point.source}-${point.observedAt}`}
              aria-hidden="true"
              className="weekly-trail__point"
              data-source={point.source}
              title={`${moscowHour(point.observedAt)} МСК · ${quotaAmount(point.value, unit)}${point.source === "manual" ? " · ручная точка" : ""}`}
              style={{ left: `${x(point.observedAt) / 10}%`, top: `${y(point.value) / 1.4}%` }}
            />)}
          </div>
          <div className="weekly-trail__hours" aria-hidden="true">
            <span>{moscowHour(start)}</span><span>{moscowHour(middle)}</span><span>{moscowHour(end)}</span>
          </div>
        </div>
        <figcaption className="weekly-trail__caption">
          <span>{moscowDate(now)} · время МСК</span>
          <span className="weekly-trail__legend">
            <span><i className="weekly-trail__legend-fact" /> Наблюдения</span>
            {points.some((point) => point.source === "manual") && <span><i className="weekly-trail__legend-manual" /> Ручная точка</span>}
            {guideValue !== null && <span><i className="weekly-trail__legend-guide" /> Ровный расход до сброса</span>}
          </span>
          <span>{changeText ?? "Изменение за сегодня появится после второй отметки."}</span>
          {guideValue !== null && <span>Пунктир — ориентир темпа до сброса.</span>}
        </figcaption>
      </figure>}
    </div>
  );
}

function initialDraft(entry: WeeklyEntry, now: number): ManualDraft {
  return {
    observed: moscowInput(now),
    remaining: entry.value === null ? "" : String(entry.value),
    reset: entry.resetAt === null || entry.resetAt <= now ? "" : moscowInput(entry.resetAt),
    approximate: entry.approximate,
  };
}

function WeeklyQuotaTrailState({ accounts, now: fixedNow, storageKey }: Required<Pick<Props, "storageKey">> & Pick<Props, "accounts" | "now">) {
  const [clock, setClock] = useState(Date.now);
  const now = fixedNow ?? clock;
  const [initial] = useState(() => readTrailStorage(() => window.localStorage, storageKey, now));
  const [history, setHistory] = useState(initial.history);
  const [storageError, setStorageError] = useState(initial.error);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [draft, setDraft] = useState<ManualDraft | null>(null);
  const [draftOpenedAt, setDraftOpenedAt] = useState(now);
  const [formError, setFormError] = useState<string | null>(null);
  const [message, setMessage] = useState("");
  const lastWritten = useRef(initial.needsWrite ? null : initial.history);
  const headingId = useId();
  const detailId = useId();
  const formId = useId();
  const formAccount = useRef<HTMLSelectElement>(null);
  const formToggle = useRef<HTMLButtonElement>(null);
  const providers = useMemo(() => accounts.map(normalizeProviderWeek), [accounts]);
  const entries = useMemo(() => weeklyEntries(providers, history, now), [providers, history, now]);
  const selected = entries.find((entry) => entry.provider.account.id === selectedId) ?? preferWeeklyEntry(entries, now);

  useEffect(() => {
    if (fixedNow !== undefined) return;
    const timer = window.setInterval(() => setClock(Date.now()), 30_000);
    return () => window.clearInterval(timer);
  }, [fixedNow]);

  useEffect(() => {
    if (fixedNow === undefined) setClock(Date.now());
  }, [providers, fixedNow]);

  useEffect(() => {
    const readingTime = fixedNow ?? Date.now();
    setHistory((previous) => ingestProviderWeeks(previous, providers, readingTime));
  }, [providers, now, fixedNow]);

  useEffect(() => {
    if (initial.error || history === lastWritten.current) return;
    const error = writeTrailStorage(() => window.localStorage, storageKey, history);
    if (!error) lastWritten.current = history;
    setStorageError(error);
  }, [history, initial.error, storageKey]);

  useEffect(() => {
    if (draft && !formError && !formAccount.current?.contains(document.activeElement) &&
      document.activeElement === formToggle.current) formAccount.current?.focus();
  }, [draft, formError]);

  function chooseEntry(entry: WeeklyEntry) {
    setSelectedId(entry.provider.account.id);
    setMessage("");
    if (draft) {
      if (entry.manualAvailable) {
        setDraft({ ...initialDraft(entry, draftOpenedAt), observed: draft.observed });
      } else {
        setDraft(null);
      }
      setFormError(null);
    }
  }

  function saveCheckpoint(event: FormEvent) {
    event.preventDefault();
    if (!draft || !selected) return;
    const result = validateManualPoint(selected, draft, fixedNow ?? Date.now(), draftOpenedAt);
    if (!result.ok) {
      setFormError(result.message);
      return;
    }
    setHistory((previous) => saveManualPoint(previous, result, fixedNow ?? Date.now()));
    setSelectedId(selected.provider.account.id);
    setClock(fixedNow ?? Date.now());
    setDraft(null);
    setFormError(null);
    setMessage(`Точка добавлена · ${accountName(selected)} · ${moscowStamp(result.point.observedAt)}`);
    formToggle.current?.focus();
  }

  if (!selected) return <section className="weekly-trail" aria-labelledby={headingId}>
    <h3 id={headingId}>Недельные квоты</h3>
    {storageError && <p className="weekly-trail__warning" role="alert">{storageMessages[storageError]}</p>}
    <p className="weekly-trail__empty">Недельных окон пока нет.</p>
  </section>;

  const timeline = resetTimeline(entries.map((entry) => entry.resetAt), now);
  const hasFutureReset = entries.some((entry) => timeline.position(entry.resetAt) !== null);
  return (
    <section className="weekly-trail" aria-labelledby={headingId}>
      <h3 id={headingId}>Недельные квоты</h3>
      {storageError && <p className="weekly-trail__warning" role="alert">{storageMessages[storageError]}</p>}
      <div className="weekly-trail__roadmap">
        {hasFutureReset && <div className="weekly-trail__reset-axis">
          <span>Сейчас → сбросы · МСК</span>
          <time dateTime={new Date(timeline.end).toISOString()}>до {moscowDate(timeline.end)}, {moscowHour(timeline.end)}</time>
        </div>}
        <ul className="weekly-trail__road" aria-label="Остатки и сбросы по аккаунтам">
          {entries.map((entry) => <RoadRow
            key={entry.provider.account.id}
            entry={entry}
            now={now}
            resetPosition={timeline.position(entry.resetAt)}
            selected={entry === selected}
            onSelect={() => chooseEntry(entry)}
            detailId={detailId}
          />)}
        </ul>
      </div>
      <section id={detailId} className="weekly-trail__details" aria-label={`Расход сегодня · ${accountName(selected)}`}>
        <div className="weekly-trail__detail-heading">
          <h4>Сегодня · {accountName(selected)}</h4>
          {selected.manualAvailable && <button
            ref={formToggle}
            className="accounts-button"
            type="button"
            aria-expanded={draft !== null}
            aria-controls={formId}
            onClick={() => {
              const opened = fixedNow ?? Date.now();
              setDraftOpenedAt(opened);
              setSelectedId(selected.provider.account.id);
              setDraft(draft ? null : initialDraft(selected, opened));
              setFormError(null);
              setMessage("");
            }}
          >{draft ? "Свернуть форму" : "Добавить точку"}</button>}
        </div>
        {message && <p className="weekly-trail__confirmation" role="status">{message}</p>}
        <form id={formId} className="weekly-trail__form" onSubmit={saveCheckpoint} hidden={!draft} noValidate>
          {draft && <>
            <label>
              Аккаунт
              <select ref={formAccount} value={selected.provider.account.id}
                onChange={(event) => {
                  const entry = entries.find((item) => item.provider.account.id === event.target.value);
                  if (entry) chooseEntry(entry);
                }}>
                {entries.filter((entry) => entry.manualAvailable).map((entry) => <option
                  key={entry.provider.account.id} value={entry.provider.account.id}
                >{accountName(entry)}</option>)}
              </select>
            </label>
            <label>
              Наблюдение · МСК
              <input type="datetime-local" value={draft.observed}
                onChange={(event) => setDraft({ ...draft, observed: event.target.value })} required />
            </label>
            <label>
              Остаток · {selected.unit}
              <input type="text" inputMode="decimal" value={draft.remaining}
                onChange={(event) => setDraft({ ...draft, remaining: event.target.value })} required />
            </label>
            <label>
              Сброс · МСК
              <input type="datetime-local" value={draft.reset}
                onChange={(event) => setDraft({ ...draft, reset: event.target.value })} required />
            </label>
            <div className="weekly-trail__form-actions">
              <button type="button" className="accounts-button"
                onClick={() => {
                  const time = fixedNow ?? Date.now();
                  setDraft({ ...draft, reset: moscowTomorrowAtThree(time), approximate: true });
                }}
              >Завтра в 03:00 МСК</button>
              <label className="weekly-trail__checkbox">
                <input type="checkbox" checked={draft.approximate}
                  onChange={(event) => setDraft({ ...draft, approximate: event.target.checked })} />
                Сброс примерно
              </label>
            </div>
            {formError && <p className="weekly-trail__warning weekly-trail__form-wide" role="alert">{formError}</p>}
            <div className="weekly-trail__form-actions">
              <button type="submit" className="accounts-button accounts-button--primary">Сохранить точку</button>
              <button type="button" className="accounts-button" onClick={() => {
                setDraft(null);
                setFormError(null);
                formToggle.current?.focus();
              }}>Отмена</button>
            </div>
          </>}
        </form>
        <QuotaChart entry={selected} now={now} />
        {(selected.manualPoints.length > 0 || selected.guide) && <div className="weekly-trail__manual-tools">
          {selected.guide && <button type="button" className="accounts-button" onClick={() => {
            setHistory((previous) => clearManualGuide(previous, selected.provider.account.id));
            setMessage("Ручное время сброса снято.");
            formToggle.current?.focus();
          }}>Снять ручной сброс</button>}
          {selected.manualPoints.length > 0 && <details>
            <summary>Ручные точки · {selected.manualPoints.length}</summary>
            <ul className="weekly-trail__manual-list">
              {selected.manualPoints.slice().reverse().map((point) => <li key={point.observedAt}>
                <span>
                  {moscowStamp(point.observedAt)} · {quotaAmount(point.value, point.unit)}
                  {point.resetAt !== null && <small>Сброс {point.approximate ? "≈ " : ""}{moscowStamp(point.resetAt)}</small>}
                </span>
                <button type="button" className="accounts-button"
                  aria-label={`Убрать точку ${moscowStamp(point.observedAt)}`}
                  onClick={() => {
                    setHistory((previous) => removeManualPoint(previous, point.accountId, point.observedAt));
                    setMessage(`Точка ${moscowStamp(point.observedAt)} убрана.`);
                    formToggle.current?.focus();
                  }}>Убрать</button>
              </li>)}
            </ul>
          </details>}
        </div>}
      </section>
    </section>
  );
}

export default function WeeklyQuotaTrail({ accounts, now, storageKey, preview = false }: Props) {
  const key = storageKey ?? (preview ? "petcrew.weekly-quota-trail.preview.v1" : "petcrew.weekly-quota-trail.v1");
  return <WeeklyQuotaTrailState key={key} accounts={accounts} now={now} storageKey={key} />;
}
