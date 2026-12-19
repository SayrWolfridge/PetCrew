import { describe, expect, it } from "vitest";
import type { AccountRow, QuotaWindow } from "./accounts";
import {
  EMPTY_HISTORY,
  clearManualGuide,
  decodeHistory,
  durationUntil,
  evenSpendingAt,
  ingestProviderWeeks,
  moscowDayStart,
  moscowInput,
  moscowStamp,
  moscowTomorrowAtThree,
  normalizeProviderWeek,
  parseMoscowInput,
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
  weeklyEntry,
  writeTrailStorage,
} from "./weekly-quota-trail";
import type { ManualDraft, TrailHistory } from "./weekly-quota-trail";

const now = Date.parse("2026-12-19T00:55:30+03:00");
const reset = Date.parse("2026-12-20T03:00:00+03:00");
const HOUR = 60 * 60 * 1000;
const DAY = 24 * HOUR;

const weeklyWindow = (overrides: Partial<QuotaWindow> = {}): QuotaWindow => ({
  label: "Неделя",
  window_minutes: 10080,
  unit: "%",
  used_percent: 28,
  remaining_percent: 72,
  resets_at: new Date(reset).toISOString(),
  ...overrides,
});

const account = (overrides: Partial<AccountRow> = {}): AccountRow => ({
  id: "sample:primary",
  service: "OpenAI",
  account: "Тестовая подписка",
  label: "Основная",
  source: "sample-source",
  observed_at: "2026-12-18T21:40:00.123456+00:00",
  error_code: null,
  windows: [weeklyWindow()],
  ...overrides,
});

function draft(overrides: Partial<ManualDraft> = {}): ManualDraft {
  return {
    observed: "2026-12-19T00:55",
    remaining: "71,5",
    reset: "2026-12-20T03:00",
    approximate: true,
    ...overrides,
  };
}

function addManual(history: TrailHistory, provider = normalizeProviderWeek(account()), overrides: Partial<ManualDraft> = {}) {
  const result = validateManualPoint(weeklyEntry(provider, history, now), draft(overrides), now, now);
  if (!result.ok) throw new Error(result.message);
  return saveManualPoint(history, result, now);
}

describe("Moscow times", () => {
  it("uses +03:00 for manual entry, midnight and the next day", () => {
    const nearlyMidnight = Date.parse("2026-12-18T20:59:59Z");
    const midnight = Date.parse("2026-12-18T21:00:00Z");
    expect(moscowInput(nearlyMidnight)).toBe("2026-12-18T23:59");
    expect(moscowInput(midnight)).toBe("2026-12-19T00:00");
    expect(moscowDayStart(midnight)).toBe(midnight);
    expect(moscowDayStart(nearlyMidnight)).toBe(midnight - DAY);
    expect(moscowTomorrowAtThree(nearlyMidnight)).toBe("2026-12-19T03:00");
    expect(moscowTomorrowAtThree(midnight)).toBe("2026-12-20T03:00");
    expect(parseMoscowInput("2026-12-20T03:00")).toBe(Date.parse("2026-12-20T00:00:00Z"));
    expect(moscowStamp(reset)).toBe("20.12.2026, 03:00 МСК");
  });

  it("rejects normalized invalid dates and strings carrying another offset", () => {
    expect(parseMoscowInput("2026-02-29T03:00")).toBeNull();
    expect(parseMoscowInput("2026-12-19T24:00")).toBeNull();
    expect(parseMoscowInput("2026-12-19T03:00Z")).toBeNull();
    expect(parseMoscowInput("2028-02-29T03:00")).toBe(Date.parse("2028-02-29T00:00:00Z"));
  });
});

