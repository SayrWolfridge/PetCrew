import { describe, it, expect } from 'vitest';
import { formatAuthRecovery, formatAuthRecoveryError, requestAuthRecovery } from './codex-auth-recovery';
import type { AuthRecoveryResult } from './hub';
const result = (status: AuthRecoveryResult['status']): AuthRecoveryResult => ({status,desktop_pid:1,previous_server_pid:2,replacement_server_pid:null,snapshot_path:null,remaining_tool_descendants:0,detail:'internal detail'});
describe('targeted auth recovery UI contract', () => {
  it('cancellation leaves the command and start callback untouched', async () => {
    let calls=0; expect(await requestAuthRecovery(()=>false,async()=>{calls++;return result('healthy');},()=>calls++)).toBeNull(); expect(calls).toBe(0);
  });
  it('confirmation starts exactly one native call', async () => {
    const events:string[]=[];
    const actual=await requestAuthRecovery(message=>{expect(message).toContain('Текущие ходы могут прерваться');return true;},async()=>{events.push('invoke');return result('healthy');},()=>events.push('start'));
    expect(events).toEqual(['start','invoke']); expect(actual?.status).toBe('healthy');
  });
  it('separates replacement from confirmed auth and retains exact evidence', () => {
    const pending=formatAuthRecovery({...result('replacement_awaiting_auth'),replacement_server_pid:3,snapshot_path:'C:\\diagnostics\\snapshot.json',remaining_tool_descendants:7});
    expect(pending).toContain('Ожидается свежий ответ авторизации');expect(pending).toContain('новый App Server: 3');expect(pending).toContain('snapshot.json');expect(pending).toContain('процессы: 7');
    expect(formatAuthRecovery(result('replacement_auth_confirmed'))).toContain('ответил на проверку авторизации');
    expect(pending).not.toContain('internal detail');expect(pending).not.toContain('replacement_awaiting_auth');
  });
  it('asks for one ordinary message and gives the operator the Desktop fallback', () => {
    const message = formatAuthRecovery({
      ...result('awaiting_user_message'),
      snapshot_path: 'C:/diagnostics/snapshot.json',
      remaining_tool_descendants: null,
    });
    expect(message).toContain('Отправьте «продолжай» один раз');
    expect(message).toContain('закройте и снова откройте приложение');
    expect(message).toContain('C:/diagnostics/snapshot.json');
  });

  it.each(['healthy','evidence_incomplete','replacement_missing','desktop_identity_changed'] as const)('localizes %s', status => {
    const text=formatAuthRecovery(result(status));expect(text).not.toContain('internal detail');expect(text).not.toContain(status);expect(text).toContain('Desktop PID: 1');
  });
  it.each(['healthy','evidence_incomplete'] as const)('shows saved preflight snapshot for %s', status => {
    expect(formatAuthRecovery({...result(status),snapshot_path:'C:\\diagnostics\\preflight.json'})).toContain('preflight.json');
  });
  it('localizes bounded/identity/overlap failures', () => {
    expect(formatAuthRecoveryError('identity query timed out')).toContain('превысила');expect(formatAuthRecoveryError('birth changed')).toContain('принадлежность');expect(formatAuthRecoveryError('already running')).toContain('уже выполняется');
  });
});
