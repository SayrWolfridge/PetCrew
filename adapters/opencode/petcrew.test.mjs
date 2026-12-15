import assert from "node:assert/strict"
import { createHash } from "node:crypto"
import { mkdtemp, mkdir, rm, writeFile } from "node:fs/promises"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { test } from "node:test"
import * as pluginModule from "./petcrew.js"
import { PetCrewPlugin } from "./petcrew.js"

const { __test } = PetCrewPlugin

test("exports exactly one OpenCode plugin function", () => {
  assert.deepEqual(Object.keys(pluginModule), ["PetCrewPlugin"])
  assert.equal(typeof PetCrewPlugin, "function")
})

test("plugin initialization never waits for the server-backed bootstrap", async () => {
  const never = new Promise(() => {})
  const initialized = PetCrewPlugin({
    directory: "C:\\Demo\\PetCrew",
    client: { session: { list: () => never } },
  })
  const hooks = await Promise.race([
    initialized,
    new Promise((_, reject) => setTimeout(() => reject(new Error("plugin init blocked")), 100)),
  ])
  assert.equal(typeof hooks.event, "function")
  assert.equal(typeof hooks.dispose, "function")
  await hooks.dispose()
})

function event(type, properties) {
  return { event: { type, properties } }
}

function completedAssistant(sessionID, id = "msg-assistant", parentID = "msg-user") {
  return event("message.updated", {
    info: {
      id,
      sessionID,
      role: "assistant",
      parentID,
      finish: "stop",
      time: {
        created: Date.parse("2026-07-19T18:00:01.000Z"),
        completed: Date.parse("2026-07-19T18:00:02.000Z"),
      },
    },
  })
}

function harness() {
  const sent = []
  let tick = 0
  const now = () => new Date(Date.UTC(2026, 6, 19, 18, 0, tick++))
  const mapper = __test.makeMapper({ directory: "C:\\Demo\\PetCrew" }, async (value) => sent.push(value), now)
  return { sent, mapper }
}

function harnessWithClient(client) {
  const sent = []
  let tick = 0
  const now = () => new Date(Date.UTC(2026, 6, 19, 18, 0, tick++))
  const mapper = __test.makeMapper({ directory: "C:\\Demo\\PetCrew", client }, async (value) => sent.push(value), now)
  return { sent, mapper }
}

function registryEventPath(root, identity) {
  const key = ["opencode", identity.session_id, identity.agent_id].join("\0")
  return join(root, "agent-registry", `${createHash("sha256").update(key).digest("hex")}.json`)
}

function cachedAgent(identity, overrides = {}) {
  return {
    key: `opencode:${identity.agent_id}`,
    provider: "opencode",
    session_id: identity.session_id,
    agent_id: identity.agent_id,
    parent_agent_id: null,
    project: "Кэш-проект",
    task: "Кэш-задача",
    phase: "working",
    progress: { kind: "indeterminate", source: "unavailable" },
    current_action: "Проверяет результат",
    started_at: "2026-07-19T17:45:00.000Z",
    result: null,
    unread: false,
    last_sequence: 7,
    updated_at: "2026-07-19T17:50:00.000Z",
    ...overrides,
  }
}

test("redacts sensitive titles and keeps the display project path empty", () => {
  assert.equal(__test.cleanText("api_key=secret", "Задача OpenCode", 120), "Задача OpenCode")
  assert.deepEqual(__test.projectFromDirectory("C:\\Demo\\PetCrew"), {
    id: __test.opaqueId("c:\\demo\\petcrew", "project:"),
    name: "PetCrew",
    path: null,
  })
})

test("adds only a valid local project navigation target", async () => {
  assert.deepEqual(__test.navigationFromDirectory("C:\\Demo\\PetCrew"), {
    kind: "provider",
    label: "Открыть проект в OpenCode",
    target: "C:\\Demo\\PetCrew",
  })
  assert.equal(__test.navigationFromDirectory(""), null)
  assert.equal(__test.navigationFromDirectory("C:\\secret=token"), null)

  const { sent, mapper } = harness()
  mapper.remember({ id: "root", title: "Задача", directory: "C:\\Demo\\PetCrew" })
  await mapper.processEvent(event("session.status", { sessionID: "root", status: { type: "busy" } }))
  assert.deepEqual(sent[0].payload.navigation, {
    kind: "provider",
    label: "Открыть проект в OpenCode",
    target: "C:\\Demo\\PetCrew",
  })
  assert.equal(sent[0].payload.project.path, null)
})

test("maps a working turn, permission, resolution, and completion", async () => {
  const { sent, mapper } = harness()
  await mapper.processEvent(event("session.created", { info: { id: "ses-root", title: "Проверить отчёт", directory: "C:\\Demo\\PetCrew" } }))
  await mapper.processEvent(event("session.status", { sessionID: "ses-root", status: { type: "busy" } }))
  await mapper.processEvent(event("message.updated", {
    info: {
      id: "msg-user",
      sessionID: "ses-root",
      role: "user",
      time: { created: Date.parse("2026-07-19T18:00:00.000Z") },
    },
  }))
  await mapper.processEvent(event("permission.asked", { sessionID: "ses-root", permission: "bash", patterns: ["secret command"] }))
  await mapper.processEvent(event("permission.replied", { sessionID: "ses-root", reply: "once" }))
  await mapper.processEvent(completedAssistant("ses-root"))
  await mapper.processEvent(event("session.idle", { sessionID: "ses-root" }))

  assert.deepEqual(sent.map((item) => item.event_type), [
    "agent.started",
    "agent.attention_requested",
    "agent.attention_resolved",
    "agent.completed",
  ])
  assert.equal(sent[1].payload.attention.kind, "approval")
  assert.equal(sent[3].payload.result.unread, true)
  assert.equal(JSON.stringify(sent).includes("secret command"), false)
})

test("reuses the root card identity for a new turn in the same conversation", async () => {
  const { sent, mapper } = harness()
  mapper.remember({ id: "ses-root", title: "Задача", directory: "C:\\Demo\\PetCrew" })
  await mapper.processEvent(event("session.status", { sessionID: "ses-root", status: { type: "busy" } }))
  await mapper.processEvent(completedAssistant("ses-root", "msg-first", "msg-user-first"))
  await mapper.processEvent(event("session.idle", { sessionID: "ses-root" }))
  await mapper.processEvent(event("session.status", { sessionID: "ses-root", status: { type: "busy" } }))
  assert.equal(sent[0].agent_id, sent[2].agent_id)
  assert.equal(sent[0].session_id, sent[2].session_id)
  assert.notEqual(sent[0].payload.started_at, sent[2].payload.started_at)
})

test("maps child sessions to the active parent card", async () => {
  const { sent, mapper } = harness()
  mapper.remember({ id: "root", title: "Главная", directory: "C:\\Demo\\PetCrew" })
  mapper.remember({ id: "child", parentID: "root", title: "Помощник", directory: "C:\\Demo\\PetCrew" })
  await mapper.processEvent(event("session.status", { sessionID: "root", status: { type: "busy" } }))
  await mapper.processEvent(event("session.status", { sessionID: "child", status: { type: "busy" } }))
  assert.equal(sent[1].parent_agent_id, sent[0].agent_id)
  assert.equal(sent[1].session_id, sent[0].session_id)
  assert.notEqual(sent[1].agent_id, sent[0].agent_id)
})

test("uses explicit todo counts without retaining todo text", async () => {
  const { sent, mapper } = harness()
  mapper.remember({ id: "root", title: "Задача", directory: "C:\\Demo\\PetCrew" })
  await mapper.processEvent(event("todo.updated", {
    sessionID: "root",
    todos: [
      { content: "private first step", status: "completed" },
      { content: "private second step", status: "in_progress" },
    ],
  }))
  assert.deepEqual(sent[0].payload.progress, {
    kind: "steps",
    current: 1,
    total: 2,
    label: "План: 1 из 2",
    source: "explicit",
  })
  assert.equal(JSON.stringify(sent).includes("private"), false)
})

test("maps provider diff to counters without retaining file names or patches", async () => {
  const { sent, mapper } = harness()
  mapper.remember({ id: "root", title: "Задача", directory: "C:\\Demo\\PetCrew" })
  await mapper.processEvent(event("session.diff", {
    sessionID: "root",
    diff: [
      { file: "private-a.txt", additions: 160, deletions: 0, patch: "secret-a" },
      { file: "private-b.txt", additions: 4, deletions: 2, patch: "secret-b" },
    ],
  }))
  assert.deepEqual(sent[0].payload.change_summary, {
    files: 2,
    additions: 164,
    deletions: 2,
    source: "provider",
  })
  assert.equal(JSON.stringify(sent).includes("private-a"), false)
  assert.equal(JSON.stringify(sent).includes("secret-a"), false)
})