describe("weekly source", () => {
  it("takes an explicit weekly window and omits short, monthly and Token Plan quota", () => {
    const windows = [
      weeklyWindow({ label: "5 часов", window_minutes: 300, remaining_percent: 5 }),
      weeklyWindow({ label: "Месяц", window_minutes: null, remaining_percent: 90 }),
      weeklyWindow({ label: "Период Token Plan", window_minutes: null, remaining_percent: 99 }),
    ];
    expect(normalizeProviderWeek(account({ windows })).hasWindow).toBe(false);
    expect(normalizeProviderWeek(account({ windows: [...windows, weeklyWindow()] })).value).toBe(72);
    expect(normalizeProviderWeek(account({ windows: [weeklyWindow({ label: "Weekly limit", window_minutes: null })] })).hasWindow).toBe(true);
    expect(normalizeProviderWeek(account({ windows: [weeklyWindow({ label: "7-day", window_minutes: null })] })).hasWindow).toBe(true);
    expect(normalizeProviderWeek(account({ windows: [weeklyWindow({ label: "Weekly", window_minutes: 300 })] })).hasWindow).toBe(false);
  });

  it("omits non-weekly accounts and keeps a known weekly account visible during source failure", () => {
    const primary = normalizeProviderWeek(account());
    const primaryUnavailable = normalizeProviderWeek(account({ error_code: "timeout", windows: [] }));
    const mimo = normalizeProviderWeek(account({
      id: "sample:mimo", windows: [weeklyWindow({ label: "Период Token Plan", window_minutes: null })],
    }));
    const history = ingestProviderWeeks(EMPTY_HISTORY, [primary], now);
    const entries = weeklyEntries([primaryUnavailable, mimo], history, now);
    expect(entries).toHaveLength(1);
    expect(entries[0]).toMatchObject({ provider: primaryUnavailable, value: null, readingSource: null });
    expect(weeklyEntries([mimo], EMPTY_HISTORY, now)).toEqual([]);
  });

  it("preserves native units and zero, and computes safely from used percent", () => {
    const native = normalizeProviderWeek(account({ windows: [weeklyWindow({ unit: "Credits", credit_remaining: 0, remaining: 150 })] }));
    expect(native).toMatchObject({ value: 0, unit: "Credits" });
    expect(normalizeProviderWeek(account({ windows: [weeklyWindow({ unit: "tokens", remaining: 2500 })] })))
      .toMatchObject({ value: 2500, unit: "tokens" });
    expect(normalizeProviderWeek(account({ windows: [weeklyWindow({ remaining_percent: null, used_percent: 100 })] })))
      .toMatchObject({ value: 0, unit: "%" });
    expect(normalizeProviderWeek(account({ windows: [weeklyWindow({ remaining_percent: null, used_percent: 130 })] })).value).toBeNull();
    expect(quotaAmount(0, "%")).toBe("0%");
    expect(quotaAmount(0.002, "%")).toBe("< 0,01%");
  });

  it("distinguishes unknown, zero and source freshness, and prefers the first usable nonzero balance", () => {
    const zero = normalizeProviderWeek(account({
      id: "sample:secondary", windows: [weeklyWindow({ remaining_percent: 0 })],
    }));
    const missing = normalizeProviderWeek(account({
      id: "sample:other", windows: [weeklyWindow({ remaining_percent: null, used_percent: null, resets_at: null })],
    }));
    const active = normalizeProviderWeek(account());
    const entries = [zero, missing, active].map((provider) => weeklyEntry(provider, EMPTY_HISTORY, now));
    expect(entries[0]).toMatchObject({ value: 0, stale: true, observedAt: Date.parse("2026-12-18T21:40:00.123Z") });
    expect(entries[1]).toMatchObject({ value: null, resetAt: null, readingSource: null });
    expect(preferWeeklyEntry(entries, now)?.provider.account.id).toBe("sample:primary");
    expect(weeklyEntry(active, EMPTY_HISTORY, now - 7 * 60_000).stale).toBe(false);
  });

  it("retains the shown amount at the deadline and does not ingest error snapshots", () => {
    const provider = normalizeProviderWeek(account({ windows: [weeklyWindow({ remaining_percent: 0 })] }));
    const expired = weeklyEntry(provider, EMPTY_HISTORY, reset);
    expect(expired).toMatchObject({ value: 0, resetAt: reset, stale: true });
    expect(durationUntil(reset, reset)).toBe("Срок сброса прошёл");
    expect(sustainableHourlyPace(expired.value, expired.resetAt, reset)).toBeNull();
    const error = normalizeProviderWeek(account({ error_code: "timeout" }));
    expect(weeklyEntry(error, EMPTY_HISTORY, now).value).toBe(72);
    expect(ingestProviderWeeks(EMPTY_HISTORY, [error], now)).toBe(EMPTY_HISTORY);
    const identity = normalizeProviderWeek(account({ error_code: "identity_changed" }));
    const history = ingestProviderWeeks(EMPTY_HISTORY, [provider], now);
    expect(weeklyEntry(identity, history, now)).toMatchObject({ value: null, resetAt: null, points: [], manualAvailable: false });
  });

  it("uses a common scale for account resets and omits past and unknown dates", () => {
    const sharedReset = now + DAY;
    const farReset = now + 4 * DAY;
    const providers = [
      normalizeProviderWeek(account({ id: "primary", windows: [weeklyWindow({ resets_at: new Date(sharedReset).toISOString() })] })),
      normalizeProviderWeek(account({ id: "go", windows: [weeklyWindow({ resets_at: new Date(sharedReset).toISOString() })] })),
      normalizeProviderWeek(account({ id: "secondary", windows: [weeklyWindow({ resets_at: new Date(farReset).toISOString() })] })),
    ];
    const dates = providers.map((provider) => provider.resetAt);
    const timeline = resetTimeline(dates, now);
    expect(timeline.end).toBe(farReset);
    expect(dates.map((date) => timeline.position(date))).toEqual([25, 25, 100]);
    expect(timeline.position(now - 1)).toBeNull();
    expect(timeline.position(now)).toBeNull();
    expect(timeline.position(null)).toBeNull();
    expect(resetTimeline([now + HOUR], now).position(now + HOUR)).toBeCloseTo(100 / 24);
  });
});

