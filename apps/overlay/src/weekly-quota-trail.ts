import type { AccountRow, QuotaWindow } from "./accounts";

const HOUR = 60 * 60 * 1000;
const DAY = 24 * HOUR;
const MOSCOW_OFFSET = 3 * HOUR;
const RESET_TOLERANCE = 10 * 60 * 1000;
const MAX_HISTORY_AGE = 14 * DAY;
const MAX_AUTO_POINTS = 4096;
const MAX_MANUAL_POINTS = 150;
const MAX_SAVED_BYTES = 2_000_000;
const WEEKLY_LABEL = /^(?:неделя|недельн(?:ое окно|ый лимит|ая квота)|7[\s-]*(?:дней|days?)|weekly(?:\s+(?:limit|quota|window))?|week)(?:\s*\(7\s*(?:дней|days)\))?$/iu;
const IDENTITY_ERROR = /^(?:account_changed|account_identity_stale|identitychanged|identity_changed|quota_source_unbound)$/;

export type QuotaPoint = {
  accountId: string;
  observedAt: number;
  resetAt: number | null;
  cycleResetAt: number | null;
  value: number;
  unit: string;
  source: "auto" | "manual";
  approximate: boolean;
};

type ManualGuide = {
  accountId: string;
  unit: string;
  observedAt: number;
  resetAt: number;
  sourceResetAt: number | null;
  sourceObservedAt: number | null;
  approximate: boolean;
};

export type TrailHistory = { version: 1; points: QuotaPoint[]; guides: ManualGuide[] };
type TrailStorage = Pick<Storage, "getItem" | "setItem">;
export type StorageError = "read" | "invalid" | "write";

export type ProviderWeek = {
  account: AccountRow;
  hasWindow: boolean;
  identityError: boolean;
  observedAt: number | null;
  resetAt: number | null;
  value: number | null;
  unit: string | null;
};

export type WeeklyEntry = {
  provider: ProviderWeek;
  unit: string | null;
  value: number | null;
  observedAt: number | null;
  resetAt: number | null;
  readingSource: "auto" | "manual" | null;
  resetSource: "auto" | "manual" | null;
  approximate: boolean;
  stale: boolean;
  manualAvailable: boolean;
  points: QuotaPoint[];
  manualPoints: QuotaPoint[];
  guide: ManualGuide | null;
};

export type ManualDraft = {
  observed: string;
  remaining: string;
  reset: string;
  approximate: boolean;
};

export const EMPTY_HISTORY: TrailHistory = { version: 1, points: [], guides: [] };

function isTimestamp(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0 && value < 253_402_300_800_000;
}

function isLabel(value: unknown, length: number): value is string {
  return typeof value === "string" && value.length > 0 && value.length <= length &&
    value === value.trim() && !/[\u0000-\u001f\u007f]/u.test(value);
}

function isAmount(value: unknown, unit: string): value is number {
  return typeof value === "number" && Number.isFinite(value) && value >= 0 &&
    value <= (unit === "%" ? 100 : Number.MAX_SAFE_INTEGER);
}

function providerTime(value: string | null | undefined): number | null {
  if (!value || !/(?:Z|[+-]\d{2}:\d{2})$/i.test(value)) return null;
  const timestamp = Date.parse(value);
  return isTimestamp(timestamp) ? timestamp : null;
}

export function moscowInput(timestamp: number): string {
  return new Date(timestamp + MOSCOW_OFFSET).toISOString().slice(0, 16);
}

export function parseMoscowInput(value: string): number | null {
  if (!/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}$/.test(value)) return null;
  const timestamp = Date.parse(`${value}:00+03:00`);
  return isTimestamp(timestamp) && moscowInput(timestamp) === value ? timestamp : null;
}

export function moscowDayStart(timestamp: number): number {
  return Math.floor((timestamp + MOSCOW_OFFSET) / DAY) * DAY - MOSCOW_OFFSET;
}

export function moscowTomorrowAtThree(timestamp: number): string {
  return moscowInput(moscowDayStart(timestamp) + DAY + 3 * HOUR);
}

const ruNumber = new Intl.NumberFormat("ru-RU", { maximumFractionDigits: 2 });
const displayMoscowDate = new Intl.DateTimeFormat("ru-RU", {
  timeZone: "Europe/Moscow", day: "2-digit", month: "2-digit", year: "numeric",
});

export function moscowDate(timestamp: number): string {
  return displayMoscowDate.format(timestamp);
}

export function moscowHour(timestamp: number): string {
  return moscowInput(timestamp).slice(11);
}