test("omits malformed provider diff instead of inventing counters", async () => {
  const { sent, mapper } = harness()
  mapper.remember({ id: "root", title: "Задача", directory: "C:\\Demo\\PetCrew" })
  await mapper.processEvent(event("session.diff", {
    sessionID: "root",
    diff: [{ additions: 4, deletions: -1 }],
  }))
  assert.equal(sent.length, 0)
})

test("fetches final SDK diff before completion and keeps counters on the terminal event", async () => {
  const calls = []
  const { sent, mapper } = harnessWithClient({ session: {
    diff: async (options) => {
      calls.push(options)
      return { data: [{ file: "private.md", additions: 101, deletions: 0, patch: "private patch" }] }
    },
  } })
  mapper.remember({ id: "root", title: "Задача", directory: "C:\\Demo\\PetCrew" })
  await mapper.processEvent(event("session.status", { sessionID: "root", status: { type: "busy" } }))
  await mapper.processEvent(completedAssistant("root"))
  await mapper.processEvent(event("session.idle", { sessionID: "root" }))

  assert.deepEqual(calls, [{ path: { id: "root" } }])
  assert.equal(sent[1].event_type, "agent.completed")
  assert.deepEqual(sent[1].payload.change_summary, {
    files: 1,
    additions: 101,
    deletions: 0,
    source: "provider",
  })
  assert.equal(JSON.stringify(sent).includes("private.md"), false)
  assert.equal(JSON.stringify(sent).includes("private patch"), false)
})

test("final diff failure never blocks completion", async () => {
  const { sent, mapper } = harnessWithClient({ session: {
    diff: async () => { throw new Error("local server unavailable") },
  } })
  mapper.remember({ id: "root", title: "Задача", directory: "C:\\Demo\\PetCrew" })
  await mapper.processEvent(event("session.status", { sessionID: "root", status: { type: "busy" } }))
  await mapper.processEvent(completedAssistant("root"))
  await mapper.processEvent(event("session.idle", { sessionID: "root" }))
  assert.equal(sent[1].event_type, "agent.completed")
})

test("completes once when assistant metadata arrives after idle", async () => {
  const { sent, mapper } = harness()
  mapper.remember({ id: "root", title: "Задача", directory: "C:\\Demo\\PetCrew" })
  await mapper.processEvent(event("session.status", { sessionID: "root", status: { type: "busy" } }))
  await mapper.processEvent(event("message.updated", {
    info: {
      id: "msg-user-only",
      sessionID: "root",
      role: "user",
      time: { created: Date.parse("2026-07-19T18:00:00.000Z") },
    },
  }))
  await mapper.processEvent(event("session.idle", { sessionID: "root" }))

  assert.deepEqual(sent.map((item) => item.event_type), ["agent.started", "agent.discovered"])
  assert.equal(sent[1].payload.phase, "idle")

  await mapper.processEvent(completedAssistant("root", "msg-assistant-late", "msg-user-only"))
  assert.deepEqual(sent.map((item) => item.event_type), [
    "agent.started",
    "agent.discovered",
    "agent.completed",
  ])

  await mapper.processEvent(completedAssistant("root", "msg-assistant-late", "msg-user-only"))
  assert.deepEqual(sent.map((item) => item.event_type), [
    "agent.started",
    "agent.discovered",
    "agent.completed",
  ])
})

test("projects a nonterminal idle card when live idle arrives without a receipt", async () => {
  const { sent, mapper } = harness()
  mapper.remember({ id: "root", title: "Задача", directory: "C:\\Demo\\PetCrew" })
  await mapper.processEvent(event("session.status", { sessionID: "root", status: { type: "busy" } }))
  await mapper.processEvent(event("message.updated", {
    info: {
      id: "msg-user-idle",
      sessionID: "root",
      role: "user",
      time: { created: Date.parse("2026-07-19T18:00:00.000Z") },
    },
  }))
  await mapper.processEvent(event("session.status", { sessionID: "root", status: { type: "idle" } }))

  assert.deepEqual(sent.map((item) => item.event_type), ["agent.started", "agent.discovered"])
  const idle = sent[1]
  assert.equal(idle.payload.phase, "idle")
  assert.equal(idle.payload.result, undefined)
  assert.equal(idle.payload.attention, undefined)
  assert.equal(idle.payload.current_action, "Сессия приостановлена в OpenCode")
  assert.equal(idle.agent_id, sent[0].agent_id)
  assert.equal(idle.session_id, sent[0].session_id)
  assert.equal(idle.payload.started_at, sent[0].payload.started_at)
  assert.deepEqual(idle.payload.project, sent[0].payload.project)
  assert.equal(idle.payload.task.title, "Задача")
  assert.equal(JSON.stringify(idle).includes("msg-user-idle"), false)

  await mapper.processEvent(completedAssistant("root", "msg-assistant-after-idle", "msg-user-idle"))
  assert.deepEqual(sent.map((item) => item.event_type), [
    "agent.started",
    "agent.discovered",
    "agent.completed",
  ])
})

test("repeated idle does not emit duplicate idle cards", async () => {
  const { sent, mapper } = harness()
  mapper.remember({ id: "root", title: "Задача", directory: "C:\\Demo\\PetCrew" })
  await mapper.processEvent(event("session.status", { sessionID: "root", status: { type: "busy" } }))
  await mapper.processEvent(event("session.idle", { sessionID: "root" }))
  await mapper.processEvent(event("session.idle", { sessionID: "root" }))
  await mapper.processEvent(event("session.status", { sessionID: "root", status: { type: "idle" } }))

  assert.deepEqual(sent.map((item) => item.event_type), ["agent.started", "agent.discovered"])
  assert.equal(sent[1].payload.phase, "idle")
})

test("renewed busy after idle restores working and invalidates the pending idle receipt", async () => {
  const { sent, mapper } = harness()
  mapper.remember({ id: "root", title: "Задача", directory: "C:\\Demo\\PetCrew" })
  await mapper.processEvent(event("session.status", { sessionID: "root", status: { type: "busy" } }))
  await mapper.processEvent(event("message.updated", {
    info: {
      id: "msg-user-renewed",
      sessionID: "root",
      role: "user",
      time: { created: Date.parse("2026-07-19T18:00:00.000Z") },
    },
  }))
  await mapper.processEvent(event("session.idle", { sessionID: "root" }))
  await mapper.processEvent(event("session.status", { sessionID: "root", status: { type: "busy" } }))

  assert.deepEqual(sent.map((item) => item.event_type), [
    "agent.started",
    "agent.discovered",
    "agent.started",
  ])
  assert.equal(sent[1].payload.phase, "idle")
  assert.equal(sent[2].payload.phase, "working")
  assert.equal(sent[2].agent_id, sent[0].agent_id)

  await mapper.processEvent(completedAssistant("root", "msg-assistant-renewed", "msg-user-renewed"))
  assert.equal(sent.length, 3, "pending idle receipt was invalidated by renewed busy")

  await mapper.processEvent(event("session.idle", { sessionID: "root" }))
  assert.deepEqual(sent.map((item) => item.event_type), [
    "agent.started",
    "agent.discovered",
    "agent.started",
    "agent.completed",
  ])
})

test("real attention phase survives idle without completion proof", async () => {
  const { sent, mapper } = harness()
  mapper.remember({ id: "root", title: "Задача", directory: "C:\\Demo\\PetCrew" })
  await mapper.processEvent(event("session.status", { sessionID: "root", status: { type: "busy" } }))
  await mapper.processEvent(event("permission.asked", { sessionID: "root", permission: "bash", patterns: ["x"] }))
  await mapper.processEvent(event("session.idle", { sessionID: "root" }))

  assert.deepEqual(sent.map((item) => item.event_type), [
    "agent.started",
    "agent.attention_requested",
  ])
  assert.equal(sent[1].payload.phase, "waiting_approval")
  assert.equal(sent[1].payload.attention.kind, "approval")

  await mapper.processEvent(event("message.updated", {
    info: {
      id: "msg-user-attention",
      sessionID: "root",
      role: "user",
      time: { created: Date.parse("2026-07-19T18:00:00.000Z") },
    },
  }))
  await mapper.processEvent(completedAssistant("root", "msg-assistant-attention", "msg-user-attention"))
  assert.deepEqual(sent.map((item) => item.event_type), [
    "agent.started",
    "agent.attention_requested",
  ])

  await mapper.processEvent(event("session.idle", { sessionID: "root" }))
  assert.deepEqual(sent.map((item) => item.event_type), [
    "agent.started",
    "agent.attention_requested",
    "agent.completed",
  ])
})