describe("manual checkpoints and cycle", () => {
  const originalReset = reset + 4 * DAY;
  const provider = normalizeProviderWeek(account({ windows: [weeklyWindow({ resets_at: new Date(originalReset).toISOString() })] }));

  it("validates the range, timestamp and units before creating a point", () => {
    const entry = weeklyEntry(provider, EMPTY_HISTORY, now);
    for (const remaining of ["", "-1", "101", "12e1"]) {
      expect(validateManualPoint(entry, draft({ remaining }), now).ok).toBe(false);
    }
    expect(validateManualPoint(entry, draft({ observed: "2026-12-19T00:56" }), now).ok).toBe(false);
    expect(validateManualPoint(entry, draft({ reset: "2026-12-19T00:54" }), now).ok).toBe(false);
    const result = validateManualPoint(entry, draft({ remaining: "0" }), now, now);
    expect(result).toMatchObject({
      ok: true, point: { observedAt: now, value: 0, source: "manual", resetAt: reset, cycleResetAt: originalReset, approximate: true },
    });
  });

  it("keeps a guide for its source cycle and uses a newer provider reading as the current balance", () => {
    const baseline = ingestProviderWeeks(EMPTY_HISTORY, [provider], now);
    const manual = addManual(baseline, provider);
    expect(weeklyEntry(provider, manual, now)).toMatchObject({
      value: 71.5, resetAt: reset, readingSource: "manual", resetSource: "manual", approximate: true,
    });
    expect(weeklyEntry(provider, manual, reset + 1)).toMatchObject({
      value: 71.5, resetAt: reset, readingSource: "manual", approximate: true,
    });
    const freshProvider = normalizeProviderWeek(account({
      observed_at: new Date(now + 60_000).toISOString(),
      windows: [weeklyWindow({ remaining_percent: 70, resets_at: new Date(originalReset + 5_000).toISOString() })],
    }));
    const fresh = ingestProviderWeeks(manual, [freshProvider], now + 60_000);
    const entry = weeklyEntry(freshProvider, fresh, now + 60_000);
    expect(entry).toMatchObject({ value: 70, readingSource: "auto", resetAt: reset, resetSource: "manual", approximate: true });
    expect(entry.points.map((point) => point.source)).toEqual(["auto", "manual", "auto"]);
    expect(weeklyEntry(freshProvider, clearManualGuide(fresh, provider.account.id), now + 60_000)).toMatchObject({
      value: 70, resetAt: originalReset + 5_000, resetSource: "auto", approximate: false,
    });
    const removed = removeManualPoint(fresh, provider.account.id, now);
    expect(removed.guides).toHaveLength(0);
    expect(removed.points.map((point) => point.source)).toEqual(["auto", "auto"]);
  });

  it("removes the guide and starts a distinct series on a confirmed next provider cycle", () => {
    const baseline = ingestProviderWeeks(EMPTY_HISTORY, [provider], now);
    const manual = addManual(baseline, provider);
    const nextAt = originalReset + 30_000;
    const nextReset = originalReset + 7 * DAY;
    const next = normalizeProviderWeek(account({
      observed_at: new Date(nextAt).toISOString(),
      windows: [weeklyWindow({ remaining_percent: 98, resets_at: new Date(nextReset).toISOString() })],
    }));
    const history = ingestProviderWeeks(manual, [next], nextAt);
    const entry = weeklyEntry(next, history, nextAt);
    expect(history.guides).toHaveLength(0);
    expect(entry).toMatchObject({ value: 98, resetAt: nextReset, resetSource: "auto", approximate: false });
    expect(entry.points.map((point) => point.value)).toEqual([98]);
    expect(history.points).toHaveLength(3);
  });

  it("keeps different quota units out of the selected series", () => {
    const history = addManual(ingestProviderWeeks(EMPTY_HISTORY, [provider], now), provider);
    const newUnits = normalizeProviderWeek(account({
      observed_at: new Date(now + 60_000).toISOString(),
      windows: [weeklyWindow({ unit: "Credits", remaining: 1000, resets_at: new Date(originalReset).toISOString() })],
    }));
    const refreshed = ingestProviderWeeks(history, [newUnits], now + 60_000);
    const entry = weeklyEntry(newUnits, refreshed, now + 60_000);
    expect(entry).toMatchObject({ value: 1000, unit: "Credits", resetSource: "auto" });
    expect(entry.points.map((point) => point.unit)).toEqual(["Credits"]);
  });
});

