"""Normal hook / provider snapshot registry concurrency regression tests."""
import importlib.util
import json
from io import StringIO
from pathlib import Path
import sys
import subprocess
import tempfile
import threading
import types
import queue
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location('petcrew_bridge_cas', Path(__file__).parents[1]/'scripts'/'petcrew_bridge.py')
bridge = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(bridge)
OBS_SPEC = importlib.util.spec_from_file_location('parent_approval_observer', Path(__file__).parents[1]/'scripts'/'codex_approval_status.py')
observer = importlib.util.module_from_spec(OBS_SPEC)
OBS_SPEC.loader.exec_module(observer)


class RegistryCASTests(unittest.TestCase):
    def event(self, phase):
        return bridge.make_event('session:opaque', 'turn:opaque', 'agent.activity', {'phase':phase, 'current_action':'Работает'})

    def read(self, root):
        files = list((root / bridge.REGISTRY_FOLDER).glob('*.json'))
        self.assertEqual(len(files), 1)
        return json.loads(files[0].read_text(encoding='utf-8'))

    def test_exact_baseline_updates_then_duplicate_is_rejected(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            baseline = self.event('waiting_approval')
            working = self.event('working')
            self.assertTrue(bridge.persist_registry_event(baseline, root))
            self.assertTrue(bridge.persist_registry_event(working, root, expected_event_id=baseline['event_id']))
            self.assertFalse(bridge.persist_registry_event(working, root, expected_event_id=baseline['event_id']))
            self.assertEqual(self.read(root), working)

    def test_later_request_or_terminal_wins_over_snapshot(self):
        for phase in ('waiting_approval', 'completed', 'failed'):
            with self.subTest(phase=phase), tempfile.TemporaryDirectory() as folder:
                root = Path(folder)
                old = self.event('waiting_approval')
                current = self.event(phase)
                self.assertTrue(bridge.persist_registry_event(old, root))
                self.assertTrue(bridge.persist_registry_event(current, root))
                self.assertFalse(bridge.persist_registry_event(self.event('working'), root, expected_event_id=old['event_id']))
                self.assertEqual(self.read(root), current)

    def test_concurrent_snapshot_writers_only_one_claims_baseline(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            old = self.event('waiting_approval')
            self.assertTrue(bridge.persist_registry_event(old, root))
            results = []
            barrier = threading.Barrier(2)
            def writer():
                barrier.wait()
                results.append(bridge.persist_registry_event(self.event('working'), root, expected_event_id=old['event_id']))
            threads = [threading.Thread(target=writer) for _ in range(2)]
            for thread in threads: thread.start()
            for thread in threads: thread.join(timeout=2)
            self.assertEqual(sorted(results), [False, True])
            self.assertEqual(self.read(root)['payload']['phase'], 'working')

    def test_missing_baseline_preserves_empty_registry(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            self.assertFalse(bridge.persist_registry_event(self.event('working'), root, expected_event_id='absent'))
            self.assertEqual(list((root / bridge.REGISTRY_FOLDER).glob('*.json')), [])

    def test_existing_lock_times_out_fail_soft(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            old = self.event('waiting_approval')
            self.assertTrue(bridge.persist_registry_event(old, root))
            bridge._registry_thread_lock.acquire()
            try:
                self.assertFalse(bridge.persist_registry_event(self.event('working'), root, expected_event_id=old['event_id']))
            finally:
                bridge._registry_thread_lock.release()
            self.assertEqual(self.read(root), old)

    def test_os_lock_blocks_a_separate_normal_hook_process(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            old = self.event('waiting_approval')
            self.assertTrue(bridge.persist_registry_event(old, root))
            path = next((root / bridge.REGISTRY_FOLDER).glob('*.json'))
            code = (
                'import importlib.util, pathlib; '
                f's=importlib.util.spec_from_file_location("cas_child",{str(Path(bridge.__file__))!r}); '
                'm=importlib.util.module_from_spec(s); s.loader.exec_module(m); '
                f'e=m.make_event("session:opaque","turn:opaque","agent.activity",{{"phase":"working"}}); '
                f'print(m.persist_registry_event(e,pathlib.Path({str(root)!r}),expected_event_id={old["event_id"]!r}))'
            )
            with bridge._registry_write_lock(path) as locked:
                self.assertTrue(locked)
                child = subprocess.run([sys.executable,'-B','-c',code], capture_output=True,text=True,timeout=5)
                self.assertEqual(child.returncode,0,child.stderr)
                self.assertEqual(child.stdout.strip(),'False')
            self.assertEqual(self.read(root),old)
            child = subprocess.run([sys.executable,'-B','-c',code],capture_output=True,text=True,timeout=5)
            self.assertEqual(child.returncode,0,child.stderr)
            self.assertEqual(child.stdout.strip(),'True')

    def test_permission_hook_starts_observation_after_normal_delivery(self):
        order = []
        fake = types.SimpleNamespace(register_permission_watch=lambda payload,event: order.append('watch'))
        raw = {'hook_event_name':'PermissionRequest','session_id':'22222222-2222-4222-8222-222222222222','turn_id':'33333333-3333-4333-8333-333333333333'}
        with patch.dict(sys.modules, {'codex_approval_status':fake}), patch.object(bridge,'persist_registry_event',side_effect=lambda event:order.append('persist')), patch.object(bridge,'post_event',side_effect=lambda event:order.append('post')):
            self.assertEqual(bridge.run_hook(StringIO(json.dumps(raw))), 0)
        self.assertEqual(order, ['persist','post','watch'])


class ObserverLifecycleTests(unittest.TestCase):
    def test_successive_bounded_responses_can_exceed_lifetime_two_mib(self):
        class Stream:
            def __init__(self): self.q = queue.Queue()
            def readline(self, limit): return self.q.get(timeout=2)
        class Sink:
            def __init__(self, stream): self.stream=stream; self.pending=None; self.count=0
            def write(self, value): self.pending=json.loads(value)
            def flush(self):
                self.count+=1
                self.stream.q.put(json.dumps({'jsonrpc':'2.0','id':self.pending['id'],'result':{'padding':'x'*800000}}).encode()+b'\n')
                if self.count==3:self.stream.q.put(b'')
        stream=Stream(); process=types.SimpleNamespace(stdout=stream,stdin=Sink(stream))
        client=observer.MCPStdio(process)
        for _ in range(3):
            self.assertIsNotNone(client.request('tools/list',{}))

    def test_source_failure_exits_observer_without_sleep_retry(self):
        with tempfile.TemporaryDirectory() as folder:
            root=Path(folder); watches=root/'approval-watch'; watches.mkdir()
            watch=watches/'owned.json'
            watch.write_text(json.dumps({'version':1,'session_id':'session:opaque','agent_id':'turn:opaque'}),encoding='utf-8')
            child=types.SimpleNamespace(stdin=types.SimpleNamespace(close=lambda:None))
            state={'running':True,'terminated':0}
            child.poll=lambda:None if state['running'] else 0
            def terminate():state['running']=False;state['terminated']+=1
            child.terminate=terminate;child.wait=lambda timeout:0;child.kill=lambda:None
            sleeps=[]
            with patch.object(observer,'_launch_mcp',return_value=(child,object())), patch.object(observer,'_initialize',return_value=True), patch.object(observer,'_observe_cycle',return_value=None) as cycle:
                self.assertEqual(observer.observe(root,admission=(Path('node'),Path('server')),sleep=sleeps.append,max_cycles=3),0)
            self.assertEqual(cycle.call_count,1)
            self.assertEqual(sleeps,[])
            self.assertEqual(state['terminated'],1)
            self.assertTrue(watch.is_file())

    def test_old_watch_retirement_preserves_new_request_generation(self):
        with tempfile.TemporaryDirectory() as folder:
            target=Path(folder)/'watch.json'
            old={'request_event_id':'old','sequence':1}
            current={'request_event_id':'new','sequence':2}
            target.write_text(json.dumps(current),encoding='utf-8')
            self.assertFalse(observer._retire(target,old))
            self.assertEqual(json.loads(target.read_text(encoding='utf-8')),current)


if __name__ == '__main__':
    unittest.main()