test("idle is never fabricated for a session without an active turn", async () => {
  const { sent, mapper } = harness()
  mapper.remember({ id: "root", title: "Задача", directory: "C:\\Demo\\PetCrew" })
  await mapper.processEvent(event("session.idle", { sessionID: "root" }))
  await mapper.processEvent(event("session.status", { sessionID: "root", status: { type: "idle" } }))
  assert.equal(sent.length, 0)
})

test("startup recovery without a receipt stays inert without an exact retained working record", async () => {
  const { sent, mapper } = harness()
  await mapper.bootstrap({ session: {
    list: async () => ({ data: [
      { id: "idle-live", title: "Без ответа", directory: "C:\\Demo\\PetCrew", time: { updated: 2 } },
    ] }),
    status: async () => ({ data: {} }),
    messages: async () => ({
      data: [
        {
          info: {
            id: "msg-user-recovery",
            sessionID: "idle-live",
            role: "user",
            time: { created: Date.parse("2026-07-19T17:50:00.000Z") },
          },
          parts: [{ type: "text", text: "must stay ignored" }],
        },
      ],
    }),
  } })

  assert.equal(sent.length, 0, "default recoverActiveRoot must stay inert")
})

test("startup recovery without a receipt emits idle for an exact retained working record", async () => {
  const sent = []
  const now = () => new Date("2026-07-19T18:00:00.000Z")
  const mapper = __test.makeMapper(
    { directory: "C:\\Demo\\PetCrew" },
    async (value) => sent.push(value),
    now,
    async (sessionID) => (sessionID === "idle-live"
      ? { startedAt: "2026-07-19T17:45:00.000Z" }
      : null),
  )
  await mapper.bootstrap({ session: {
    list: async () => ({ data: [
      { id: "idle-live", title: "Без ответа", directory: "C:\\Demo\\PetCrew", time: { updated: 2 } },
    ] }),
    status: async () => ({ data: {} }),
    messages: async () => ({
      data: [
        {
          info: {
            id: "msg-user-recovery",
            sessionID: "idle-live",
            role: "user",
            time: { created: Date.parse("2026-07-19T17:50:00.000Z") },
          },
          parts: [{ type: "text", text: "must stay ignored" }],
        },
      ],
    }),
  } })

  assert.equal(sent.length, 1)
  assert.equal(sent[0].event_type, "agent.discovered")
  assert.equal(sent[0].payload.phase, "idle")
  assert.equal(sent[0].payload.result, undefined)
  assert.equal(sent[0].payload.attention, undefined)
  assert.equal(sent[0].agent_id, __test.stableRootIdentity("idle-live").agent_id)
  assert.equal(sent[0].payload.started_at, "2026-07-19T17:45:00.000Z")
  assert.equal(sent[0].payload.current_action, "Сессия приостановлена в OpenCode")
  assert.equal(JSON.stringify(sent).includes("must stay ignored"), false)
})

test("failed or malformed status responses create no fabricated idle or terminal event", async () => {
  const failing = __test.makeMapper(
    { directory: "C:\\Demo\\PetCrew" },
    async () => {},
    () => new Date("2026-07-19T18:00:00.000Z"),
    async () => ({ startedAt: "2026-07-19T17:45:00.000Z" }),
  )
  await failing.bootstrap({ session: {
    list: async () => ({ data: [{ id: "idle-live", title: "X", directory: "C:\\Demo\\PetCrew" }] }),
    status: async () => { throw new Error("status unavailable") },
  } })

  for (const malformed of [null, "ok", 42, [], { bad: null }, { bad: { type: "unknown" } }]) {
    const sent = []
    const mapper = __test.makeMapper(
      { directory: "C:\\Demo\\PetCrew" },
      async (value) => sent.push(value),
      () => new Date("2026-07-19T18:00:00.000Z"),
      async () => ({ startedAt: "2026-07-19T17:45:00.000Z" }),
    )
    await mapper.bootstrap({ session: {
      list: async () => ({ data: [{ id: "idle-live", title: "X", directory: "C:\\Demo\\PetCrew" }] }),
      status: async () => malformed,
    } })
    assert.equal(sent.length, 0, `malformed status ${JSON.stringify(malformed)} fabricated events`)
  }
})

test("a pending idle cannot close a newer user turn", async () => {
  const { sent, mapper } = harness()
  mapper.remember({ id: "root", title: "Задача", directory: "C:\\Demo\\PetCrew" })
  await mapper.processEvent(event("session.status", { sessionID: "root", status: { type: "busy" } }))
  await mapper.processEvent(event("message.updated", {
    info: {
      id: "msg-user-old",
      sessionID: "root",
      role: "user",
      time: { created: Date.parse("2026-07-19T18:00:00.000Z") },
    },
  }))
  await mapper.processEvent(event("session.idle", { sessionID: "root" }))
  await mapper.processEvent(event("message.updated", {
    info: {
      id: "msg-user-new",
      sessionID: "root",
      role: "user",
      time: { created: Date.parse("2026-07-19T18:00:03.000Z") },
    },
  }))
  await mapper.processEvent(completedAssistant("root", "msg-assistant-old", "msg-user-old"))

  assert.deepEqual(sent.map((item) => item.event_type), ["agent.started", "agent.discovered"])
  assert.equal(sent[1].payload.phase, "idle")
})

test("a completed assistant message creates one deterministic terminal receipt", async () => {
  const first = harness()
  const second = harness()
  for (const { mapper } of [first, second]) {
    mapper.remember({ id: "root", title: "Задача", directory: "C:\\Demo\\PetCrew" })
    await mapper.processEvent(event("session.status", { sessionID: "root", status: { type: "busy" } }))
    await mapper.processEvent(event("message.updated", {
      info: {
        id: "msg-user-stable",
        sessionID: "root",
        role: "user",
        time: { created: Date.parse("2026-07-19T18:00:00.000Z") },
      },
    }))
    await mapper.processEvent(completedAssistant("root", "msg-assistant-stable", "msg-user-stable"))
    await mapper.processEvent(event("session.idle", { sessionID: "root" }))
  }

  assert.equal(first.sent[1].event_type, "agent.completed")
  assert.equal(first.sent[1].event_id, second.sent[1].event_id)
  assert.match(first.sent[1].event_id, /^terminal:[0-9a-f]{64}$/)
  assert.equal(JSON.stringify(first.sent).includes("msg-assistant-stable"), false)
})

test("an assistant completed for an older user message cannot close the current turn", async () => {
  const { sent, mapper } = harness()
  mapper.remember({ id: "root", title: "Задача", directory: "C:\\Demo\\PetCrew" })
  await mapper.processEvent(event("session.status", { sessionID: "root", status: { type: "busy" } }))
  await mapper.processEvent(event("message.updated", {
    info: {
      id: "msg-current-user",
      sessionID: "root",
      role: "user",
      time: { created: Date.parse("2026-07-19T18:00:00.000Z") },
    },
  }))
  await mapper.processEvent(completedAssistant("root", "msg-old-assistant", "msg-old-user"))
  await mapper.processEvent(event("session.idle", { sessionID: "root" }))

  assert.deepEqual(sent.map((item) => item.event_type), ["agent.started", "agent.discovered"])
  assert.equal(sent[1].payload.phase, "idle")
})

test("does not surface historical idle sessions during bootstrap", async () => {
  const { sent, mapper } = harness()
  await mapper.bootstrap({ session: {
    list: async () => ({ data: [{ id: "old", title: "Старая", directory: "C:\\Old" }] }),
    status: async () => ({ data: { old: { type: "idle" } } }),
  } })
  assert.equal(sent.length, 0)
})

test("recovers only currently busy sessions through the official client", async () => {
  const sent = []
  const now = () => new Date("2026-07-19T18:00:00.000Z")
  const mapper = __test.makeMapper(
    { directory: "C:\\Demo\\PetCrew" },
    async (value) => sent.push(value),
    now,
  )
  await mapper.bootstrap({ session: {
    list: async () => ({ data: [
      { id: "busy", title: "Работа", directory: "C:\\Demo\\A" },
      { id: "idle", title: "История", directory: "C:\\Demo\\B" },
    ] }),
    status: async () => ({ data: { busy: { type: "busy" }, idle: { type: "idle" } } }),
  } })
  assert.equal(sent.length, 1)
  assert.equal(sent[0].event_type, "agent.started")
  assert.equal(sent[0].payload.task.title, "Работа")
})

