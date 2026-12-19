# PetCrew

PetCrew объединяет работу агентов Codex и OpenCode в Windows.
[Монитор](apps/overlay/) показывает, кто занят, кому нужен ответ и какие результаты
ещё не просмотрены. [Bridge и Relay](plugins/opencode-bridge/) передают поручение
и связывают результат с исходным чатом.

**[▶ Смотреть демо · 54 секунды](https://raw.githubusercontent.com/SayrWolfridge/PetCrew/main/docs/assets/petcrew-demo.mp4)**

Почему в ноябре заказов стало больше, а магазин заработал меньше?
Из чата Codex отправляем в OpenCode задание сверить заказы и возвраты.
В Мониторе видна работа обоих агентов. Ответ приходит в тот же чат Codex.

[![Вопрос в Codex, две карточки в Мониторе и возврат результата через Relay](docs/assets/petcrew-demo.png)](https://raw.githubusercontent.com/SayrWolfridge/PetCrew/main/docs/assets/petcrew-demo.mp4)

[Файл MP4 на GitHub](docs/assets/petcrew-demo.mp4) · [Как попробовать на тестовых данных](#demo) · [Что изменилось в декабре](CHANGELOG.md) · [Руководство](docs/USER_GUIDE.md)

<a id="demo"></a>
## Демонстрация без подключения к агентам

В Windows с Node.js 24 выполните из корня репозитория

```powershell
cd apps/overlay
npm ci
npm run dev
```

Откройте локальный адрес Vite. В разделе «Команда» выберите «ждут» и «готовы».
В браузере работают карточки из [тестового набора](tests/fixtures/demo-team.json).
Для передачи реального поручения нужны отдельно настроенные Core, адаптеры и Bridge.
Relay сохраняет ссылку на результат. Если для исходного чата настроена очередь
Desktop, Relay отправляет туда уведомление. Результат можно забрать и вручную.

![Монитор PetCrew с задачами Codex и OpenCode на примере магазина](docs/assets/simulator-preview.png)

*Монитор в режиме симуляции. На скриншоте три вымышленные задачи магазина.
В стандартном наборе для локального запуска десять агентов.*

## What is implemented

- a compact React/Tauri Monitor with list and tile layouts, Russian UI, themes,
  text sizing, honest progress, and bulk acknowledgement of terminal results;
- a separately runnable headless PetCrew Core that owns local observation,
  retained state, authenticated snapshots, and SSE feeds;
- an inert repository-local Codex plugin with sanitized lifecycle hooks and an
  optional semantic status reporter;
- a dependency-free OpenCode adapter with deterministic terminal receipts;
- an independent Bridge/Relay module for delegated OpenCode and Codex
  task submission, durable completion handling, and exact return routing;
- one provider-neutral event protocol and JSON Schema;
- loopback-only authenticated transport with a per-install secret;
- fixture-driven UI, Rust, Python, and Node test suites.

Core keeps local state. Monitor displays it and offers explicit actions such
as opening a task, acknowledging cards and managing existing background checks.
Account tools require local configuration and can contact the selected provider.
The Bridge submits authorized work. The Relay keeps delivery state independently
of the Monitor window. See [data boundaries](docs/SECURITY.md) before activation.

## Repository map

```text
apps/overlay/       React Monitor and Tauri/Rust Core
adapters/opencode/  dependency-free OpenCode adapter
plugins/petcrew/    distributable Codex plugin source
plugins/opencode-bridge/  independent Bridge/Relay module
shared/schemas/     provider-neutral event contract
tests/fixtures/     deterministic cross-component fixtures
docs/               product, architecture, protocol, and security truth
tools/              repository verification helpers
```

See [repository boundaries](docs/REPOSITORY_BOUNDARIES.md) for the exact
public-source and local-operations split.

## Development

Prerequisites:

- Windows with Microsoft C++ Build Tools (Desktop development with C++) and
  the Windows SDK; WebView2 Runtime is required to run the Monitor;
- Node.js 24 and npm compatible with `apps/overlay/package-lock.json`;
- stable Rust with Cargo and the MSVC host toolchain;
- one normal Python 3 installation available as `python` (CI uses 3.12).

See [Tauri's Windows prerequisites](https://v2.tauri.app/start/prerequisites/#windows)
and [local build acceptance](docs/INSTALLATION.md#build-reproducibility).
Install project JavaScript dependencies once with `npm ci` in `apps/overlay`
before running the verifier.

Run every source-level check from the repository root:

```powershell
powershell -ExecutionPolicy Bypass -File .\tools\verify.ps1
```

Run the Monitor in development mode:

```powershell
Set-Location .\apps\overlay
npm ci
npm run tauri:dev
```

Build the canonical Windows Monitor candidate:

```powershell
Set-Location .\apps\overlay
$env:CARGO_BUILD_JOBS = '2'
(Get-Process -Id $PID).PriorityClass = 'BelowNormal'
npm run tauri:build
```

Do not use a direct `cargo build --release --bin petcrew` as the packaged
Monitor: it does not embed Tauri's production frontend protocol. The headless
`petcrew-core` binary remains a normal Rust binary.

Building source does not install provider adapters, change Codex/OpenCode
configuration, register scheduled tasks, or start background services. See
[installation](docs/INSTALLATION.md) before any live activation.

## Product rules

1. Show every real active or attention-requiring agent.
2. Use `current/total` only when both values come from an explicit plan or
   semantic status report.
3. Keep completed results visible until acknowledgement or an explicit
   retention rule.
4. Prefer short human-readable actions over raw implementation noise.
5. Keep the provider boundary replaceable and the transport local-only.

## Documentation

- [Документация для пользователя](docs/README.md)
- [Что такое PetCrew](docs/USER_GUIDE.md)
- [Как появляются новые котики](docs/ADDING_AGENTS.md)
- [Настройки](docs/SETTINGS.md)
- [Product specification](docs/PRODUCT_SPEC.md)
- [Architecture](docs/ARCHITECTURE.md)
- [Event protocol](docs/EVENT_PROTOCOL.md)
- [Security boundaries](docs/SECURITY.md)
- [Licensing](docs/LICENSING.md)
- [Installation and rollback](docs/INSTALLATION.md)
- [Codex plugin contract](docs/CODEX_PLUGIN_CONTRACT.md)
- [OpenCode plugin contract](docs/OPENCODE_PLUGIN_CONTRACT.md)
- [Adding a provider](docs/NEW_PROVIDER_INTEGRATION.md)
- [Contributing](CONTRIBUTING.md)
- [Changelog](CHANGELOG.md)

## Status

[Public source snapshot of 19 December 2026](CHANGELOG.md) includes Monitor
0.1.0 and Bridge/Relay 0.1.1+codex.20261020175500. Use the Git revision to
identify the exact source because the manifest versions are unchanged.

Service registration, private connectors, queue allowlists, account profiles,
provider credentials, runtime data and binaries are outside this repository.
The [Bridge guide](plugins/opencode-bridge/README.md) explains the delivery
contract and the opt-in provider fallback. See the [source notes](CHANGELOG.md)
for differences from the local deployment.

## License

PetCrew source is licensed under MIT. Third-party dependencies and tools keep
their own licenses. See [LICENSE](LICENSE), [Licensing](docs/LICENSING.md), and
[Third-party notices](THIRD_PARTY_NOTICES.md).

The [September baseline](BASELINE_STATUS.md) is archived for context.
