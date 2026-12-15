import { describe, expect, it } from "vitest";
import { requestTraceGuidance, type RequestTraceProjection } from "./codex-request-guidance";
import { codexPressureGuidance } from "./codex-restart";
import type { CodexPressureResult } from "./hub";

const at = "2026-11-07T12:01:00Z";
const key = "a".repeat(64);
const empty = (): RequestTraceProjection => ({status:"available",gap:false,pending:[],recent_failures:[],network:[]});
const pending = () => ({method:"getAuthStatus",request_key:key,received_at:"2026-11-07T12:00:00Z",
  age_seconds:60,handling_pid:42,connection_id:0,process_key:"pid:42:01234567-89ab-4cde-8fab-0123456789ab",wait_owner_status:"unknown"});
const pressure = (trace: RequestTraceProjection): CodexPressureResult => ({ desktop_pid:10,app_server_pid:42,
  descendant_count:3,direct_child_count:2,runtime_cohort_count:1,direct_child_names:[],recent_signals:[],suspected_thread_ids:[],
  tool_app_server_count:0,orphan_tool_app_server_count:0,orphan_tool_app_server_pids:[],inspected_at:at,rpc_request_evidence:trace,
  rpc_response_evidence:{status:"recent_response",source_status:"available",last_response_at:at,last_method:"thread/list",age_seconds:0}});

describe("specific request diagnostics", () => {
  it("keeps the exact long auth operation beside a fresh unrelated successful list", () => {
    const trace=empty();trace.pending=[pending()];
    const message=codexPressureGuidance(pressure(trace)).message;
    expect(message).toContain("thread/list");expect(message).toContain("getAuthStatus");
    expect(message).toContain("aaaaaaaaaaaa");expect(message).toContain("ожидание 60 с");
    expect(message).toContain("запрос принял PID 42, соединение 0");
    expect(message).toContain("владелец блокировки пока неизвестен");
  });
  it("gives tunnel action for a fresh network error and preserves temporal association", () => {
    const trace=empty();trace.network=[{code:"dns_failure",service:"codex",hostname:"chatgpt.com",occurred_at:at,
      association:"temporal",action:"check_tunnel"}];
    const message=codexPressureGuidance(pressure(trace)).message;
    expect(message).toContain("ошибка DNS (chatgpt.com)");expect(message).toContain("отдельное событие");
    expect(message).toContain("смените туннель");expect(message).not.toContain("Аварийно восстановить Codex");
  });
  it("gives sign-in action for 403/access and keeps generic operation timeout local to its method", () => {
    const trace=empty();trace.network=[{code:"access_denied",service:"codex",occurred_at:at,
      association:"temporal",action:"check_sign_in"}];
    const access=codexPressureGuidance(pressure(trace)).message;
    expect(access).toContain("Проверьте вход");expect(access).not.toContain("смените туннель");
    trace.network=[];trace.recent_failures=[{method:"getAuthStatus",occurred_at:at,code:"request_timeout"}];
    expect(requestTraceGuidance(trace,42,at).action).toBeNull();
    expect(requestTraceGuidance(trace,42,at).text).toContain("Ошибки операций: getAuthStatus");
  });
  it("filters stale, future, foreign-PID, malformed and secret-shaped fields", () => {
    const trace=empty();trace.pending=[{...pending(),handling_pid:99},{...pending(),method:"PRIVATE_SENTINEL"},
      {...pending(),request_key:"TOKEN_SENTINEL"},{...pending(),received_at:"2026-11-08T00:00:00Z"},
      {...pending(),age_seconds:9999}];
    trace.network=[{code:"dns_failure",service:"SECRET_SENTINEL",hostname:"TOKEN_SENTINEL",occurred_at:"2026-11-06T00:00:00Z",association:"temporal",action:"check_tunnel"},
      {code:"connection_failure",service:"codex",hostname:"TOKEN_SENTINEL",occurred_at:at,association:"temporal",action:"check_tunnel"}];
    const result=requestTraceGuidance(trace,42,at);
    expect(result.text).not.toContain("SENTINEL");expect(result.text).not.toContain("PID 99");
    expect(result.text).not.toContain("Длительные запросы");
    trace.network[1].occurred_at="2026-11-08T00:00:00Z";
    expect(requestTraceGuidance(trace,42,at).action).toBeNull();
  });
  it("chooses the latest actionable network evidence", () => {
    const trace=empty();trace.network=[
      {code:"dns_failure",service:"codex",occurred_at:"2026-11-07T12:00:00Z",association:"temporal",action:"check_tunnel"},
      {code:"access_denied",service:"codex",occurred_at:at,association:"temporal",action:"check_sign_in"},
    ];
    expect(requestTraceGuidance(trace,42,at).action).toBe("check_sign_in");
    trace.network[0].occurred_at=at;trace.network[1].occurred_at="2026-11-07T12:00:00Z";
    expect(requestTraceGuidance(trace,42,at).action).toBe("check_tunnel");
  });
  it("reports partial capture and limits displayed requests", () => {
    const trace=empty();trace.gap=true;trace.pending=Array.from({length:8},()=>pending());
    const result=requestTraceGuidance(trace,42,at);
    expect(result.text).toContain("доступна частично");expect(result.text.match(/ID aaaa/g)).toHaveLength(3);
  });
});