test("repairs one missed CLI completion from a fresh persisted working root", async () => {
  const sent = []
  const listCalls = []
  const now = () => new Date("2026-07-19T18:00:00.000Z")
  const recovered = []
  const mapper = __test.makeMapper(
    { directory: "C:\\Demo\\PetCrew" },
    async (value) => sent.push(value),
    now,
    async (sessionID) => {
      recovered.push(sessionID)
      return sessionID === "idle-live"
        ? { startedAt: "2026-07-19T17:45:00.000Z" }
        : null
    },
  )
  await mapper.bootstrap({ session: {
    list: async (parameters) => {
      listCalls.push(parameters)
      return { data: [
        { id: "idle-live", title: "CLI завершён", directory: "C:\\Demo\\PetCrew", time: { updated: 2 } },
        { id: "idle-history", title: "Старая история", directory: "C:\\Demo\\PetCrew", time: { updated: 1 } },
      ] }
    },
    status: async () => ({ data: {} }),
    messages: async ({ path }) => ({
      data: path.id === "idle-live"
        ? [
            {
              info: {
                id: "msg-user-recovered",
                sessionID: "idle-live",
                role: "user",
                time: { created: Date.parse("2026-07-19T17:50:00.000Z") },
              },
              parts: [{ type: "text", text: "must stay ignored" }],
            },
            {
              info: {
                id: "msg-assistant-recovered",
                sessionID: "idle-live",
                role: "assistant",
                parentID: "msg-user-recovered",
                finish: "stop",
                time: {
                  created: Date.parse("2026-07-19T17:55:00.000Z"),
                  completed: Date.parse("2026-07-19T17:59:00.000Z"),
                },
              },
              parts: [{ type: "text", text: "must stay ignored" }],
            },
          ]
        : [],
    }),
  } })

  assert.deepEqual(listCalls, [{
    url: "/experimental/session",
    query: { directory: "", roots: true, limit: 200 },
  }])
  assert.deepEqual(recovered, ["idle-live", "idle-history"])
  assert.equal(sent.length, 1)
  assert.equal(sent[0].event_type, "agent.completed")
  assert.equal(sent[0].agent_id, __test.stableRootIdentity("idle-live").agent_id)
  assert.equal(sent[0].payload.started_at, "2026-07-19T17:45:00.000Z")
  assert.equal(sent[0].payload.result.summary, "Закончил работу")
})

test("accepts only a fresh sanitized working root for CLI completion recovery", () => {
  const now = () => new Date("2026-07-19T18:00:00.000Z")
  const identity = __test.stableRootIdentity("ses-live")
  const active = {
    protocol_version: "1.0",
    provider: "opencode",
    session_id: identity.session_id,
    agent_id: identity.agent_id,
    parent_agent_id: null,
    event_type: "agent.activity",
    occurred_at: "2026-07-19T17:55:00.000Z",
    payload: {
      phase: "working",
      started_at: "2026-07-19T17:30:00.000Z",
    },
  }
  assert.deepEqual(__test.recoverableActiveRoot(active, identity, now), {
    startedAt: "2026-07-19T17:30:00.000Z",
  })

  const paused = structuredClone(active)
  paused.event_type = "agent.discovered"
  paused.payload.phase = "idle"
  assert.deepEqual(__test.recoverableActiveRoot(paused, identity, now), {
    startedAt: "2026-07-19T17:30:00.000Z",
  })
  paused.event_type = "agent.completed"
  assert.equal(__test.recoverableActiveRoot(paused, identity, now), null)

  const waiting = structuredClone(active)
  waiting.payload.phase = "waiting_input"
  assert.equal(__test.recoverableActiveRoot(waiting, identity, now), null)

  const terminal = structuredClone(active)
  terminal.event_type = "agent.completed"
  terminal.payload.phase = "completed"
  assert.equal(__test.recoverableActiveRoot(terminal, identity, now), null)

  const stale = structuredClone(active)
  stale.occurred_at = "2026-07-18T17:00:00.000Z"
  assert.equal(__test.recoverableActiveRoot(stale, identity, now), null)

  const wrongIdentity = structuredClone(active)
  wrongIdentity.session_id = "session:visible-path"
  assert.equal(__test.recoverableActiveRoot(wrongIdentity, identity, now), null)
})

