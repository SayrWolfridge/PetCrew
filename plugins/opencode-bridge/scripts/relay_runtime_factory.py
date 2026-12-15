"""Compose pickup adapters in the single existing Reader/Relay process."""
from __future__ import annotations

from typing import Any, Callable


def create_native_anchor_reader() -> Callable[..., dict]:
    """Use the existing service owner's local store; defer IO until enrollment."""
    from functools import partial
    import os
    from pathlib import Path
    from codex_native_anchor import capture_native_anchor, NativeAnchorGap

    home = Path(os.environ.get("CODEX_HOME") or
                str(Path(os.environ.get("USERPROFILE") or str(Path.home())) / ".codex"))
    sqlite_home = os.environ.get("CODEX_SQLITE_HOME")
    if sqlite_home and Path(sqlite_home).absolute() != home.absolute():
        def unavailable(*_args: Any, **_kwargs: Any) -> dict:
            raise NativeAnchorGap("native_anchor_store_location")
        return unavailable
    return partial(capture_native_anchor, home)


def compose_reader_pickups(password: str) -> dict[str, Any]:
    from opencode_pickup import OpenCodePickup
    import relay_providers
    from return_journal import production_dispatcher
    from source_pickup import SourcePickup

    dispatcher = production_dispatcher()
    journal = dispatcher._journal

    def submit_fresh_delta(source_id: str) -> dict[str, Any]:
        # Explicit resolution invokes this under the same source lock. Reentry
        # also protects direct callers, while queue IO avoids the global lock.
        with journal.get_source_lock(source_id):
            plan = journal.update_source_wake(source_id, "prepare_notice")
            if plan is None:
                return {"fresh_delta_count": 0, "notice_id": None}
            result = dispatcher._submit_source_notice(plan)
            return {
                "fresh_delta_count": len(plan["receipts"]),
                "notice_id": plan["notice_id"],
                "dispatch_result": result,
            }

    return {
        "dispatcher": dispatcher,
        "source_pickup": SourcePickup(
            password, journal=journal, providers=relay_providers,
            on_manual_resolution=submit_fresh_delta,
        ),
        "opencode_pickup": OpenCodePickup(password, dispatcher=dispatcher),
    }


def create_runtime_reader(
    password: str, mcp_handler: Callable[..., Any] | None = None,
    *, mika_intake: Any = None, statistics_intake: Any = None, event_intake: Any = None,
) -> Any:
    from codex_reader_server import create_codex_reader_server

    from functools import lru_cache

    @lru_cache(maxsize=1)
    def shared_petcrew_handler():
        from petcrew_shared_mcp import create_handler
        return create_handler()

    def dispatch_petcrew(message: Any) -> Any:
        return shared_petcrew_handler()(message)

    statistics_options = {} if statistics_intake is None else {"statistics_intake": statistics_intake}
    event_options = {} if event_intake is None else {"event_intake": event_intake}
    return create_codex_reader_server(
        password, mcp_handler, petcrew_mcp_handler=dispatch_petcrew,
        mika_intake=mika_intake, **statistics_options, **event_options,
        **compose_reader_pickups(password),
    )