describe("normalized local history", () => {
  const provider = normalizeProviderWeek(account());

  it("deduplicates repeated provider snapshots and replaces a repeated manual observation", () => {
    const auto = ingestProviderWeeks(EMPTY_HISTORY, [provider, provider], now);
    expect(auto.points).toHaveLength(1);
    expect(ingestProviderWeeks(auto, [provider], now)).toBe(auto);
    const sameTimestamp = normalizeProviderWeek(account({ windows: [weeklyWindow({ remaining_percent: 50 })] }));
    expect(ingestProviderWeeks(auto, [sameTimestamp], now)).toBe(auto);
    expect(addManual(addManual(auto), provider, { remaining: "70" }).points.map((point) => point.value)).toEqual([72, 70]);
  });

  it("round-trips normalized fields only, reducing duplicates and expiring old observations", () => {
    const history = addManual(ingestProviderWeeks(EMPTY_HISTORY, [provider], now));
    const raw = JSON.stringify(history);
    expect(decodeHistory(raw, now)).toEqual(history);
    const extra = JSON.stringify({ ...history, points: [{ ...history.points[0], unexpected: "ignored" }, ...history.points] });
    const restored = readTrailStorage(() => ({ getItem: () => extra, setItem: () => {} }), "test", now);
    expect(restored).toEqual({ history, error: null, needsWrite: true });
    expect(decodeHistory(raw, now + 15 * DAY)).toEqual(EMPTY_HISTORY);
  });

  it("keeps a bounded number of provider observations", () => {
    const providers = Array.from({ length: 4100 }, (_unused, index) => normalizeProviderWeek(account({
      observed_at: new Date(now - 4100 + index).toISOString(),
    })));
    const history = ingestProviderWeeks(EMPTY_HISTORY, providers, now);
    expect(history.points).toHaveLength(4096);
    expect(history.points[0].observedAt).toBe(now - 4096);
    expect(history.points.at(-1)?.observedAt).toBe(now - 1);
  });

  it("differentiates empty, corrupt, read and write error without exposing contents", () => {
    let data: string | null = null;
    const storage = () => ({ getItem: () => data, setItem: (_key: string, value: string) => { data = value; } });
    const unavailable = () => { throw new Error("storage unavailable"); };
    expect(readTrailStorage(storage, "test", now)).toEqual({ history: EMPTY_HISTORY, error: null, needsWrite: false });
    const history = addManual(EMPTY_HISTORY);
    expect(writeTrailStorage(storage, "test", history)).toBeNull();
    expect(readTrailStorage(storage, "test", now)).toEqual({ history, error: null, needsWrite: false });
    data = "{broken";
    expect(readTrailStorage(storage, "test", now).error).toBe("invalid");
    expect(data).toBe("{broken");
    expect(decodeHistory(JSON.stringify({ ...history, points: [{ ...history.points[0], value: -1 }] }), now)).toBeNull();
    expect(readTrailStorage(unavailable, "test", now).error).toBe("read");
    expect(writeTrailStorage(unavailable, "test", history)).toBe("write");
  });
});