test("a terminal registry replacement prevents duplicate CLI recovery", async () => {
  const root = await mkdtemp(join(tmpdir(), "petcrew-opencode-recovery-"))
  const now = () => new Date("2026-07-19T18:00:00.000Z")
  try {
    const runtime = __test.createRuntime({ dataDir: root, now })
    const identity = __test.stableRootIdentity("ses-recovery")
    const base = {
      protocol_version: "1.0",
      event_id: "recovery-working",
      sequence: 0,
      occurred_at: "2026-07-19T17:55:00.000Z",
      provider: "opencode",
      ...identity,
      event_type: "agent.activity",
      payload: {
        phase: "working",
        started_at: "2026-07-19T17:30:00.000Z",
      },
    }
    await runtime.deliver(base)
    assert.deepEqual(await runtime.recoverActiveRoot("ses-recovery"), {
      startedAt: "2026-07-19T17:30:00.000Z",
    })

    await runtime.deliver({
      ...base,
      event_id: "recovery-completed",
      event_type: "agent.completed",
      occurred_at: "2026-07-19T18:00:00.000Z",
      payload: {
        phase: "completed",
        started_at: "2026-07-19T17:30:00.000Z",
        result: {
          summary: "Закончил работу",
          outcome: "success",
          completed_at: "2026-07-19T18:00:00.000Z",
          unread: true,
        },
      },
    })
    assert.equal(await runtime.recoverActiveRoot("ses-recovery"), null)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test("maps only the tool name to a generic action", async () => {
  const { sent, mapper } = harness()
  mapper.remember({ id: "root", title: "Задача", directory: "C:\\Demo\\PetCrew" })
  await mapper.toolBefore({ sessionID: "root", tool: "bash", args: { command: "secret-command" } })
  assert.equal(sent[0].payload.current_action, "Работает в терминале")
  assert.equal(JSON.stringify(sent).includes("secret-command"), false)
})

test("surfaces a live session error without retaining its body", async () => {
  const { sent, mapper } = harness()
  mapper.remember({ id: "root", title: "Задача", directory: "C:\\Demo\\PetCrew" })
  await mapper.processEvent(event("session.error", {
    sessionID: "root",
    error: { data: { message: "api_key=very-secret" } },
  }))
  assert.equal(sent[0].event_type, "agent.failed")
  assert.equal(sent[0].payload.result.summary, "Работа завершилась с ошибкой")
  assert.equal(JSON.stringify(sent).includes("very-secret"), false)
})

test("checks local hub health before posting an event", async () => {
  const root = await mkdtemp(join(tmpdir(), "petcrew-opencode-test-"))
  try {
    const secret = "a".repeat(64)
    const secretPath = join(root, "hub-secret.txt")
    await mkdir(root, { recursive: true })
    await writeFile(secretPath, secret, "utf8")
    await writeFile(join(root, "hub-runtime.json"), JSON.stringify({
      protocol_version: "1.0",
      endpoint: "http://127.0.0.1:43123",
      secret_file: secretPath,
    }), "utf8")
    const calls = []
    const fetchImpl = async (url, options) => {
      calls.push({ url, options })
      return { status: calls.length === 1 ? 200 : 202 }
    }
    const accepted = await __test.postEvent(root, { event_id: "event" }, fetchImpl)
    assert.equal(accepted, true)
    assert.equal(calls[0].url, "http://127.0.0.1:43123/health")
    assert.equal(calls[0].options.method, "GET")
    assert.equal(calls[1].url, "http://127.0.0.1:43123/v1/events")
    assert.equal(calls[1].options.headers.Authorization, `Bearer ${secret}`)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test("does not post when local hub health fails", async () => {
  const root = await mkdtemp(join(tmpdir(), "petcrew-opencode-test-"))
  try {
    const secretPath = join(root, "hub-secret.txt")
    await writeFile(secretPath, "b".repeat(64), "utf8")
    await writeFile(join(root, "hub-runtime.json"), JSON.stringify({
      protocol_version: "1.0",
      endpoint: "http://127.0.0.1:43124",
      secret_file: secretPath,
    }), "utf8")
    let calls = 0
    const accepted = await __test.postEvent(root, { event_id: "event" }, async () => {
      calls += 1
      return { status: 503 }
    })
    assert.equal(accepted, false)
    assert.equal(calls, 1)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test("repair2: bootstrap lists roots through the exact experimental global route", async () => {
  const targetId = "ses-global-target"
  const identity = __test.stableRootIdentity(targetId)
  const listCalls = []
  const statusCalls = []
  const sent = []
  const now = () => new Date("2026-07-19T18:00:00.000Z")
  const mapper = __test.makeMapper(
    { directory: "C:\\Demo\\PetCrew" },
    async (value) => sent.push(value),
    now,
    async (sessionID) => (sessionID === targetId
      ? { startedAt: "2026-07-19T17:45:00.000Z" }
      : null),
  )
  await mapper.bootstrap({ session: {
    list: async (options) => {
      listCalls.push(options)
      if (options?.url === "/experimental/session") {
        return { data: [
          { id: targetId, title: "Глобальная сессия", directory: "C:\\Other\\PetCrew", time: { updated: 9 } },
        ] }
      }
      return { data: [
        { id: "project-only", title: "Только проект", directory: "C:\\Demo\\PetCrew", time: { updated: 5 } },
      ] }
    },
    status: async (options) => {
      statusCalls.push(options)
      return { data: {} }
    },
    messages: async () => ({ data: [] }),
  } })

  assert.equal(listCalls.length, 1)
  assert.equal(listCalls[0].url, "/experimental/session")
  assert.deepEqual(listCalls[0].query, { directory: "", roots: true, limit: 200 })
  assert.deepEqual(statusCalls, [
    { query: { directory: "C:\\Demo\\PetCrew" } },
    { query: { directory: "C:\\Other\\PetCrew" } },
  ])
  assert.equal(sent.length, 1)
  assert.equal(sent[0].event_type, "agent.discovered")
  assert.equal(sent[0].payload.phase, "idle")
  assert.equal(sent[0].agent_id, identity.agent_id)
  assert.equal(sent[0].payload.navigation.target, "C:\\Other\\PetCrew")
  assert.equal(sent[0].payload.task.title, "Глобальная сессия")
})

test("repair2: an evicted registry root recovered from hub-cache projects exactly one idle event", async () => {
  const root = await mkdtemp(join(tmpdir(), "petcrew-opencode-repair2-cache-"))
  const targetId = "ses-evicted-root"
  const identity = __test.stableRootIdentity(targetId)
  const now = () => new Date("2026-07-19T18:00:00.000Z")
  try {
    await mkdir(root, { recursive: true })
    await writeFile(join(root, "hub-cache.json"), JSON.stringify({
      revision: 42,
      agents: [cachedAgent(identity)],
      seen_event_ids: [],
    }), "utf8")
    const runtime = __test.createRuntime({ dataDir: root, now })
    assert.deepEqual(await runtime.recoverActiveRoot(targetId), {
      startedAt: "2026-07-19T17:45:00.000Z",
    })

    const sent = []
    const statusCalls = []
    const mapper = __test.makeMapper(
      { directory: "C:\\Demo\\PetCrew" },
      async (value) => sent.push(value),
      now,
      runtime.recoverActiveRoot,
    )
    await mapper.bootstrap({ session: {
      list: async () => ({ data: [
        { id: targetId, title: "Вытесненная сессия", directory: "C:\\Other\\PetCrew", time: { updated: 7 } },
      ] }),
      status: async (options) => {
        statusCalls.push(options)
        return { data: {} }
      },
      messages: async () => ({ data: [] }),
    } })

    assert.deepEqual(statusCalls, [
      { query: { directory: "C:\\Demo\\PetCrew" } },
      { query: { directory: "C:\\Other\\PetCrew" } },
    ])
    assert.equal(sent.length, 1)
    assert.equal(sent[0].event_type, "agent.discovered")
    assert.equal(sent[0].payload.phase, "idle")
    assert.equal(sent[0].session_id, identity.session_id)
    assert.equal(sent[0].agent_id, identity.agent_id)
    assert.equal(sent[0].payload.started_at, "2026-07-19T17:45:00.000Z")
    assert.equal(sent[0].payload.current_action, "Сессия приостановлена в OpenCode")
    assert.equal(sent[0].payload.result, undefined)
    assert.equal(sent[0].payload.attention, undefined)
    assert.equal(Object.hasOwn(sent[0].payload, "unread"), false)
    assert.equal(sent[0].payload.task.title, "Вытесненная сессия")
    assert.equal(JSON.stringify(sent).includes("Кэш-задача"), false)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test("repair2: a present registry record stays authoritative without hub-cache fallback", async () => {
  const root = await mkdtemp(join(tmpdir(), "petcrew-opencode-repair2-registry-"))
  const targetId = "ses-registry-authority"
  const identity = __test.stableRootIdentity(targetId)
  const now = () => new Date("2026-07-19T18:00:00.000Z")
  try {
    await mkdir(root, { recursive: true })
    await writeFile(join(root, "hub-cache.json"), JSON.stringify({
      revision: 1,
      agents: [cachedAgent(identity)],
      seen_event_ids: [],
    }), "utf8")
    const registry = registryEventPath(root, identity)
    await mkdir(join(root, "agent-registry"), { recursive: true })
    const active = {
      protocol_version: "1.0",
      event_id: "repair2-active",
      sequence: 1,
      occurred_at: "2026-07-19T17:55:00.000Z",
      provider: "opencode",
      ...identity,
      event_type: "agent.activity",
      payload: { phase: "working", started_at: "2026-07-19T17:30:00.000Z" },
    }

    await writeFile(registry, JSON.stringify({
      ...active,
      event_id: "repair2-terminal",
      event_type: "agent.completed",
      occurred_at: "2026-07-19T17:59:00.000Z",
      payload: {
        phase: "completed",
        started_at: "2026-07-19T17:30:00.000Z",
        result: { summary: "Закончил работу", outcome: "success", completed_at: "2026-07-19T17:59:00.000Z", unread: true },
      },
    }), "utf8")
    assert.equal(await __test.readPersistedActiveRoot(root, targetId, now), null,
      "terminal registry must stay authoritative over the cache")

    await writeFile(registry, JSON.stringify({
      ...active,
      event_id: "repair2-attention",
      event_type: "agent.attention_requested",
      payload: { phase: "waiting_input", started_at: "2026-07-19T17:30:00.000Z" },
    }), "utf8")
    assert.equal(await __test.readPersistedActiveRoot(root, targetId, now), null,
      "attention registry must stay authoritative over the cache")

    await writeFile(registry, JSON.stringify({
      ...active,
      session_id: `session:${"f".repeat(64)}`,
      agent_id: `root:${"f".repeat(64)}`,
    }), "utf8")
    assert.equal(await __test.readPersistedActiveRoot(root, targetId, now), null,
      "an invalid registry record must not fall back to the cache")

    await rm(registry, { force: true })
    assert.deepEqual(await __test.readPersistedActiveRoot(root, targetId, now), {
      startedAt: "2026-07-19T17:45:00.000Z",
    }, "registry eviction must fall back to the exact retained hub-cache root")
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test("repair2: hub-cache fallback rejects unknown, child, mismatched, terminal, attention, unread, malformed and oversized caches", async () => {
  const root = await mkdtemp(join(tmpdir(), "petcrew-opencode-repair2-guards-"))
  const targetId = "ses-cache-guard"
  const identity = __test.stableRootIdentity(targetId)
  const now = () => new Date("2026-07-19T18:00:00.000Z")
  const writeCache = async (value) => {
    await writeFile(join(root, "hub-cache.json"), typeof value === "string" ? value : JSON.stringify(value), "utf8")
  }
  try {
    await mkdir(root, { recursive: true })
    const cases = [
      ["unknown session", { agents: [cachedAgent(identity, {
        session_id: `session:${"b".repeat(64)}`,
        agent_id: `root:${"b".repeat(64)}`,
      })] }],
      ["child root", { agents: [cachedAgent(identity, { parent_agent_id: `root:${"d".repeat(64)}` })] }],
      ["mismatched agent identity", { agents: [cachedAgent(identity, { agent_id: `root:${"c".repeat(64)}` })] }],
      ["terminal phase", { agents: [cachedAgent(identity, { phase: "completed" })] }],
      ["attention phase", { agents: [cachedAgent(identity, { phase: "waiting_approval" })] }],
      ["attention payload", { agents: [cachedAgent(identity, { attention: { kind: "approval" } })] }],
      ["non-recoverable phase", { agents: [cachedAgent(identity, { phase: "planning" })] }],
      ["unread result", { agents: [cachedAgent(identity, { unread: true })] }],
      ["present result", { agents: [cachedAgent(identity, { result: "Закончил работу" })] }],
      ["duplicate identity", { agents: [cachedAgent(identity), cachedAgent(identity)] }],
      ["overlarge population", { agents: [cachedAgent(identity), ...Array(1000).fill(null)] }],
      ["future updated_at", { agents: [cachedAgent(identity, { updated_at: "2026-07-19T19:30:00.000Z" })] }],
      ["started after updated", { agents: [cachedAgent(identity, { started_at: "2026-07-19T17:55:00.000Z" })] }],
      ["unparsable timestamps", { agents: [cachedAgent(identity, { started_at: "not-a-date" })] }],
      ["agents not an array", { revision: 1, agents: { oops: true } }],
      ["agents without a matching root", { agents: [null, 42, "stray"] }],
      ["cache root list not an object", []],
      ["malformed cache json", "{not json"],
    ]
    for (const [label, value] of cases) {
      await writeCache(value)
      assert.equal(await __test.readPersistedActiveRoot(root, targetId, now), null, label)
    }

    await writeFile(join(root, "hub-cache.json"), Buffer.alloc(8 * 1024 * 1024 + 1, 0x20))
    assert.equal(await __test.readPersistedActiveRoot(root, targetId, now), null,
      "an oversized hub-cache must be rejected")

    await writeCache({ revision: 1, agents: [cachedAgent(identity)], seen_event_ids: [] })
    assert.deepEqual(await __test.readPersistedActiveRoot(root, targetId, now), {
      startedAt: "2026-07-19T17:45:00.000Z",
    }, "control: an exact valid retained root must be recovered")
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test("repair2: same-directory busy stays working while failed or malformed directory status stays inert", async () => {
  const sent = []
  const statusCalls = []
  const now = () => new Date("2026-07-19T18:00:00.000Z")
  const recoverable = ["ses-busy-dir", "ses-failed-dir", "ses-broken-dir", "ses-idle-dir"]
  const mapper = __test.makeMapper(
    { directory: "C:\\Demo\\PetCrew" },
    async (value) => sent.push(value),
    now,
    async (sessionID) => (recoverable.includes(sessionID)
      ? { startedAt: "2026-07-19T17:45:00.000Z" }
      : null),
  )
  await mapper.bootstrap({ session: {
    list: async () => ({ data: [
      { id: "ses-busy-dir", title: "Занята", directory: "C:\\Demo\\Busy", time: { updated: 40 } },
      { id: "ses-failed-dir", title: "Нет статуса", directory: "C:\\Demo\\Failed", time: { updated: 30 } },
      { id: "ses-broken-dir", title: "Битый статус", directory: "C:\\Demo\\Broken", time: { updated: 20 } },
      { id: "ses-idle-dir", title: "Свободна", directory: "C:\\Demo\\Idle", time: { updated: 10 } },
    ] }),
    status: async (options) => {
      statusCalls.push(options)
      const directory = options?.query?.directory
      if (directory === "C:\\Demo\\Busy") return { data: { "ses-busy-dir": { type: "busy" } } }
      if (directory === "C:\\Demo\\Failed") throw new Error("status unavailable")
      if (directory === "C:\\Demo\\Broken") return { data: { "ses-broken-dir": { type: "unknown" } } }
      if (directory === "C:\\Demo\\Idle") return { data: {} }
      throw new Error(`unexpected status directory: ${directory}`)
    },
    messages: async () => ({ data: [] }),
  } })

  assert.deepEqual(
    statusCalls.map((call) => call?.query?.directory).sort(),
    ["C:\\Demo\\Broken", "C:\\Demo\\Busy", "C:\\Demo\\Failed", "C:\\Demo\\Idle", "C:\\Demo\\PetCrew"],
  )
  const bySession = (id) => sent.filter((item) => item.session_id === __test.stableRootIdentity(id).session_id)
  assert.equal(sent.length, 2, "failed and malformed directory status must stay inert")

  const busyEvents = bySession("ses-busy-dir")
  assert.equal(busyEvents.length, 1)
  assert.equal(busyEvents[0].event_type, "agent.started")
  assert.equal(busyEvents[0].payload.phase, "working")

  const idleEvents = bySession("ses-idle-dir")
  assert.equal(idleEvents.length, 1)
  assert.equal(idleEvents[0].event_type, "agent.discovered")
  assert.equal(idleEvents[0].payload.phase, "idle")

  assert.equal(bySession("ses-failed-dir").length, 0)
  assert.equal(bySession("ses-broken-dir").length, 0)
})

test("repair2: a matching late receipt after cache-restored idle completes exactly once", async () => {
  const root = await mkdtemp(join(tmpdir(), "petcrew-opencode-repair2-receipt-"))
  const targetId = "ses-late-receipt"
  const identity = __test.stableRootIdentity(targetId)
  const now = () => new Date("2026-07-19T18:00:00.000Z")
  try {
    await mkdir(root, { recursive: true })
    await writeFile(join(root, "hub-cache.json"), JSON.stringify({
      revision: 3,
      agents: [cachedAgent(identity)],
      seen_event_ids: [],
    }), "utf8")
    const runtime = __test.createRuntime({ dataDir: root, now })
    const sent = []
    const mapper = __test.makeMapper(
      { directory: "C:\\Other\\PetCrew" },
      async (value) => sent.push(value),
      now,
      runtime.recoverActiveRoot,
    )
    await mapper.bootstrap({ session: {
      list: async () => ({ data: [
        { id: targetId, title: "Без ответа", directory: "C:\\Other\\PetCrew", time: { updated: 3 } },
      ] }),
      status: async () => ({ data: {} }),
      messages: async () => ({ data: [] }),
    } })

    assert.equal(sent.length, 1)
    assert.equal(sent[0].payload.phase, "idle")
    assert.equal(sent[0].payload.result, undefined)

    const lateReceipt = completedAssistant(targetId, "msg-late-assistant", "msg-late-user")
    await mapper.processEvent(lateReceipt)
    await mapper.processEvent(lateReceipt)

    assert.deepEqual(sent.map((item) => item.event_type), ["agent.discovered", "agent.completed"])
    assert.equal(sent[1].payload.phase, "completed")
    assert.match(sent[1].event_id, /^terminal:[0-9a-f]{64}$/)
    assert.equal(sent[1].session_id, identity.session_id)
    assert.equal(sent[1].agent_id, identity.agent_id)
    assert.equal(JSON.stringify(sent).includes("msg-late-assistant"), false)
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test("repair2: fresh live user and busy activity during awaited bootstrap status is preserved", async () => {
  const targetId = "ses-live-race"
  const sent = []
  const now = () => new Date("2026-07-19T18:00:00.000Z")
  const mapper = __test.makeMapper(
    { directory: "C:\\Demo\\PetCrew" },
    async (value) => sent.push(value),
    now,
    async (sessionID) => (sessionID === targetId
      ? { startedAt: "2026-07-19T17:45:00.000Z" }
      : null),
  )
  await mapper.bootstrap({ session: {
    list: async () => ({ data: [
      { id: targetId, title: "Гонка", directory: "C:\\Demo\\PetCrew", time: { updated: 3 } },
    ] }),
    status: async () => {
      await mapper.processEvent(event("message.updated", {
        info: {
          id: "msg-user-race",
          sessionID: targetId,
          role: "user",
          time: { created: Date.parse("2026-07-19T18:00:00.000Z") },
        },
      }))
      await mapper.processEvent(event("session.status", {
        sessionID: targetId,
        status: { type: "busy" },
      }))
      return { data: {} }
    },
    messages: async () => ({ data: [] }),
  } })

  assert.deepEqual(sent.map((item) => item.event_type), ["agent.started"])
  assert.equal(sent[0].payload.phase, "working")
  assert.equal(sent[0].payload.started_at, "2026-07-19T18:00:00.000Z")
  assert.equal(sent.some((item) => item.payload.phase === "idle"), false)
})

const REPAIR3_RAW = "ses_demo_recovery"
const REPAIR3_USER = "msg_demo_user"
const REPAIR3_TOOL_ONE = "msg_demo_tool_a"
const REPAIR3_TOOL_TWO = "msg_demo_tool_b"
const REPAIR3_PENDING = "msg_demo_pending"
const REPAIR3_TERMINAL_ID = "terminal:26502fab9d7677fe199dd96b96f220d599d3fde9454782c9b1d453211a0f4d13"
const REPAIR3_DIRECTORY = "C:\\Demo\\PetCrew"

function repair3Rows(adjust = (rows) => rows) {
  return adjust([
    { info: { id: REPAIR3_USER, sessionID: REPAIR3_RAW, role: "user", time: { created: 1792230581298 } } },
    { info: { id: REPAIR3_TOOL_ONE, sessionID: REPAIR3_RAW, role: "assistant", parentID: REPAIR3_USER, finish: "tool-calls", time: { created: 1792230582270, completed: 1792230594610 } } },
    { info: { id: REPAIR3_TOOL_TWO, sessionID: REPAIR3_RAW, role: "assistant", parentID: REPAIR3_USER, finish: "tool-calls", time: { created: 1792230594616, completed: 1792230599248 } } },
    { info: { id: REPAIR3_PENDING, sessionID: REPAIR3_RAW, role: "assistant", parentID: REPAIR3_USER, time: { created: 1792230599252 } } },
  ])
}

function repair3RegistryEvent(overrides = {}) {
  const identity = __test.stableRootIdentity(REPAIR3_RAW)
  return {
    protocol_version: "1.0",
    event_id: REPAIR3_TERMINAL_ID,
    sequence: 1000,
    occurred_at: "2026-10-17T09:49:59.248Z",
    provider: "opencode",
    ...identity,
    event_type: "agent.completed",
    payload: {
      phase: "completed",
      started_at: "2026-10-17T09:49:41.321Z",
      current_action: "Закончил работу",
      result: {
        summary: "Закончил работу",
        outcome: "success",
        completed_at: "2026-10-17T09:49:59.248Z",
        unread: true,
      },
    },
    ...overrides,
  }
}

async function repair3Bootstrap({
  rows = repair3Rows(),
  statusData = {},
  registryEvent = repair3RegistryEvent(),
  statusSideEffect = null,
  persist = false,
} = {}) {
  const dataDir = await mkdtemp(join(tmpdir(), "petcrew-opencode-repair3-"))
  const now = () => new Date("2026-10-17T12:00:00.000Z")
  await mkdir(join(dataDir, "agent-registry"), { recursive: true })
  await writeFile(
    registryEventPath(dataDir, __test.stableRootIdentity(REPAIR3_RAW)),
    JSON.stringify(registryEvent),
    "utf8",
  )
  const runtime = __test.createRuntime({ dataDir, now })
  const sent = []
  const mapper = __test.makeMapper(
    { directory: REPAIR3_DIRECTORY },
    async (value) => {
      sent.push(value)
      if (persist) await runtime.deliver(value)
    },
    now,
    runtime.recoverActiveRoot,
    runtime.recoverTerminalRoot,
  )
  const client = { session: {
    list: async () => ({ data: [
      { id: REPAIR3_RAW, title: "Целевая сессия", directory: REPAIR3_DIRECTORY, time: { updated: 1792230599300 } },
    ] }),
    status: async () => {
      if (statusSideEffect) await statusSideEffect(mapper)
      return { data: statusData }
    },
    messages: async ({ query }) => {
      assert.equal(query.directory, REPAIR3_DIRECTORY)
      return { data: rows }
    },
  } }
  await mapper.bootstrap(client)
  return { sent, mapper, runtime, dataDir, now, client }
}

test("repair3: real target metadata never counts tool-calls or older finals as completion", () => {
  const startedAt = "2026-10-17T09:49:41.321Z"
  const rows = repair3Rows()
  assert.equal(__test.latestCompletedAssistant(rows, startedAt), null,
    "the saved real metadata must not produce a receipt")
  assert.equal(__test.latestCompletedAssistant(rows.slice(0, 3), startedAt), null,
    "tool-calls steps alone are never final")

  const olderFinal = repair3Rows((list) => [
    ...list.slice(0, 3),
    { info: { id: "msg-final-old", sessionID: REPAIR3_RAW, role: "assistant", parentID: REPAIR3_USER, finish: "stop", time: { created: 1792230599000, completed: 1792230599200 } } },
    list[3],
  ])
  assert.equal(__test.latestCompletedAssistant(olderFinal, startedAt), null,
    "a newer unfinished assistant invalidates an older final")

  const errored = repair3Rows((list) => [
    ...list.slice(0, 3),
    { info: { id: "msg-error", sessionID: REPAIR3_RAW, role: "assistant", parentID: REPAIR3_USER, finish: "stop", error: { name: "boom" }, time: { created: 1792230599252, completed: 1792230599300 } } },
  ])
  assert.equal(__test.latestCompletedAssistant(errored, startedAt), null,
    "an errored assistant is never final")
})

test("repair3: a live tool-calls step stays pending idle until one genuine finish=stop", async () => {
  const { sent, mapper } = harness()
  mapper.remember({ id: "root", title: "Задача", directory: "C:\\Demo\\PetCrew" })
  await mapper.processEvent(event("session.status", { sessionID: "root", status: { type: "busy" } }))
  await mapper.processEvent(event("message.updated", {
    info: { id: "msg-user-real", sessionID: "root", role: "user", time: { created: Date.parse("2026-07-19T18:00:00.000Z") } },
  }))
  await mapper.processEvent(event("message.updated", {
    info: {
      id: "msg-tool-step",
      sessionID: "root",
      role: "assistant",
      parentID: "msg-user-real",
      finish: "tool-calls",
      time: { created: Date.parse("2026-07-19T18:00:01.000Z"), completed: Date.parse("2026-07-19T18:00:02.000Z") },
    },
  }))
  await mapper.processEvent(event("session.idle", { sessionID: "root" }))

  assert.deepEqual(sent.map((item) => item.event_type), ["agent.started", "agent.discovered"])
  assert.equal(sent[1].payload.phase, "idle")
  assert.equal(sent[1].payload.result, undefined)

  await mapper.processEvent(event("message.updated", {
    info: {
      id: "msg-tool-late",
      sessionID: "root",
      role: "assistant",
      parentID: "msg-user-real",
      finish: "tool-calls",
      time: { created: Date.parse("2026-07-19T18:00:03.000Z"), completed: Date.parse("2026-07-19T18:00:04.000Z") },
    },
  }))
  await mapper.processEvent(event("message.updated", {
    info: {
      id: "msg-error-late",
      sessionID: "root",
      role: "assistant",
      parentID: "msg-user-real",
      finish: "stop",
      error: { name: "boom" },
      time: { created: Date.parse("2026-07-19T18:00:05.000Z"), completed: Date.parse("2026-07-19T18:00:06.000Z") },
    },
  }))
  await mapper.processEvent(event("message.updated", {
    info: {
      id: "msg-reversed",
      sessionID: "root",
      role: "assistant",
      parentID: "msg-user-real",
      finish: "stop",
      time: { created: Date.parse("2026-07-19T18:00:09.000Z"), completed: Date.parse("2026-07-19T18:00:08.000Z") },
    },
  }))
  assert.deepEqual(sent.map((item) => item.event_type), ["agent.started", "agent.discovered"],
    "error, missing completion and invalid ordering must stay idle")

  const final = completedAssistant("root", "msg-final-real", "msg-user-real")
  final.event.properties.info.time = {
    created: Date.parse("2026-07-19T18:00:10.000Z"),
    completed: Date.parse("2026-07-19T18:00:11.000Z"),
  }
  await mapper.processEvent(final)
  await mapper.processEvent(final)
  assert.deepEqual(sent.map((item) => item.event_type), [
    "agent.started",
    "agent.discovered",
    "agent.completed",
  ])
})

test("repair3: only a genuine finish=stop completed assistant produces a receipt", () => {
  const startedAt = "2026-07-19T17:45:00.000Z"
  const user = { info: { id: "msg-user-stop", sessionID: "root", role: "user", time: { created: Date.parse("2026-07-19T17:50:00.000Z") } } }
  const stop = { info: { id: "msg-final-stop", sessionID: "root", role: "assistant", parentID: "msg-user-stop", finish: "stop", time: { created: Date.parse("2026-07-19T17:55:00.000Z"), completed: Date.parse("2026-07-19T17:59:00.000Z") } } }
  assert.deepEqual(__test.latestCompletedAssistant([user, stop], startedAt), {
    messageId: "msg-final-stop",
    completedAt: "2026-07-19T17:59:00.000Z",
    createdAt: Date.parse("2026-07-19T17:55:00.000Z"),
  })

  const missingFinish = structuredClone(stop)
  delete missingFinish.info.finish
  assert.equal(__test.latestCompletedAssistant([user, missingFinish], startedAt), null,
    "missing finish is never final")

  const toolStep = structuredClone(stop)
  toolStep.info.finish = "tool-calls"
  assert.equal(__test.latestCompletedAssistant([user, toolStep], startedAt), null,
    "tool-calls is never final")

  const reversed = structuredClone(stop)
  reversed.info.time.completed = Date.parse("2026-07-19T17:54:00.000Z")
  assert.equal(__test.latestCompletedAssistant([user, reversed], startedAt), null,
    "invalid time ordering is never final")
  const missingTime = structuredClone(stop)
  missingTime.info.time.created = null
  missingTime.info.time.completed = null
  assert.equal(__test.latestCompletedAssistant([user, missingTime], startedAt), null)
})

test("repair3-parent: delayed older final cannot override a newer unfinished assistant", async () => {
  const { sent, mapper } = harness()
  mapper.remember({ id: "root", title: "Target", directory: "C:\\Demo\\PetCrew" })
  await mapper.processEvent(event("session.status", { sessionID: "root", status: { type: "busy" } }))
  const created = Date.parse("2026-07-19T18:00:01.000Z")
  await mapper.processEvent(event("message.updated", { info: { id: "user", sessionID: "root", role: "user", time: { created } } }))
  await mapper.processEvent(event("message.updated", { info: { id: "newer", sessionID: "root", parentID: "user", role: "assistant", time: { created: created + 2000 } } }))
  await mapper.processEvent(event("session.idle", { sessionID: "root" }))
  await mapper.processEvent(event("message.updated", { info: { id: "older", sessionID: "root", parentID: "user", role: "assistant", finish: "stop", time: { created: created + 1000, completed: created + 1500 } } }))
  assert.equal(sent.some((item) => item.event_type === "agent.completed"), false)
  await mapper.processEvent(event("message.updated", { info: { id: "newer", sessionID: "root", parentID: "user", role: "assistant", finish: "stop", time: { created: created + 2000, completed: created + 3000 } } }))
  assert.equal(sent.filter((item) => item.event_type === "agent.completed").length, 1)
})

test("repair3: a legacy false terminal with a newer unfinished step restarts the real root and idles", async () => {
  assert.equal(
    __test.terminalEventId(REPAIR3_RAW, REPAIR3_TOOL_TWO, "completed"),
    REPAIR3_TERMINAL_ID,
    "the installed terminal event id must hash the exact tool-step assistant",
  )
  const scenario = await repair3Bootstrap()
  try {
    assert.deepEqual(await scenario.runtime.recoverTerminalRoot(REPAIR3_RAW), {
      eventId: REPAIR3_TERMINAL_ID,
      completedAt: "2026-10-17T09:49:59.248Z",
      startedAt: "2026-10-17T09:49:41.321Z",
    })
    assert.equal(await scenario.runtime.recoverActiveRoot(REPAIR3_RAW), null)

    const identity = __test.stableRootIdentity(REPAIR3_RAW)
    const { sent } = scenario
    assert.equal(sent.length, 2)
    assert.equal(sent[0].event_type, "agent.started")
    assert.equal(sent[0].payload.phase, "working")
    assert.equal(sent[0].payload.started_at, "2026-10-17T09:49:59.252Z")
    assert.ok(
      Date.parse(sent[0].payload.started_at) > Date.parse("2026-10-17T09:49:59.248Z"),
      "the recovered start must be strictly after the false terminal time",
    )
    assert.equal(sent[1].event_type, "agent.discovered")
    assert.equal(sent[1].payload.phase, "idle")
    assert.equal(sent[1].payload.started_at, "2026-10-17T09:49:59.252Z")
    for (const item of sent) {
      assert.equal(item.session_id, identity.session_id)
      assert.equal(item.agent_id, identity.agent_id)
      assert.equal(item.parent_agent_id, null)
      assert.equal(item.payload.result, undefined)
      assert.equal(item.payload.attention, undefined)
      assert.equal(Object.hasOwn(item.payload, "unread"), false)
    }
  } finally {
    await rm(scenario.dataDir, { recursive: true, force: true })
  }
})

test("repair3: legacy repair stays inert for final stops, wrong hashes, identity, pending, error, busy and live races", async () => {
  const inertCases = [
    ["the matched step is a valid finish=stop old terminal", {
      rows: repair3Rows((list) => list.map((row) => row.info.id === REPAIR3_TOOL_TWO
        ? { info: { ...row.info, finish: "stop" } }
        : row)),
    }],
    ["wrong terminal event hash", {
      registryEvent: repair3RegistryEvent({ event_id: `terminal:${"0".repeat(64)}` }),
    }],
    ["wrong pending session", {
      rows: repair3Rows((list) => list.map((row) => row.info.id === REPAIR3_PENDING
        ? { info: { ...row.info, sessionID: "ses_other_session" } }
        : row)),
    }],
    ["wrong parent user on the pending step", {
      rows: repair3Rows((list) => list.map((row) => row.info.id === REPAIR3_PENDING
        ? { info: { ...row.info, parentID: "msg_other_user" } }
        : row)),
    }],
    ["missing pending step", {
      rows: repair3Rows((list) => list.slice(0, 3)),
    }],
    ["non-newer pending step", {
      rows: repair3Rows((list) => list.map((row) => row.info.id === REPAIR3_PENDING
        ? { info: { ...row.info, time: { created: 1792230599248 } } }
        : row)),
    }],
    ["errored newest step", {
      rows: repair3Rows((list) => list.map((row) => row.info.id === REPAIR3_PENDING
        ? { info: { id: "msg-error-step", sessionID: REPAIR3_RAW, role: "assistant", parentID: REPAIR3_USER, error: { name: "boom" }, time: { created: 1792230599252 } } }
        : row)),
    }],
    ["busy status in own directory", {
      statusData: { [REPAIR3_RAW]: { type: "busy" } },
    }],
  ]
  for (const [label, options] of inertCases) {
    const scenario = await repair3Bootstrap(options)
    try {
      assert.equal(scenario.sent.length, 0, label)
    } finally {
      await rm(scenario.dataDir, { recursive: true, force: true })
    }
  }

  const race = await repair3Bootstrap({
    statusSideEffect: async (mapper) => {
      await mapper.processEvent(event("session.status", {
        sessionID: REPAIR3_RAW,
        status: { type: "busy" },
      }))
    },
  })
  try {
    assert.deepEqual(race.sent.map((item) => item.event_type), ["agent.started"],
      "only the live working event may appear")
    assert.equal(race.sent[0].payload.started_at, "2026-10-17T12:00:00.000Z")
    assert.equal(race.sent.some((item) => item.event_type === "agent.discovered"), false)
  } finally {
    await rm(race.dataDir, { recursive: true, force: true })
  }
})

test("repair3: repeated bootstrap and reload retain idle without further starts or results", async () => {
  const scenario = await repair3Bootstrap({ persist: true })
  try {
    assert.deepEqual(scenario.sent.map((item) => item.event_type), ["agent.started", "agent.discovered"])

    await scenario.mapper.bootstrap(scenario.client)
    assert.deepEqual(scenario.sent.map((item) => item.event_type), ["agent.started", "agent.discovered"],
      "a repeated bootstrap on the same mapper must not emit anything new")

    const reloadSent = []
    const reloadMapper = __test.makeMapper(
      { directory: REPAIR3_DIRECTORY },
      async (value) => reloadSent.push(value),
      scenario.now,
      scenario.runtime.recoverActiveRoot,
      scenario.runtime.recoverTerminalRoot,
    )
    await reloadMapper.bootstrap(scenario.client)
    assert.deepEqual(reloadSent.map((item) => item.event_type), ["agent.discovered"],
      "a reload must retain idle without further starts or results")
    assert.equal(reloadSent[0].payload.phase, "idle")
    assert.equal(reloadSent[0].payload.started_at, "2026-10-17T09:49:59.252Z")
    assert.equal(reloadSent[0].payload.result, undefined)
  } finally {
    await rm(scenario.dataDir, { recursive: true, force: true })
  }
})
