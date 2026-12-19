from __future__ import annotations

from contextlib import nullcontext
from pathlib import Path
import sys
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).parents[1] / "scripts"))
import relay_runtime_factory as factory
import return_journal


class RuntimeFactoryTests(unittest.TestCase):
    def test_existing_server_injects_lazy_callback_into_sole_relay_thread(self):
        import os
        import tempfile
        import opencode_external_server as server
        reader = mock.Mock()
        anchor = object()
        with tempfile.TemporaryDirectory() as scratch, \
             mock.patch.dict(os.environ, {"XDG_STATE_HOME": scratch}, clear=False), \
             mock.patch.object(server, "_read_shared_password", return_value="fixture-secret"), \
             mock.patch.object(server, "_find_opencode", return_value="fixture-opencode"), \
             mock.patch.object(server, "_server_log_path", return_value=Path(scratch) / "log"), \
             mock.patch.object(server, "create_runtime_reader", return_value=reader) as create, \
             mock.patch.object(server, "create_native_anchor_reader", return_value=anchor) as native, \
             mock.patch.object(server.threading, "Thread") as thread, \
             mock.patch.object(server.subprocess, "run", return_value=mock.Mock(returncode=0)) as run:
            self.assertEqual(server.main(), 0)
            native.assert_called_once_with()
            self.assertEqual(thread.call_count, 2)
            relay_call = thread.call_args_list[1]
            self.assertIs(relay_call.kwargs["target"], server.run_relay_forever)
            self.assertEqual(relay_call.kwargs["kwargs"], {"native_anchor_reader": anchor})
            self.assertEqual(create.call_args.args[0], "fixture-secret")
            self.assertEqual(run.call_count, 1)
            reader.shutdown.assert_called_once_with()
            reader.server_close.assert_called_once_with()

    def test_native_callback_is_lazy_and_keeps_exact_identity_and_deadline(self):
        import os
        with mock.patch.dict(os.environ, {"CODEX_HOME": "C:/owned/codex"}, clear=True), \
             mock.patch("codex_native_anchor.capture_native_anchor") as capture:
            callback = factory.create_native_anchor_reader()
            capture.assert_not_called()
            deadline = object()
            callback("exact-child", expected_turn_id="exact-turn", deadline_utc=deadline)
            capture.assert_called_once_with(Path("C:/owned/codex"), "exact-child",
                                            expected_turn_id="exact-turn", deadline_utc=deadline)

    def test_native_callback_uses_core_userprofile_default(self):
        import os
        with mock.patch.dict(os.environ, {"USERPROFILE": "C:/owned/user"}, clear=True), \
             mock.patch("codex_native_anchor.capture_native_anchor") as capture:
            callback = factory.create_native_anchor_reader()
            capture.assert_not_called()
            callback("child", expected_turn_id="turn", deadline_utc="deadline")
            self.assertEqual(capture.call_args.args[0], Path("C:/owned/user/.codex"))

    def test_relocated_store_is_fixed_gap_and_zero_capture(self):
        import os
        from codex_native_anchor import NativeAnchorGap
        with mock.patch.dict(os.environ, {"CODEX_HOME": "C:/owned/codex",
                                          "CODEX_SQLITE_HOME": "D:/other"}, clear=True), \
             mock.patch("codex_native_anchor.capture_native_anchor") as capture:
            callback = factory.create_native_anchor_reader()
            with self.assertRaisesRegex(NativeAnchorGap, "native_anchor_store_location"):
                callback("child", expected_turn_id="turn", deadline_utc="deadline")
            capture.assert_not_called()

    def composition(self):
        journal = mock.Mock()
        journal.get_source_lock.side_effect = lambda _source: nullcontext()
        dispatcher = mock.Mock()
        dispatcher._journal = journal
        with mock.patch("return_journal.production_dispatcher", return_value=dispatcher), \
             mock.patch("source_pickup.SourcePickup") as source_cls, \
             mock.patch("opencode_pickup.OpenCodePickup") as open_cls:
            values = factory.compose_reader_pickups("fixture-secret")
            callback = source_cls.call_args.kwargs["on_manual_resolution"]
            self.assertIs(source_cls.call_args.kwargs["journal"], journal)
            self.assertIs(open_cls.call_args.kwargs["dispatcher"], dispatcher)
            self.assertIs(values["dispatcher"], dispatcher)
            journal.update_source_wake.assert_not_called()
            dispatcher._submit_source_notice.assert_not_called()
        return journal, dispatcher, callback

    def test_construct_uses_one_journal_and_submits_zero(self):
        self.composition()

    def test_resolution_no_fresh_plan_submits_zero(self):
        journal, dispatcher, callback = self.composition()
        journal.update_source_wake.return_value = None
        self.assertEqual(callback("source"), {"fresh_delta_count": 0, "notice_id": None})
        dispatcher._submit_source_notice.assert_not_called()

    def test_resolution_passes_exact_persisted_plan_once(self):
        journal, dispatcher, callback = self.composition()
        plan = {"notice_id": "notice-fixture", "receipts": [{"job_id": "a"}, {"job_id": "b"}]}
        journal.update_source_wake.return_value = plan
        dispatcher._submit_source_notice.return_value = "queued"
        result = callback("source")
        journal.update_source_wake.assert_called_once_with("source", "prepare_notice")
        dispatcher._submit_source_notice.assert_called_once_with(plan)
        self.assertEqual(result["fresh_delta_count"], 2)
        self.assertEqual(result["notice_id"], "notice-fixture")

    def test_persistence_failure_has_zero_submission(self):
        journal, dispatcher, callback = self.composition()
        journal.update_source_wake.side_effect = OSError("fixture-write")
        with self.assertRaises(OSError):
            callback("source")
        dispatcher._submit_source_notice.assert_not_called()

    def test_reader_receives_only_shared_injections(self):
        values = {"dispatcher": object(), "source_pickup": object(), "opencode_pickup": object()}
        handler = mock.Mock()
        mika = object()
        with mock.patch.object(factory, "compose_reader_pickups", return_value=values), \
             mock.patch("codex_reader_server.create_codex_reader_server") as create, \
             mock.patch.dict("sys.modules", {"petcrew_shared_mcp": None}):
            factory.create_runtime_reader("fixture-secret", handler, mika_intake=mika)
            create.assert_called_once()
            args, kwargs = create.call_args
            self.assertEqual(args, ("fixture-secret", handler))
            self.assertEqual(kwargs.pop("petcrew_mcp_handler", None).__name__, "dispatch_petcrew")
            self.assertEqual(kwargs, {"mika_intake": mika, **values})

    def test_production_activation_uses_shared_journal_and_existing_provider_set(self):
        journal = mock.Mock()
        with mock.patch.object(return_journal, "_PRODUCTION_DISPATCHER", None), \
             mock.patch.object(return_journal, "get_journal", return_value=journal), \
             mock.patch.object(return_journal, "ReturnDispatcher") as dispatcher:
            return_journal.production_dispatcher()
            self.assertIs(dispatcher.call_args.args[0], journal)
            self.assertIs(dispatcher.call_args.kwargs["coalesced_queue"], True)
            self.assertEqual(dispatcher.call_args.kwargs["monitor_pickup_providers"], {"codex", "opencode"})

    def test_real_shared_journal_batch_read_accept_reload_keeps_one_notice(self):
        # Reuse the existing owned journal/binding/queue fixtures. Only external
        # IO is injected: actual factory, SourcePickup, dispatcher, HMAC and
        # journal persistence compose through the same production interfaces.
        import test_coalesced_dispatcher as fixture_module
        import relay_providers

        fixture = fixture_module.CoalescedDispatcherTests(
            "test_frozen_two_fresh_results_have_one_queue_notice"
        )
        fixture.setUp()
        self.addCleanup(fixture.doCleanups)
        source = fixture_module.SOURCE
        first, second = fixture.event(41), fixture.event(42)
        exact_reads = []

        def exact_reader(workspace, session, completion, *, phase):
            exact_reads.append((workspace, session, completion, phase))
            return {"assistant_message": {
                "id": "msg_" + completion[-8:], "role": "assistant",
                "text": "owned exact fixture " + completion,
            }}

        with mock.patch("return_journal.production_dispatcher", return_value=fixture.engine), \
             mock.patch.object(relay_providers, "validate", side_effect=fixture.providers.validate), \
             mock.patch.object(relay_providers, "complete", side_effect=fixture.providers.complete), \
             mock.patch("opencode_bridge.read_exact_completion", side_effect=exact_reader):
            adapters = factory.compose_reader_pickups("owned-fixture-secret")
            fixture.engine.process_event(first)
            fixture.engine.process_event(second)
            self.assertEqual(len(fixture.calls), 1)
            metadata = fixture.journal.update_source_wake(source, "status")
            notice_id = metadata["notice"]["notice_id"]
            adapters["source_pickup"].consume_notice(source, notice_id)
            listed = adapters["source_pickup"].list_returns(source)
            records = [fixture.record(event) for event in (first, second)]
            self.assertEqual({r["job_id"] for r in listed["returns"]},
                             {r.job_id for r in records})
            self.assertTrue(all(row["read_eligible"] for row in listed["returns"]))
            for record in records:
                args = (source, record.workspace, record.opencode_session_id,
                        record.completion_id)
                read = adapters["opencode_pickup"].read_return(*args)
                self.assertIsNotNone(read["acceptance_token"])
                result = adapters["opencode_pickup"].accept_return(
                    *args, read["acceptance_token"]
                )
                self.assertTrue(result["accepted"])
                duplicate = adapters["opencode_pickup"].accept_return(
                    *args, read["acceptance_token"]
                )
                self.assertTrue(duplicate["already_accepted"])
            self.assertEqual(len(fixture.calls), 1)
            self.assertEqual({entry[2] for entry in exact_reads},
                             {first["completion_id"], second["completion_id"]})
            # The accepted contract closes a consumed notice on source terminal;
            # per-receipt acceptance preserves the busy source's live lease.
            fixture.engine.process_event(fixture.terminal(901))
            reopened = return_journal.ReturnJournal()
            wake = reopened.source_wake_snapshot(source)
            self.assertTrue(all(row["state"] == "acknowledged" for row in wake["receipts"]))
            self.assertEqual(len(wake["notices"]), 1)
            self.assertTrue(wake["notices"][0]["closed"])
            fixture.engine.process_event(first)
            fixture.engine.process_event(second)
            self.assertEqual(len(fixture.calls), 1)

    def test_real_manual_resolution_queues_only_new_unobserved_delta_once(self):
        import test_coalesced_dispatcher as fixture_module
        import desktop_queue
        import relay_providers

        fixture = fixture_module.CoalescedDispatcherTests(
            "test_frozen_two_fresh_results_have_one_queue_notice"
        )
        fixture.setUp()
        self.addCleanup(fixture.doCleanups)
        source = fixture_module.SOURCE

        def uncertain(*args):
            fixture.calls.append(args)
            return desktop_queue.QueueEvidence(spawned=True, error_class="fixture_timeout")

        fixture.runner = uncertain
        with mock.patch("return_journal.production_dispatcher", return_value=fixture.engine), \
             mock.patch.object(relay_providers, "validate", side_effect=fixture.providers.validate):
            adapters = factory.compose_reader_pickups("owned-fixture-secret")
            fixture.engine.process_event(fixture.event(51))
            fixture.engine.process_event(fixture.event(52, "codex"))
            notice = fixture.journal.update_source_wake(source, "status")["notice"]["notice_id"]
            adapters["source_pickup"].consume_notice(source, notice)
            observed = adapters["source_pickup"].list_returns(source)
            # This fresh row arrives after the exact old snapshot was observed.
            fresh = fixture.event(53)
            fixture.engine.process_event(fresh)
            self.assertEqual(len(fixture.calls), 1)
            fixture.runner = fixture.accepted
            result = adapters["source_pickup"].resolve_notice(
                source, notice, observed["resolution_token"]
            )
            self.assertTrue(result["resolved"])
            self.assertFalse(result["callback_error"])
            self.assertEqual(result["fresh_delta_count"], 1)
            self.assertEqual(len(fixture.calls), 2)
            latest = fixture.journal.source_wake_snapshot(source)["notices"][-1]
            self.assertEqual(len(latest["receipts"]), 1)
            self.assertIn(fresh["completion_id"], latest["receipts"][0])
            duplicate = adapters["source_pickup"].resolve_notice(
                source, notice, observed["resolution_token"]
            )
            self.assertTrue(duplicate["duplicate"])
            self.assertEqual(len(fixture.calls), 2)


if __name__ == "__main__":
    unittest.main()
