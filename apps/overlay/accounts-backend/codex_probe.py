"""Bounded official JSON-RPC account reads; stdout contains only selected metadata."""
import json
import queue
import subprocess
import threading
import time
import os
from pathlib import Path

def executable():
    base = Path(os.environ['APPDATA']) / 'npm/node_modules/@openai/codex'
    candidates = list(base.glob('node_modules/@openai/codex-win32-x64/vendor/*/bin/codex.exe'))
    candidates += list(base.glob('vendor/*/bin/codex.exe'))
    if len(candidates) != 1:
        raise RuntimeError('Codex executable unavailable')
    return str(candidates[0])

def read_account(proxy=False):
    command = [executable(), 'app-server'] + (['proxy'] if proxy else ['--listen', 'stdio://'])
    proc = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, encoding='utf-8', creationflags=getattr(subprocess, 'CREATE_NO_WINDOW', 0))
    messages = queue.Queue()
    def consume():
        for line in proc.stdout:
            try: messages.put(json.loads(line))
            except ValueError: pass
        messages.put(None)
    threading.Thread(target=consume, daemon=True).start()
    deadline = time.monotonic() + 20
    def send(value):
        proc.stdin.write(json.dumps(value) + '\n'); proc.stdin.flush()
    def rpc(i, method, params=None):
        send({'id': i, 'method': method, **({'params': params} if params is not None else {})})
        while True:
            value = messages.get(timeout=max(.1, deadline-time.monotonic()))
            if value is None: raise RuntimeError('Codex connection closed')
            if value.get('id') == i:
                if 'error' in value: raise RuntimeError('Codex account read failed')
                return value['result']
            if 'id' in value and 'method' in value:
                send({'id': value['id'], 'error': {'code': -32601, 'message': 'Read-only client'}})
    try:
        rpc(1, 'initialize', {'clientInfo': {'name':'petcrew_quota_monitor','title':'PetCrew Quotas','version':'0.1.0'}, 'capabilities': {'experimentalApi':True}})
        send({'method':'initialized'})
        before = rpc(2, 'account/read', {'refreshToken':False})
        quota = rpc(3, 'account/rateLimits/read')
        after = rpc(4, 'account/read', {'refreshToken':False})
        if before.get('account') != after.get('account'): raise RuntimeError('Account changed during quota read')
        return {'account': before.get('account'), 'quota': quota}
    finally:
        if proc.poll() is None: proc.terminate()
        try: proc.wait(timeout=3)
        except subprocess.TimeoutExpired: proc.kill(); proc.wait(timeout=3)

if __name__ == '__main__':
    import sys
    result = read_account(proxy='--proxy' in sys.argv)
    print(json.dumps(result, ensure_ascii=False))