export function moscowStamp(timestamp: number): string {
  return `${moscowDate(timestamp)}, ${moscowHour(timestamp)} МСК`;
}

export function quotaAmount(value: number, unit: string): string {
  const amount = value > 0 && value < 0.01 ? "< 0,01" : ruNumber.format(value);
  return unit === "%" ? `${amount}%` : `${amount} ${unit}`;
}

export function durationUntil(resetAt: number, now: number): string {
  const minutes = Math.ceil((resetAt - now) / 60_000);
  if (minutes <= 0) return "Срок сброса прошёл";
  const days = Math.floor(minutes / 1440);
  const hours = Math.floor(minutes / 60) % 24;
  const rest = minutes % 60;
  return `через ${[days ? `${days} дн` : "", hours ? `${hours} ч` : "", rest ? `${rest} мин` : ""].filter(Boolean).join(" ")}`;
}

export function resetTimeline(resetTimes: (number | null)[], now: number) {
  const end = resetTimes.reduce<number>((latest, time) => time === null ? latest : Math.max(latest, time), now + DAY);
  return {
    end,
    position(resetAt: number | null): number | null {
      if (resetAt === null || resetAt <= now || resetAt > end) return null;
      return 100 * (resetAt - now) / (end - now);
    },
  };
}

function weeklyWindow(windows: QuotaWindow[]): QuotaWindow | null {
  return windows.find((window) => window.window_minutes === 10080) ??
    windows.find((window) => !window.window_minutes && WEEKLY_LABEL.test(window.label.trim())) ?? null;
}

export function normalizeProviderWeek(account: AccountRow): ProviderWeek {
  const window = weeklyWindow(account.windows);
  const identityError = IDENTITY_ERROR.test(account.error_code ?? "");
  const week: ProviderWeek = {
    account, identityError, hasWindow: window !== null,
    observedAt: providerTime(account.observed_at),
    resetAt: null, value: null, unit: null,
  };
  if (!window || identityError) return week;

  week.resetAt = providerTime(window.resets_at);
  const nativeUnit = window.unit?.trim();
  const hasNativeUnit = isLabel(nativeUnit, 32) && !/^(?:%|percent|percentage)$/i.test(nativeUnit);
  const nativeValue = window.credit_remaining ?? window.remaining;
  if (hasNativeUnit && isAmount(nativeValue, nativeUnit)) {
    return { ...week, value: nativeValue, unit: nativeUnit };
  }
  if (isAmount(window.remaining_percent, "%")) {
    return { ...week, value: window.remaining_percent, unit: "%" };
  }
  if (isAmount(window.used_percent, "%")) {
    return { ...week, value: 100 - window.used_percent, unit: "%" };
  }
  return { ...week, unit: hasNativeUnit ? nativeUnit : "%" };
}

function sameReset(left: number, right: number): boolean {
  return Math.abs(left - right) <= RESET_TOLERANCE;
}

function samePeriod(left: number | null, right: number | null): boolean {
  return left !== null && right !== null && sameReset(left, right);
}

function guideFinished(guide: ManualGuide, provider: ProviderWeek): boolean {
  const { observedAt, resetAt } = provider;
  if (provider.account.error_code || observedAt === null || resetAt === null || resetAt <= observedAt ||
      observedAt <= (guide.sourceObservedAt ?? guide.observedAt)) return false;
  if (guide.sourceResetAt === null) return observedAt >= guide.resetAt && !sameReset(resetAt, guide.resetAt);
  if (sameReset(resetAt, guide.sourceResetAt)) return false;
  return observedAt >= guide.sourceResetAt || resetAt - guide.sourceResetAt >= 6 * DAY;
}

function activeGuide(history: TrailHistory, provider: ProviderWeek, now: number): ManualGuide | null {
  if (provider.identityError) return null;
  return history.guides.find((guide) => guide.accountId === provider.account.id && guide.observedAt <= now &&
    guide.observedAt >= now - MAX_HISTORY_AGE && !guideFinished(guide, provider)) ?? null;
}

function comparePoint(left: QuotaPoint, right: QuotaPoint): number {
  return left.observedAt - right.observedAt || left.source.localeCompare(right.source, "en") ||
    left.accountId.localeCompare(right.accountId, "en");
}

function pointKey(point: QuotaPoint): string {
  return JSON.stringify([point.accountId, point.source, point.observedAt]);
}

