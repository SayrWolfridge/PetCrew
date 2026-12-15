# PetCrew Monitor

The browser demo uses [ten synthetic agents](../../tests/fixtures/demo-team.json).
Run `npm ci` and `npm run dev` here. Use `npm test` and `npm run build` for the
UI checks. The native application uses Core and the Windows integrations.

- [React views](src/App.tsx) show team activity, account status and registered checks.
- [Core](src-tauri/src/hub.rs) retains event state and serves authenticated snapshots.
- [Project summaries](src-tauri/src/project_overview.rs) correlate work and receipts.
- [Account collectors](accounts-backend/) run separately from the browser demo.
- [Bridge/Relay](../../plugins/opencode-bridge/) handles delegation and returns.

See [build and installation](../../docs/INSTALLATION.md) before using Tauri.
The source distribution contains no account settings, scheduled checks or live agents.
