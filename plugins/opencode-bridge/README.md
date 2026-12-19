# PetCrew Bridge and Relay

Bridge submits an authorized request to OpenCode or binds a delegated Codex
task to its source. Relay records the exact completion and coordinates pickup.
The Monitor shows progress and unread results independently of both services.

## Try the routing logic offline

From this directory, with Python 3.12 on Windows, run

```powershell
python -B -m unittest discover -s tests -p test_desktop_notice_witness.py
python -B -m unittest discover -s tests
```

The tests use temporary stores, synthetic turns and local HTTP fixtures.
[Integration tests](tests/test_relay_runtime_factory.py) exercise a shared
journal, multiple completions and exact acceptance. [Witness tests](tests/test_desktop_notice_witness.py)
check which completed turn matches a notice.

## Runtime boundaries

The service entry point is [opencode_external_server.py](scripts/opencode_external_server.py).
When OpenCode Desktop has registered a running V2 service, the Bridge uses
that service on its current loopback port. A malformed record, a dead process
or a failed health check blocks startup. The Bridge does not stop Desktop.
Without a registration it starts its own server on loopback port 4098.
The Reader remains on port 4099. The plugin
manifest selects HTTP MCP at `http://127.0.0.1:4099/mcp`. The optional status
reporter uses `/petcrew/mcp`. Both require the installation's
`OPENCODE_BRIDGE_PASSWORD` through the bearer environment setting.
The registered OpenCode V2 service uses its own credential.

Installing a plugin does not start the service. Review [activation and rollback](../../docs/INSTALLATION.md#bridge-and-relay)
first. Source includes no scheduler registration, account credentials, private
inbox routes, job definitions or Desktop queue allowlist.

## How a result gets back

1. Bind the source task, target session and workspace when submitting work.
2. Persist an exact completion in the [return journal](scripts/return_journal.py).
3. For an explicitly enabled source, enqueue a short notice for the original
   Desktop thread. [Queue configuration](scripts/desktop_queue.py) is local.
   A queued notice can still be waiting for Desktop to pick it up.
4. Consume the notice, list returns, read the exact receipt and review the work.
   Accept the receipt using its read token. List again and resolve the notice
   with the fresh token. Keep uncertain results available for reconciliation.

Without a usable automatic route, open the retained result for manual pickup.
See [delivery states](../../docs/RELAY_RETURN_DISPATCHER.md).

## Models and cost

`opencode_start_task` defaults to `opencode/mimo-v2.6-flash-free`.
Actual availability and pricing depend on the connected service.
Use `opencode_set_session_model` only with authorization for that idle, bound
V2 session. It submits no prompt. `opencode_continue` uses that selection.

The public distribution disables automatic changes of provider by default.
Setting `PETCREW_ALLOW_GO_FALLBACK=1` on the service opts into a one-time
retry on `opencode-go/mimo-v2.6-flash` after a qualifying free-quota failure.
This can use paid quota. See [policy and safeguards](scripts/opencode_quota_fallback.py).

## Parent transfer workflow

Inspect the current source parent with `codex_get_return_parent` (read-only, no
workspace required). Transfer to a new source with `codex_transfer_return_parent`
(`transfer_parent: true`, CAS on `expected_binding_id`). A transfer sets
`return_state: parent_only` and does not arm or emit a return. After transfer,
the normal `codex_bind_return` -> send -> `codex_confirm_return` workflow
creates a fresh armed generation from `parent_only` state.

Runtime bindings, receipts, journal and status outbox belong to per-install local
state. Source relocation must preserve identities and delivery state. See
`../../docs/RELAY_RETURN_DISPATCHER.md` and `../../docs/REPOSITORY_BOUNDARIES.md`.
