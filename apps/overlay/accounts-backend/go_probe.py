"""Read OpenCode Go's official usage endpoint with the existing provider credential."""
import hashlib
import json
import os
from pathlib import Path
import urllib.request
from quota_engine import percent, utc_now

class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs): return None

def collect_go():
    root=Path(os.environ.get('XDG_DATA_HOME') or (Path.home()/'.local/share'))
    auth=json.loads((root/'opencode/auth.json').read_text(encoding='utf-8'))
    profile=auth.get('opencode-go') or {}
    key=profile.get('key')
    if not isinstance(key,str) or not key: raise RuntimeError('Go credential unavailable')
    request=urllib.request.Request('https://opencode.ai/zen/go/v1/usage',headers={
        'Authorization':'Bearer '+key,'User-Agent':'PetCrew-Quota-Monitor/0.1','Accept':'application/json'})
    with urllib.request.build_opener(NoRedirect).open(request,timeout=12) as response:
        data=json.loads(response.read(128*1024))
    windows=[]
    for name,minutes,label in [('rolling',300,'5 часов'),('weekly',10080,'Неделя'),('monthly',None,'Месяц')]:
        source=data.get('usage',{}).get(name)
        if not isinstance(source,dict): continue
        used=percent(source.get('percent'))
        reset=source.get('resetsAt')
        if isinstance(reset,str):
            import datetime as dt
            try:
                parsed=dt.datetime.fromisoformat(reset.replace('Z','+00:00'))
                reset=parsed.astimezone(dt.timezone.utc).isoformat().replace('+00:00','Z') if parsed.tzinfo else None
            except ValueError: reset=None
        else: reset=None
        windows.append({'label':label,'used_percent':used,'remaining_percent':None if used is None else max(0,min(100,100-used)),
            'window_minutes':minutes,'resets_at':reset})
    if not windows: raise ValueError('Go usage schema missing')
    identity=hashlib.sha256(key.encode()).hexdigest()[:16]
    return [{'id':'go:'+identity,'service':'OpenCode Go','account':'Подключение OpenCode Go','label':'OpenCode',
        'plan':'','source':'opencode-go','observed_at':utc_now(),'error_code':None,'windows':windows}]

if __name__=='__main__': print(json.dumps(collect_go(),ensure_ascii=False))
