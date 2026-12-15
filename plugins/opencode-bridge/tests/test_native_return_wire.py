"""C05 wire fixtures: only temporary custody; no real DB, service or task."""
from datetime import datetime, timezone, timedelta
import hashlib
import io
import json
from pathlib import Path
from types import SimpleNamespace
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "petcrew" / "scripts"))
import codex_relay as relay
import opencode_relay as stream
from codex_native_anchor import NativeAnchorGap
import relay_providers as providers
import petcrew_bridge as hook
import desktop_queue

NATIVE_CORE_READ = relay._native_core_read

CHILD = "11111111-1111-7111-8111-111111111111"
PARENT = "22222222-2222-7222-8222-222222222222"
ROOT = "33333333-3333-7333-8333-333333333333"
TURN = "native-turn-1"


class NativeWire(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.directory = Path(self.temp.name)
        self.clock = datetime.now(timezone.utc)
        self.consumer = dict(schema_version=1, capability="codex_native_start_v1",
                             consumer_lease_id="a"*32, core_epoch="b"*32, consumer_credential="c"*64)
        self.envelope = dict(schema_version=1, capability="codex_native_start_v1",
            start_id=hashlib.sha256(f"native-start\0{CHILD}\0{TURN}".encode()).hexdigest(),
            attempt_id="d"*32, proof_id="e"*64, core_epoch="b"*32, consumer_lease_id="a"*32,
            child_thread_id=CHILD, parent_thread_id=PARENT, root_session_id=ROOT, child_turn_id=TURN,
            child_session=relay._opaque_thread_id(CHILD), parent_session=relay._opaque_thread_id(PARENT),
            workspace=str(self.directory), after_cursor=7, request_nonce="f"*32,
            verified_at=self.clock.isoformat(), lease_expires_at=(self.clock+timedelta(seconds=1.5)).isoformat())
        self.proofs = {}
        self.calls = []
        self.anchor = dict(turn_id=TURN, turn_status="inProgress", item_hashes={"inherited-item":"0"*64})
        self.addCleanup(patch.stopall)
        patch.object(relay, "relay_dir", return_value=self.directory/"relay").start()
        patch.object(relay, "_native_core_read", side_effect=lambda key, **_kwargs:self.proofs.get(key)).start()

    def ack(self, proposal):
        # The actual Core protocol predicates are tested in native Rust fixtures.
        # This fixture supplies authenticated durable admission for Python consumers.
        self.calls.append(proposal)
        self.clock += timedelta(milliseconds=1)
        result = dict(proposal, status="acknowledged", ack_id="1"*64,
                      admitted_at=self.clock.isoformat(),
                      verified_at=self.envelope["verified_at"],
                      lease_expires_at=self.envelope["lease_expires_at"])
        self.proofs[proposal["start_id"]] = result
        return result

    def enroll(self, **kwargs):
        return relay.enroll_native(self.envelope, self.consumer, ack_sender=kwargs.pop("ack_sender",self.ack),
            readback=lambda key:self.proofs.get(key), anchor_reader=lambda _,**kwargs:self.anchor,
            now=lambda:self.clock, **kwargs)

    def binding(self):
        return relay._read_binding(relay._opaque_thread_id(CHILD))

    def event(self, **kwargs):
        return dict(provider="codex", session_id=relay._opaque_thread_id(CHILD),
            agent_id="turn:"+hashlib.sha256(TURN.encode()).hexdigest(), cursor=8,
            completion_id="completion:"+"2"*64, phase="completed",
            completed_at=(self.clock+timedelta(milliseconds=10)).isoformat(), **kwargs)

    def test_immediate_terminal_exact_native_claim_once(self):
        self.assertIsNotNone(self.enroll())
        binding = self.binding()
        self.assertTrue(relay._completion_is_current(self.event(), binding))
        self.assertIsNotNone(providers.lookup_event(self.event()))
        self.assertIsNotNone(relay._claim_completion(self.event(),binding["binding_id"]))
        self.assertIsNone(relay._claim_completion(self.event(),binding["binding_id"]))
        self.assertIsNone(providers.lookup_event(self.event()))

    def test_duplicate_start_keeps_generation(self):
        first = self.enroll(); binding = self.binding()
        self.assertEqual(first,self.enroll())
        self.assertEqual(binding["binding_id"],self.binding()["binding_id"])
        self.assertEqual(1,len(self.calls))

    def test_nested_child_returns_direct_parent(self):
        self.assertIsNotNone(self.enroll())
        self.assertEqual(PARENT,self.binding()["source_codex_thread_id"])
        self.assertEqual(ROOT,self.binding()["native_proposal"]["root_session_id"])

    def test_deadline_equality_has_zero_preparation(self):
        self.clock += timedelta(seconds=1.5)
        self.assertIsNone(self.enroll())
        self.assertIsNone(self.binding()); self.assertEqual([],self.calls)

    def test_late_durable_write_cannot_send_ack(self):
        original = relay._native_durable_write
        def slow(path,payload):
            original(path,payload)
            self.clock += timedelta(seconds=2)
        with patch.object(relay,"_native_durable_write",side_effect=slow):
            self.assertIsNone(self.enroll())
        self.assertEqual([],self.calls); self.assertIsNone(self.binding())
        staged=json.loads(relay._native_stage_path(relay._opaque_thread_id(CHILD)).read_text(encoding="utf-8"))
        self.assertEqual("expired",staged["reason"])

    def test_wrong_envelope_identity_lease_epoch_turn_digest(self):
        for key,value in (("consumer_lease_id","9"*32),("core_epoch","9"*32),("child_session",relay._opaque_thread_id(ROOT)),
                          ("parent_session",relay._opaque_thread_id(ROOT)),("request_nonce","BAD"),("start_id","9"*64)):
            with self.subTest(key=key):
                previous=self.envelope[key]; self.envelope[key]=value
                self.assertIsNone(self.enroll()); self.envelope[key]=previous
        self.assertIsNone(self.binding())

    def test_wrong_ack_nonce_lease_epoch_turn_generation(self):
        for key in ("request_nonce","consumer_lease_id","core_epoch","child_turn_id","binding_id","proof_id","parent_thread_id"):
            with self.subTest(key=key):
                self.assertIsNone(self.enroll(ack_sender=lambda p,k=key:dict(self.ack(p),**{k:"wrong"})))
                self.proofs.clear()
                self.assertIsNone(self.binding())

    def test_pending_missing_ack_preserves_manual_binding(self):
        previous,_,_=relay.register_binding(CHILD,PARENT,str(self.directory),"manual-1",0,
                                             {"turn_id":None,"item_hashes":{}})
        self.assertIsNone(self.enroll(ack_sender=lambda _:None))
        self.assertEqual(previous,self.binding())
        stage=json.loads(relay._native_stage_path(relay._opaque_thread_id(CHILD)).read_text(encoding="utf-8"))
        self.assertFalse(relay.native_proof_valid(stage["binding"],self.event()))

    def test_other_existing_parent_is_preserved(self):
        previous,_,_=relay.register_binding(CHILD,ROOT,str(self.directory),"manual-1",0,{"turn_id":None,"item_hashes":{}})
        self.assertIsNone(self.enroll()); self.assertEqual(previous,self.binding()); self.assertEqual([],self.calls)

    def test_terminal_before_ack_and_empty_unknown_baseline(self):
        for anchor in ({"turn_id":TURN,"turn_status":"completed","item_hashes":{}},
                       {"turn_id":None,"turn_status":None,"item_hashes":{}},
                       {"turn_id":"wrong","turn_status":"inProgress","item_hashes":{}}):
            self.anchor=anchor; self.assertIsNone(self.enroll())
        self.assertEqual([],self.calls); self.assertIsNone(self.binding())

    def test_fresh_active_empty_and_inherited_hash_baselines(self):
        self.anchor["item_hashes"]={}
        self.assertIsNotNone(self.enroll())
        self.assertEqual({"turn_id":TURN,"item_hashes":{}},self.binding()["baseline_anchor"])

    def test_lost_ack_exact_readback(self):
        def lost(proposal):
            self.ack(proposal); raise OSError("response lost")
        self.assertIsNotNone(self.enroll(ack_sender=lost)); self.assertTrue(relay.native_proof_valid(self.binding(),self.event()))

    def test_core_commit_then_crash_before_observation_recovers_after_deadline(self):
        def crash_before_observation(proposal):
            self.ack(proposal)
            raise KeyboardInterrupt("simulated process death")
        with self.assertRaises(KeyboardInterrupt):
            self.enroll(ack_sender=crash_before_observation)
        staged=json.loads(relay._native_stage_path(relay._opaque_thread_id(CHILD)).read_text(encoding="utf-8"))
        self.assertEqual("pending",staged["binding"]["native_ack_state"])
        self.assertFalse(relay.native_proof_valid(staged["binding"],self.event()))
        self.clock += timedelta(seconds=2)
        binding=self.binding()
        self.assertIsNotNone(binding)
        self.assertTrue(relay.native_proof_valid(binding,self.event()))

    def test_timely_core_commit_observed_after_deadline_recovers(self):
        def late(proposal):
            result=self.ack(proposal)
            self.clock += timedelta(seconds=2)
            return result
        self.assertIsNotNone(self.enroll(ack_sender=late))
        self.assertTrue(relay.native_proof_valid(self.binding(),self.event()))

    def test_postdeadline_core_commit_has_zero_authority(self):
        def late_commit(proposal):
            self.clock += timedelta(seconds=2)
            return self.ack(proposal)
        self.assertIsNone(self.enroll(ack_sender=late_commit))
        self.assertIsNone(self.binding())

    def test_pending_stage_missing_unpublished_or_mismatched_proof_stays_zero(self):
        def crash(proposal):
            raise KeyboardInterrupt("before Core commit")
        with self.assertRaises(KeyboardInterrupt): self.enroll(ack_sender=crash)
        staged=json.loads(relay._native_stage_path(relay._opaque_thread_id(CHILD)).read_text(encoding="utf-8"))
        proposal=staged["binding"]["native_proposal"]
        self.assertIsNone(self.binding())
        valid=self.ack(proposal)
        # Core pending/failed tombstone/lease-loss/epoch-change paths expose no
        # acknowledged proof. Private candidate bytes have zero readback authority.
        for key,value in (("status","pending"),("status","closed"),("consumer_lease_id","9"*32),
                          ("core_epoch","9"*32),("baseline_digest","9"*64),("binding_id","9"*32),
                          ("lease_expires_at",(self.clock+timedelta(seconds=4)).isoformat())):
            self.proofs[proposal["start_id"]]=dict(valid,**{key:value})
            self.assertIsNone(self.binding())
        self.proofs.clear()
        self.assertIsNone(self.binding())

    def test_expired_stage_never_reopens_with_later_proof(self):
        self.assertIsNone(self.enroll(ack_sender=lambda _:None))
        path=relay._native_stage_path(relay._opaque_thread_id(CHILD))
        staged=json.loads(path.read_text(encoding="utf-8"))
        self.ack(staged["binding"]["native_proposal"])
        staged["reason"]="expired"
        relay._native_durable_write(path,staged)
        self.assertIsNone(self.binding())

    def test_unavailable_reader_gap_preserves_sse_and_starts_zero_processes(self):
        with patch.object(relay,"capture_thread_anchor") as capture, patch.object(relay.subprocess,"Popen") as spawn:
            with self.assertRaisesRegex(relay.NativeCapabilityGap,"native_baseline_unavailable"):
                relay.enroll_native(self.envelope,self.consumer,ack_sender=self.ack,now=lambda:self.clock)
            with patch.object(stream,"_append_log") as log:
                self.assertEqual(self.consumer,stream._native_stream_event("native_start",self.envelope,self.consumer,("http://127.0.0.1:9","secret")))
            log.assert_called_once()
            event, fields = log.call_args.args[0], log.call_args.kwargs
            self.assertEqual("native_capability_gap", event)
            self.assertEqual("native_baseline_unavailable", fields["reason"])
            self.assertEqual(self.envelope["start_id"], fields["start_id"])
            self.assertGreaterEqual(fields["elapsed_ms"], 0)
            self.assertLessEqual(fields["elapsed_ms"], 60000)
            self.assertGreaterEqual(fields["queue_delay_ms"], 0)
            self.assertLessEqual(fields["queue_delay_ms"], 60000)
            capture.assert_not_called();spawn.assert_not_called()
        self.assertIsNone(self.binding())

    def test_anchor_gap_reason_reaches_safe_stream_diagnostic(self):
        def fail_anchor(*_args, **_kwargs):
            raise NativeAnchorGap("native_anchor_deadline")
        with patch.object(stream, "_append_log") as log:
            with patch.object(stream.time, "monotonic", side_effect=[1.0, 3.0]):
                self.assertEqual(self.consumer, stream._native_stream_event(
                    "native_start", self.envelope, self.consumer,
                    ("http://127.0.0.1:9", "secret"), anchor_reader=fail_anchor))
        log.assert_called_once()
        event, fields = log.call_args.args[0], log.call_args.kwargs
        self.assertEqual("native_capability_gap", event)
        self.assertEqual("native_anchor_deadline", fields["reason"])
        self.assertEqual(self.envelope["start_id"], fields["start_id"])
        self.assertEqual(2000, fields["elapsed_ms"])
        self.assertEqual(0, fields["queue_delay_ms"])

    def test_untrusted_anchor_gap_text_is_not_logged(self):
        def fail_anchor(*_args, **_kwargs):
            raise NativeAnchorGap("secret prompt text")
        with patch.object(stream, "_append_log") as log:
            self.assertEqual(self.consumer, stream._native_stream_event(
                "native_start", self.envelope, self.consumer,
                ("http://127.0.0.1:9", "secret"), anchor_reader=fail_anchor))
        fields = log.call_args.kwargs
        self.assertEqual("native_anchor_unavailable", fields["reason"])
        self.assertNotIn("secret", json.dumps(fields))

    def test_early_admission_rejection_is_reported_with_safe_start_id(self):
        rejected = dict(self.envelope, request_nonce="invalid")
        with patch.object(stream, "_append_log") as log:
            self.assertEqual(self.consumer, stream._native_stream_event(
                "native_start", rejected, self.consumer, ("http://127.0.0.1:9", "secret")))
        log.assert_called_once()
        event, fields = log.call_args.args[0], log.call_args.kwargs
        self.assertEqual("native_capability_gap", event)
        self.assertEqual("native_start_metadata_invalid", fields["reason"])
        self.assertEqual(rejected["start_id"], fields["start_id"])
        self.assertLessEqual(fields["elapsed_ms"], 60000)
        self.assertEqual({"reason", "elapsed_ms", "elapsed_capped", "queue_delay_ms",
                          "queue_delay_capped", "start_id"}, set(fields))

    def test_duplicate_start_without_current_proof_is_reported(self):
        self.assertIsNotNone(self.enroll())
        self.proofs.clear()
        with patch.object(stream, "_append_log") as log:
            self.assertEqual(self.consumer, stream._native_stream_event(
                "native_start", self.envelope, self.consumer,
                ("http://127.0.0.1:9", "secret")))
        log.assert_called_once()
        self.assertEqual("native_start_existing_proof_unavailable",
                         log.call_args.kwargs["reason"])
        self.assertEqual(self.envelope["start_id"], log.call_args.kwargs["start_id"])

    def test_timing_diagnostic_is_finitely_capped_and_marks_capping(self):
        rejected = dict(self.envelope, request_nonce="invalid")
        with patch.object(stream, "_append_log") as log:
            with patch.object(stream.time, "monotonic", side_effect=[0.0, 61.0]):
                stream._native_stream_event("native_start", rejected, self.consumer,
                                            ("http://127.0.0.1:9", "secret"))
        fields = log.call_args.kwargs
        self.assertEqual(60000, fields["elapsed_ms"])
        self.assertTrue(fields["elapsed_capped"])
        self.assertFalse(fields["queue_delay_capped"])

    def test_provider_claim_and_presend_recheck_after_core_proof_loss(self):
        self.enroll(); meta=providers.lookup_event(self.event())
        job=SimpleNamespace(**meta)
        self.assertTrue(providers.validate(job));self.assertTrue(providers.claim(job))
        self.assertTrue(providers.validate(job))
        self.proofs.clear()
        self.assertFalse(providers.validate(job));self.assertFalse(providers.claim(job))
        with self.assertRaises(ValueError):providers.prompt(job)

    def test_queue_off_pause_preserves_exact_monitor_manual_receipt(self):
        self.enroll(); binding=self.binding()
        config=self.directory/"desktop-queue.json"
        executable=self.directory/"codex.exe";executable.touch()
        enabled=dict(schema_version=1,enabled=True,codex_executable=str(executable),
                     source_task_ids=[],paused_source_task_ids=[],all_bound_sources=True)
        for delta in (dict(enabled=False),dict(paused_source_task_ids=[PARENT])):
            relay._native_durable_write(config,dict(enabled,**delta))
            self.assertIsNone(desktop_queue.config_for_source(PARENT,config))
            self.assertIsNotNone(providers.lookup_event(self.event()))
            self.assertEqual(binding["binding_id"],self.binding()["binding_id"])

    def test_blocked_native_callback_keeps_existing_completion_pool_available(self):
        import threading
        entered=threading.Event();release=threading.Event();completed=threading.Event()
        def blocked(*args,**kwargs):
            entered.set();release.wait(2)
        with patch.object(stream,"_native_stream_event",side_effect=blocked):
            dispatcher=stream._CompletionDispatcher(handler=lambda _:completed.set() or "handled",cursor_writer=lambda _:None,max_workers=2)
            try:
                dispatcher.submit_native(self.envelope,self.consumer,("http://127.0.0.1:9","secret"))
                self.assertTrue(entered.wait(1))
                dispatcher.submit(self.event());self.assertTrue(completed.wait(1))
            finally:
                release.set();dispatcher.close()

    def test_native_queue_delay_is_distinguished_from_anchor_work(self):
        entered = threading.Event(); release = threading.Event(); logged = threading.Event()
        records = []
        def blocked(_record):
            entered.set(); release.wait(2); return "handled"
        def record_log(event, **fields):
            records.append((event, fields)); logged.set()
        # Keep the real worker and queue, but make both intervals deterministic.
        clock = SimpleNamespace(now=1.0)
        clock.monotonic = lambda: clock.now
        def fail_anchor(*_args, **_kwargs):
            clock.now += .007
            raise NativeAnchorGap("native_anchor_turn")
        dispatcher = stream._CompletionDispatcher(handler=blocked, max_workers=1)
        try:
            dispatcher.submit({"cursor": None})
            self.assertTrue(entered.wait(1))
            with patch.object(stream, "_append_log", side_effect=record_log), patch.object(stream, "time", clock):
                dispatcher.submit_native(self.envelope, self.consumer,
                    ("http://127.0.0.1:9", "secret"), anchor_reader=fail_anchor)
                clock.now += .030
                release.set()
                self.assertTrue(logged.wait(2))
        finally:
            release.set(); dispatcher.close()
        self.assertEqual(1, len(records))
        event, fields = records[0]
        self.assertEqual("native_capability_gap", event)
        self.assertEqual("native_anchor_turn", fields["reason"])
        self.assertEqual(self.envelope["start_id"], fields["start_id"])
        self.assertEqual(fields["queue_delay_ms"], 30)
        self.assertEqual(fields["elapsed_ms"], 37)

    def test_crash_after_core_ack_before_binding_promotes_exact_stage(self):
        original=relay._native_durable_write
        def crash(path,payload):
            if path==relay._binding_path(CHILD): raise OSError("simulated crash")
            original(path,payload)
        with patch.object(relay,"_native_durable_write",side_effect=crash):
            self.assertIsNone(self.enroll())
        binding=self.binding()
        self.assertIsNotNone(binding); self.assertTrue(relay.native_proof_valid(binding,self.event()))

    def test_reload_missing_core_proof_has_zero_claim_authority(self):
        self.enroll(); binding=self.binding(); self.proofs.clear()
        self.assertFalse(relay._completion_is_current(self.event(),binding))
        self.assertIsNone(providers.lookup_event(self.event()))

    def test_acknowledged_core_read_can_exceed_enrollment_timeout_but_mismatch_fails_closed(self):
        self.enroll()
        binding = self.binding()
        proof = self.proofs[binding["native_proposal"]["start_id"]]
        response_body = [json.dumps(proof).encode()]
        requests = []
        delay = .35

        class CoreHandler(BaseHTTPRequestHandler):
            def do_GET(inner_self):
                requests.append(inner_self.path)
                time.sleep(delay)
                body = response_body[0]
                inner_self.send_response(200)
                inner_self.send_header("Content-Length", str(len(body)))
                inner_self.end_headers()
                inner_self.wfile.write(body)

            def log_message(self, *_args):
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), CoreHandler)
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        self.addCleanup(lambda: (server.shutdown(), worker.join(2), server.server_close()))
        active_stream = sys.modules["opencode_relay"]
        with patch.object(active_stream, "_petcrew_discover", return_value=(f"http://127.0.0.1:{server.server_port}", "test-secret")), \
             patch.object(relay, "_native_core_read", NATIVE_CORE_READ):
            started = time.monotonic()
            self.assertTrue(relay.native_proof_valid(binding, self.event()))
            # Keep the witness beyond the old250ms budget while allowing
            # Windows timer granularity around the requested350ms delay.
            self.assertGreaterEqual(time.monotonic() - started, .30)
            response_body[0] = json.dumps(dict(proof, ack_id="9" * 64)).encode()
            self.assertFalse(relay.native_proof_valid(binding, self.event()))
        self.assertEqual([f"/v1/codex/native-start/{binding['native_proposal']['start_id']}"] * 2, requests)

    def test_recovery_wrong_generation_preserves_new_manual_owner(self):
        self.assertIsNone(self.enroll(ack_sender=lambda p:None))
        staged=json.loads(relay._native_stage_path(relay._opaque_thread_id(CHILD)).read_text(encoding="utf-8"))
        self.ack(staged["binding"]["native_proposal"])
        manual,_,_=relay.register_binding(CHILD,PARENT,str(self.directory),"new-manual",9,{"turn_id":None,"item_hashes":{}})
        self.assertEqual(manual,self.binding())

    def test_wrong_terminal_turn_and_completion_before_prepare(self):
        self.enroll(); binding=self.binding(); event=self.event()
        event["agent_id"]="turn:"+"0"*64
        self.assertIsNone(providers.lookup_event(event))
        event=self.event();event["completed_at"]=(self.clock-timedelta(seconds=1)).isoformat()
        self.assertIsNone(providers.lookup_event(event))

    def test_stream_uses_same_connection_and_secret_in_header_only(self):
        self.assertEqual(self.consumer,stream._native_stream_event("native_consumer",self.consumer,None,("http://127.0.0.1:9","secret")))
        with patch.object(relay,"enroll_native",return_value=None) as enroll:
            self.assertEqual(self.consumer,stream._native_stream_event("native_start",self.envelope,self.consumer,("http://127.0.0.1:9","secret")))
        self.assertEqual(1,enroll.call_count)
        with patch.object(stream.urllib.request,"urlopen") as send:
            send.return_value.__enter__.return_value.status=200
            send.return_value.__enter__.return_value.read.return_value=b'{"status":"acknowledged"}'
            stream._native_http("/v1/codex/native-start/ack",{},"c"*64,connection=("http://127.0.0.1:9","secret"))
        self.assertEqual(.25,send.call_args.kwargs["timeout"])
        request=send.call_args.args[0]
        self.assertNotIn("secret",request.full_url); self.assertNotIn("c"*64,request.full_url)
        self.assertEqual("c"*64,request.get_header("X-petcrew-native-consumer"))

    def test_hook_waits_correlated_ack_and_keeps_stdout_empty(self):
        payload=dict(hook_event_name="SubagentStart",agent_id=CHILD,session_id=ROOT,turn_id=TURN)
        def fake_send(req,timeout):
            request=json.loads(req.data); self.assertEqual(1.75,timeout)
            response=unittest.mock.MagicMock()
            response.__enter__.return_value.status=200
            response.__enter__.return_value.read.return_value=json.dumps(dict(request,status="acknowledged",binding_id="1"*32,ack_id="2"*64,start_id=self.envelope["start_id"])).encode()
            return response
        with patch.object(hook,"discover_connection",return_value=("http://127.0.0.1:9","secret")),patch.object(hook,"urlopen",side_effect=fake_send):
            self.assertTrue(hook.enroll_native_start(payload))
        output=io.StringIO()
        with patch.object(hook,"enroll_native_start",return_value=False),patch.object(hook,"persist_registry_event"),patch.object(hook,"post_event"),patch("sys.stdout",output):
            self.assertEqual(0,hook.run_hook(io.StringIO(json.dumps(payload))))
        self.assertEqual("",output.getvalue())


if __name__ == "__main__":
    unittest.main()