describe("today's observation graph", () => {
  it("uses only the Moscow day and derives the reference and real change from known points", () => {
    const early = normalizeProviderWeek(account({ observed_at: "2026-12-18T20:59:59Z", windows: [weeklyWindow({ remaining_percent: 77 })] }));
    const provider = normalizeProviderWeek(account());
    const history = addManual(ingestProviderWeeks(EMPTY_HISTORY, [provider, early], now));
    const entry = weeklyEntry(provider, history, now);
    const chart = todayChart(entry, now);
    expect(chart.points.map((point) => point.value)).toEqual([72, 71.5]);
    expect(chart.change).toBe(0.5);
    expect(chart.guideEnd).toBeLessThan(reset);
    expect(chart.guideValue).toBeGreaterThan(0);
    const first = chart.first!;
    expect(evenSpendingAt(first, reset, first.observedAt)).toBe(72);
    expect(evenSpendingAt(first, reset, (first.observedAt + reset) / 2)).toBeCloseTo(36);
    expect(evenSpendingAt(first, reset, reset)).toBe(0);
    expect(evenSpendingAt(first, first.observedAt, reset)).toBeNull();
    expect(sustainableHourlyPace(71.5, reset, reset - 2 * HOUR)).toBe(35.75);
    expect(sustainableHourlyPace(0, reset, now)).toBe(0);
    expect(sustainableHourlyPace(null, reset, now)).toBeNull();
    expect(todayChart(weeklyEntry(provider, history, reset), reset)).toMatchObject({ points: [], change: null });
  });

  it("shows a single unknown-cycle observation without joining other unknown observations", () => {
    const previous = normalizeProviderWeek(account({ observed_at: "2026-12-18T21:25:00Z", windows: [weeklyWindow({ resets_at: null })] }));
    const latest = normalizeProviderWeek(account({ windows: [weeklyWindow({ resets_at: null })] }));
    const history = ingestProviderWeeks(EMPTY_HISTORY, [previous, latest], now);
    const chart = todayChart(weeklyEntry(latest, history, now), now);
    expect(history.points).toHaveLength(2);
    expect(chart.points).toHaveLength(1);
    expect(chart.guideValue).toBeNull();
    expect(chart.change).toBeNull();
  });
});
