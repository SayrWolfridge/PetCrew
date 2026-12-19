# Changelog

All notable changes to PetCrew are recorded here. The project follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); release versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## Source snapshot · 2026-12-19

- Monitor 0.1.0 shows weekly quota resets, today's usage and manual readings.
  Subscription values and Moscow timestamps use larger text.
- The Monitor waits for a busy Core outside the window thread and offers
  reconnection on timeout. A bounded startup diagnostic stays on the machine.
- Bridge/Relay 0.1.1+codex.20261020175500 can attach to a running OpenCode V2
  Desktop service. Invalid registrations block launch. Closing the Bridge leaves
  the attached service running.
- The README now shows the current simulator with three synthetic tasks.

## Source snapshot · 2026-12-15

- Monitor 0.1.0 adds project summaries, outstanding input indicators, return
  tracking, account quotas, background checks and Windows diagnostics.
  The public build keeps the stricter process identity checks from the public
  baseline. Machine-specific SSH collectors and scheduled jobs are excluded.
- Bridge/Relay 0.1.1+codex.20261020175500 supports OpenCode V2, bound session
  model selection, coalesced Desktop notices, exact receipt pickup, delivery
  witnesses and manual reconciliation. The shared Reader serves both MCP
  routes. The optional Go fallback requires a local opt-in in this distribution.
- Codex adapter 0.1.1+codex.20261021130000 and the OpenCode adapter include
  corresponding lifecycle and receipt handling. The public verification suite
  includes the account worker and serializes Rust tests sharing process state.
- This is a source update. No service, installer, live data or binary is bundled.

## Earlier unreleased changes

### Added

- Project-grouped list mode with independently persisted disclosure state for projects and cards;
  tile mode remains the compact live overview.
- Guarded OpenCode project navigation for already registered projects, including a bounded Windows
  UI Automation compatibility route for OpenCode Desktop 1.18.32.
- Source candidates for the explicit OpenCode/Codex Bridge and return Relay, with durable exact
  completion receipts and parent-only Codex transfer.
- Snapshot-first Codex Desktop diagnostics and explicit recovery controls that operate only on an
  exact verified process tree.
- Optional on-demand Penpot plugin source isolated from the normal PetCrew and Codex runtimes.

### Changed

- Settings use compact semantic rows; long inspection output wraps, and the live snapshot owns the
  persistent scrollbar used by both list and tile modes.
- Monitor reset clears presentation state while retaining registry, journal, Relay, and recovery
  evidence needed to restore truthful state.
- CI now audits full public history and requires immutable commit SHAs for external GitHub Actions.
- Vitest is pinned to 4.1.11.

### Security

- Relay health requires the exact loopback service contract instead of accepting any HTTP response.
- Forced Relay recovery records and revalidates PID, executable, command line, and creation time
  before terminating a process.
- Dependency and workflow-action advisories found during release hardening are resolved.

### Fixed

- Preserved late OpenCode terminal results, Relay returns, acknowledged results, and partial Codex
  rollout state across cache refreshes and writer conflicts.
- Restored mouse-wheel scrolling in reduced native windows without taking over native resize.
- Filtered internal guardian tasks without dropping user-visible delegated work.