function pruneHistory(history: TrailHistory, now: number): TrailHistory {
  const points = history.points.filter((point) => point.observedAt >= now - MAX_HISTORY_AGE).sort(comparePoint);
  const retained = [
    ...points.filter((point) => point.source === "auto").slice(-MAX_AUTO_POINTS),
    ...points.filter((point) => point.source === "manual").slice(-MAX_MANUAL_POINTS),
  ].sort(comparePoint);
  const guides = history.guides.filter((guide) => guide.observedAt >= now - MAX_HISTORY_AGE &&
    retained.some((point) => point.source === "manual" && point.accountId === guide.accountId && point.observedAt === guide.observedAt));
  if (retained.length === history.points.length && retained.every((point, index) => point === history.points[index]) &&
      guides.length === history.guides.length) return history;
  return { ...history, points: retained, guides };
}

export function ingestProviderWeeks(history: TrailHistory, providers: ProviderWeek[], now: number): TrailHistory {
  const keys = new Set(history.points.map(pointKey));
  const points: QuotaPoint[] = [];
  for (const provider of providers) {
    const { account, observedAt, resetAt, value, unit } = provider;
    if (account.error_code || observedAt === null || observedAt > now || observedAt < now - MAX_HISTORY_AGE ||
        value === null || unit === null || !isLabel(account.id, 150)) continue;
    const point: QuotaPoint = {
      accountId: account.id, observedAt, resetAt, cycleResetAt: resetAt,
      value, unit, source: "auto", approximate: false,
    };
    const key = pointKey(point);
    if (keys.has(key)) continue;
    keys.add(key);
    points.push(point);
  }
  const guides = history.guides.filter((guide) => !providers.some((provider) =>
    provider.account.id === guide.accountId && guideFinished(guide, provider)));
  const updated = pruneHistory(points.length || guides.length !== history.guides.length
    ? { ...history, points: [...history.points, ...points], guides }
    : history, now);
  if (updated.points.length === history.points.length && updated.points.every((point, index) => point === history.points[index]) &&
      updated.guides.length === history.guides.length && updated.guides.every((guide, index) => guide === history.guides[index])) return history;
  return updated;
}

export function weeklyEntry(provider: ProviderWeek, history: TrailHistory, now: number): WeeklyEntry {
  const accountPoints = provider.identityError ? [] : history.points.filter((point) =>
    point.accountId === provider.account.id && point.observedAt <= now);
  const latestAuto = accountPoints.filter((point) => point.source === "auto").at(-1);
  const guide = activeGuide(history, provider, now);
  const unit = provider.unit ?? latestAuto?.unit ?? guide?.unit ?? accountPoints.at(-1)?.unit ?? null;
  const sourceReset = provider.resetAt ?? (!provider.hasWindow ? latestAuto?.resetAt : null) ?? null;
  const usableGuide = guide?.unit === unit ? guide : null;
  const resetAt = usableGuide?.resetAt ?? sourceReset;
  const manualPoints = accountPoints.filter((point) => point.source === "manual");
  const sourceCycle = usableGuide?.sourceResetAt ?? sourceReset;
  const cyclePoints = accountPoints.filter((point) => {
    if (point.unit !== unit) return false;
    if (samePeriod(point.cycleResetAt, sourceCycle)) return true;
    return point.source === "manual" && point.cycleResetAt === null && usableGuide !== null &&
      sameReset(point.resetAt ?? -1, usableGuide.resetAt);
  });
  const points = cyclePoints.length ? cyclePoints : sourceCycle === null && usableGuide === null
    ? accountPoints.filter((point) => point.cycleResetAt === null && point.unit === unit).slice(-1)
    : cyclePoints;
  const manual = points.filter((point) => point.source === "manual").at(-1);
  const currentManual = manual && (provider.observedAt === null || manual.observedAt >= provider.observedAt) ? manual : null;
  const value = currentManual?.value ?? provider.value;
  return {
    provider, unit, value, observedAt: currentManual?.observedAt ?? provider.observedAt, resetAt,
    readingSource: currentManual ? "manual" : provider.value === null ? null : "auto",
    resetSource: usableGuide ? "manual" : sourceReset === null ? null : "auto",
    approximate: usableGuide?.approximate ?? false,
    stale: provider.observedAt !== null && now - provider.observedAt > 10 * 60 * 1000,
    manualAvailable: !provider.identityError && unit !== null,
    points,
    manualPoints,
    guide: usableGuide,
  };
}

export function weeklyEntries(providers: ProviderWeek[], history: TrailHistory, now: number): WeeklyEntry[] {
  const known = new Set(history.points.map((point) => point.accountId));
  return providers.filter((provider) => provider.hasWindow || known.has(provider.account.id))
    .map((provider) => weeklyEntry(provider, history, now));
}

export function preferWeeklyEntry(entries: WeeklyEntry[], now: number): WeeklyEntry | undefined {
  return entries.find((entry) => entry.value !== null && entry.value > 0 &&
    (entry.resetAt === null || entry.resetAt > now) && !entry.provider.account.error_code) ??
    entries.find((entry) => entry.manualAvailable) ?? entries[0];
}

type ManualValidation = { ok: true; point: QuotaPoint; guide: ManualGuide } | { ok: false; message: string };

export function validateManualPoint(entry: WeeklyEntry, draft: ManualDraft, now: number, defaultObservedAt?: number): ManualValidation {
  const { provider, unit } = entry;
  if (!entry.manualAvailable || unit === null || !isLabel(provider.account.id, 150)) {
    return { ok: false, message: "Для этого аккаунта пока нет недельного окна с известными единицами." };
  }
  const observedAt = defaultObservedAt !== undefined && draft.observed === moscowInput(defaultObservedAt)
    ? defaultObservedAt
    : parseMoscowInput(draft.observed);
  if (observedAt === null || observedAt > now || observedAt < now - MAX_HISTORY_AGE) {
    return { ok: false, message: "Укажите прошедшее или текущее время наблюдения за последние 14 дней по Москве." };
  }
  const resetAt = parseMoscowInput(draft.reset);
  if (resetAt === null || resetAt <= observedAt) {
    return { ok: false, message: "Укажите время сброса позже момента наблюдения по Москве." };
  }
  const rawRemaining = draft.remaining.trim();
  const value = /^\d+(?:[.,]\d+)?$/.test(rawRemaining) ? Number(rawRemaining.replace(",", ".")) : NaN;
  if (!isAmount(value, unit)) {
    return { ok: false, message: unit === "%" ? "Укажите остаток от 0 до 100%." : "Укажите остаток числом от нуля." };
  }
  const sourceResetAt = entry.guide?.sourceResetAt ?? provider.resetAt ?? (entry.resetSource === "auto" ? entry.resetAt : null);
  const sourceObservedAt = provider.observedAt !== null && provider.observedAt <= now ? provider.observedAt : null;
  const point: QuotaPoint = {
    accountId: provider.account.id, observedAt, resetAt, cycleResetAt: sourceResetAt,
    value, unit, source: "manual", approximate: draft.approximate,
  };
  return { ok: true, point, guide: {
    accountId: point.accountId, unit, observedAt, resetAt, sourceResetAt, sourceObservedAt,
    approximate: point.approximate,
  } };
}

export function saveManualPoint(history: TrailHistory, result: Extract<ManualValidation, { ok: true }>, now: number): TrailHistory {
  const { point, guide } = result;
  const key = pointKey(point);
  return pruneHistory({
    ...history,
    points: [...history.points.filter((item) => pointKey(item) !== key), point],
    guides: [...history.guides.filter((item) => item.accountId !== guide.accountId), guide],
  }, now);
}

export function clearManualGuide(history: TrailHistory, accountId: string): TrailHistory {
  const guides = history.guides.filter((guide) => guide.accountId !== accountId);
  return guides.length === history.guides.length ? history : { ...history, guides };
}

export function removeManualPoint(history: TrailHistory, accountId: string, observedAt: number): TrailHistory {
  const points = history.points.filter((point) =>
    point.source !== "manual" || point.accountId !== accountId || point.observedAt !== observedAt);
  if (points.length === history.points.length) return history;
  return {
    ...history, points,
    guides: history.guides.filter((guide) => guide.accountId !== accountId || guide.observedAt !== observedAt),
  };
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function readPoint(value: unknown): QuotaPoint | null {
  if (!isRecord(value)) return null;
  const { accountId, observedAt, resetAt, cycleResetAt, value: amount, unit, source, approximate } = value;
  if (!isLabel(accountId, 150) || !isTimestamp(observedAt) ||
      (resetAt !== null && !isTimestamp(resetAt)) || (cycleResetAt !== null && !isTimestamp(cycleResetAt)) ||
      !isLabel(unit, 32) || !isAmount(amount, unit) || (source !== "auto" && source !== "manual") ||
      typeof approximate !== "boolean") return null;
  if (source === "auto" && (approximate || resetAt !== cycleResetAt)) return null;
  if (source === "manual" && (resetAt === null || resetAt <= observedAt)) return null;
  return { accountId, observedAt, resetAt, cycleResetAt, value: amount, unit, source, approximate };
}

function readGuide(value: unknown): ManualGuide | null {
  if (!isRecord(value)) return null;
  const { accountId, unit, observedAt, resetAt, sourceResetAt, sourceObservedAt, approximate } = value;
  if (!isLabel(accountId, 150) || !isLabel(unit, 32) || !isTimestamp(observedAt) ||
      !isTimestamp(resetAt) || resetAt <= observedAt ||
      (sourceResetAt !== null && !isTimestamp(sourceResetAt)) ||
      (sourceObservedAt !== null && !isTimestamp(sourceObservedAt)) || typeof approximate !== "boolean") return null;
  return { accountId, unit, observedAt, resetAt, sourceResetAt, sourceObservedAt, approximate };
}

export function decodeHistory(raw: string, now: number): TrailHistory | null {
  if (raw.length > MAX_SAVED_BYTES) return null;
  let decoded: unknown;
  try { decoded = JSON.parse(raw); } catch { return null; }
  if (!isRecord(decoded) || decoded.version !== 1 || !Array.isArray(decoded.points) || !Array.isArray(decoded.guides) ||
      decoded.points.length > MAX_AUTO_POINTS + MAX_MANUAL_POINTS || decoded.guides.length > MAX_MANUAL_POINTS) return null;
  const points = new Map<string, QuotaPoint>();
  const guides = new Map<string, ManualGuide>();
  for (const item of decoded.points) {
    const point = readPoint(item);
    if (!point) return null;
    const key = pointKey(point);
    if (!points.has(key)) points.set(key, point);
  }
  for (const item of decoded.guides) {
    const guide = readGuide(item);
    if (!guide) return null;
    const point = points.get(JSON.stringify([guide.accountId, "manual", guide.observedAt]));
    if (!point || point.unit !== guide.unit || point.resetAt !== guide.resetAt ||
        point.cycleResetAt !== guide.sourceResetAt || point.approximate !== guide.approximate) return null;
    if (!guides.has(guide.accountId)) guides.set(guide.accountId, guide);
  }
  return pruneHistory({ version: 1, points: [...points.values()], guides: [...guides.values()] }, now);
}

export function readTrailStorage(getStorage: () => TrailStorage, key: string, now: number): {
  history: TrailHistory;
  error: StorageError | null;
  needsWrite: boolean;
} {
  try {
    const raw = getStorage().getItem(key);
    if (raw === null) return { history: EMPTY_HISTORY, error: null, needsWrite: false };
    const history = decodeHistory(raw, now);
    return history
      ? { history, error: null, needsWrite: JSON.stringify(history) !== raw }
      : { history: EMPTY_HISTORY, error: "invalid", needsWrite: false };
  } catch {
    return { history: EMPTY_HISTORY, error: "read", needsWrite: false };
  }
}

export function writeTrailStorage(getStorage: () => TrailStorage, key: string, history: TrailHistory): StorageError | null {
  try {
    getStorage().setItem(key, JSON.stringify(history));
    return null;
  } catch {
    return "write";
  }
}

export function sustainableHourlyPace(value: number | null, resetAt: number | null, now: number): number | null {
  if (value === null || resetAt === null || resetAt <= now) return null;
  return value / ((resetAt - now) / HOUR);
}

export function evenSpendingAt(point: QuotaPoint, resetAt: number, time: number): number | null {
  if (resetAt <= point.observedAt || time < point.observedAt) return null;
  return point.value * Math.max(0, (resetAt - time) / (resetAt - point.observedAt));
}

export function todayChart(entry: WeeklyEntry, now: number) {
  const dayStart = moscowDayStart(now);
  const dayEnd = dayStart + DAY;
  const points = entry.points.filter((point) => point.observedAt >= dayStart && point.observedAt <= now);
  const first = points[0] ?? null;
  const last = points.at(-1) ?? null;
  const start = first ? Math.max(dayStart, Math.floor(first.observedAt / HOUR) * HOUR) : dayStart;
  const end = Math.min(dayEnd, Math.max(start + 4 * HOUR, Math.ceil(now / HOUR) * HOUR, entry.resetAt && entry.resetAt <= dayEnd ? entry.resetAt : 0));
  const guideEnd = entry.resetAt === null ? null : Math.min(end, entry.resetAt);
  const guideValue = first && guideEnd !== null && entry.resetAt !== null ? evenSpendingAt(first, entry.resetAt, guideEnd) : null;
  const base = points.reduce((maximum, point) => Math.max(maximum, point.value), 0);
  const scale = base > 0 && entry.unit === "%" ? Math.min(100, Math.ceil(base / 10) * 10) : base || (entry.unit === "%" ? 100 : 1);
  return {
    points, first, last, start, end, guideEnd, guideValue, scale,
    change: first && last && first.observedAt < last.observedAt ? first.value - last.value : null,
  };
}
