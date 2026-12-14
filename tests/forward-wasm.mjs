import assert from "node:assert/strict"
import {readFileSync} from "node:fs"
import {test} from "node:test"

const wasm = new WebAssembly.Module(readFileSync(process.argv[2] ?? "dist/halo-codex.wasm"))
const now = 1700000000000
const token = "hdr." + Buffer.from(JSON.stringify({
  exp: now / 1000 + 7200, "https://api.openai.com/auth": {chatgpt_account_id: "acct"}
})).toString("base64url") + ".sig"
const renewed = {body: {access_token: token}}
const rejected = {status: 401}
const text = {type: "response.output_text.delta", delta: "hello"}
const end = {type: "response.completed", response: {}}
const body = {model: "gpt-6-luna", messages: [{role: "user", content: "fixture"}]}
const sse = (...events) => ({body: events.map(e => "data: " + JSON.stringify(e) + "\n\n").join("")})

// A fresh host per scenario. Only scripted transports exist, never live network.
function run({method = "conversation", params = {body}, http = [], ws = [], secret = {},
              credentialChange, cancel, maxStreamContinues, delay = 0, transport = "websocket",
              settings = {}, ledger = null} = {}) {
  let account = {accessToken: "old", accountId: "acct", identity: "acct:acct",
    refreshToken: "refresh", expiresAt: now + 3600000, ...secret}
  let reply, instance, tick = now, frames, diag, ledgerValue = ledger, ledgerRev = 0
  const sent = [], calls = [], chunks = [], requests = [], buffers = new Map()
  const memory = () => Buffer.from(instance.exports.memory.buffer)
  function call(ptr, len) {
    const {method, params: p} = JSON.parse(memory().subarray(ptr, ptr + len))
    calls.push(method)
    let result = null, error
    switch (method) {
      case "clock.sleep": tick += p.milliseconds; break
      case "clock.now": result = tick; break
      case "random.bytes": result = Buffer.alloc(p.length, 1).toString("base64"); break
      case "account.get": result = {secret: account}; break
      case "lock.acquire":
        if (credentialChange) account = {...account, ...credentialChange}
        result = "lock"; break
      case "account.update":
        assert.deepEqual(p.expect, account)
        account = p.secret
        result = {updated: true}; break
      case "settings.get":
        if (p.key === "transport") result = transport
        if (p.key === "maxStreamContinues") result = maxStreamContinues ?? null
        if (p.key in settings) result = settings[p.key]
        break
      case "state.get":
        if (p.scope === "account" && p.key === "codex5h-activation")
          result = {revision: ledgerRev, schema: 1, compatible: true, value: ledgerValue}
        else result = {revision: 0, schema: 1, compatible: true, value: null}
        break
      case "state.compare_exchange":
        if (p.scope === "account" && p.key === "codex5h-activation") {
          if (p.revision === ledgerRev) { ledgerValue = p.value; ledgerRev++; result = {updated: true} }
          else result = {updated: false}
        } else result = {updated: true}
        break
      case "session.put": diag = p.value.at(-1); break
      case "session.get": case "catalog.get": case "stream.head": case "lock.release": break
      case "ws.send": sent.push(JSON.parse(p.data)); break
      case "ws.close": case "http.close": break
      case "stream.chunk": {
        const chunk = Buffer.from(p.data, "base64").toString()
        if (cancel && chunk.includes(cancel)) error = {status: 499, message: "cancel"}
        else chunks.push(chunk)
        break
      }
      case "ws.open":
        requests.push(p)
        frames = ws.shift()
        assert.ok(frames, "unexpected WS replay")
        if (frames.status) error = {...frames, message: "handshake failed"}
        else result = {id: "ws"}
        break
      case "ws.read":
        tick += delay
        if (frames[0]?.readError) { error = frames.shift().readError; break }
        result = frames.length ? {type: "text", data: JSON.stringify(frames.shift())} : {type: "close"}
        break
      case "http.open": {
        if (typeof p.body === "string" && p.body.length) {
          try { p.decodedBody = JSON.parse(Buffer.from(p.body, "base64").toString()) } catch {}
        }
        requests.push(p)
        const config = http.shift()
        assert.ok(config, "unexpected HTTP request " + p.url)
        const id = String(requests.length)
        const bytes = typeof config.body === "string" ? config.body : JSON.stringify(config.body ?? {})
        buffers.set(id, {data: Buffer.from(bytes).toString("base64"), error: config.readError})
        result = {id, status: config.status ?? 200, headers: {}}
        break
      }
      case "http.read": {
        const source = buffers.get(p.id)
        if (source.data) {
          result = {data: source.data}
          source.data = null
        } else if (source.error) error = source.error
        else result = {done: true}; break
      }
      default: throw Error("unexpected host method " + method)
    }
    reply = Buffer.from(JSON.stringify(error ? {error} : {result}))
    return reply.length
  }
  instance = new WebAssembly.Instance(wasm, {agent2api: {call, read(ptr) {
    reply.copy(memory(), ptr)
    return reply.length
  }}})
  const input = Buffer.from(JSON.stringify({method, params}))
  const ptr = instance.exports.a2a_alloc(input.length)
  input.copy(memory(), ptr)
  const packed = instance.exports.a2a_call(ptr, input.length)
  const start = Number(packed & 0xffffffffn)
  const output = JSON.parse(memory().subarray(start, start + Number(packed >> 32n)))
  const done = chunks.filter(c => c.trim() === "data: [DONE]").length
  if (output.error) assert.equal(done, 0)
  else if (method === "conversation") assert.equal(done, 1)
  return {output, calls, chunks, requests, diag, account, sent}
}

for (const method of ["token.ensure", "conversation", "models.refresh", "usage.query"]) {
  test(method + " rejects expired credentials locally", () => {
    const r = run({method, secret: {expiresAt: now, refreshToken: null}})
    assert.equal(r.output.error.code, "codex_login_required")
    assert.equal(r.requests.length, 0)
  })
}
for (const method of ["models.refresh", "usage.query"]) {
  test(method + " surfaces a repeated rejection", () => {
    const r = run({method, http: [rejected, renewed, rejected]})
    assert.equal(r.output.error.code, "codex_login_required")
    assert.equal(r.requests[2].headers.Authorization, "Bearer " + token)
  })
}
test("OAuth invalid_grant requires login, transient failure preserves an unexpired token", () => {
  const options = {method: "token.ensure", secret: {expiresAt: now + 1000}}
  const invalid = run({...options, http: [{status: 400, body: {error: "invalid_grant"}}]})
  assert.equal(invalid.output.error.code, "codex_login_required")
  const transient = run({...options, http: [{status: 503}]})
  assert.equal(transient.output.result, "old")
  assert.equal(transient.calls.includes("account.update"), false)
})
for (const transport of ["websocket", "http-sse"]) {
  test(transport + " renews once before output", () => {
    const r = run(transport === "websocket" ? {ws: [rejected, [text, end]], http: [renewed]} :
      {transport, http: [rejected, renewed, sse(text, end)]})
    assert.equal(r.output.error, undefined)
    assert.equal(r.diag.attempts, 2)
    assert.equal(r.diag.outcome, "finished")
    assert.equal(r.account.refreshToken, "refresh")
    assert.equal(r.requests[2].headers.Authorization, "Bearer " + token)
    assert.equal(r.calls.filter(c => c === "stream.head").length, 1)
  })
  test(transport + " truncation is partial", () => {
    const r = run({transport, maxStreamContinues: 0, ws: [[text]], http: [sse(text)]})
    assert.equal(r.diag.outcome, "partial")
    assert.equal(r.output.error.code, "codex_partial_stream")
    assert.equal(r.diag.end_reason, transport === "websocket" ? "codex_ws_closed" : "codex_http_closed")
    assert.equal(r.requests.length, 1)
  })
}
test("concurrent refresh reuses the new token but never switches identity", () => {
  const r = run({credentialChange: {accessToken: "new"}, ws: [rejected, [text, end]]})
  assert.equal(r.requests[1].headers.Authorization, "Bearer new")
  assert.equal(r.calls.includes("account.update"), false)
  const conflict = run({credentialChange: {identity: "other"}, ws: [rejected]})
  assert.equal(conflict.output.error.status, 409)
})
test("no replay after output or second rejection", () => {
  const r = run({ws: [[text, {type: "error", status: 401}]]})
  assert.equal(r.diag.outcome, "partial")
  assert.equal(r.requests.length, 1)
  const twice = run({ws: [rejected, rejected], http: [renewed]})
  assert.equal(twice.output.error.code, "codex_login_required")
  assert.equal(twice.requests.length, 3)
})
test("cancellation and deadline cannot finish successfully", () => {
  for (const cancel of ["hello", "[DONE]"]) {
    const r = run({cancel, ws: [[text, end]]})
    assert.equal(r.output.error.status, 499)
    assert.equal(r.diag.outcome, "partial")
  }
  const r = run({delay: 3600001, ws: [[text, end]]})
  assert.equal(r.output.error.code, "codex_stream_deadline")
})
test("out of order and duplicate tool completions emit each argument once", () => {
  const tool = i => ({type: "response.output_item.done", output_index: i,
    item: {type: "function_call", name: "lookup", call_id: "call" + i, arguments: "arg" + i}})
  const r = run({ws: [[tool(1), tool(0), tool(1), end]]})
  assert.equal(r.diag.tool_calls, 2)
  assert.equal(r.diag.end_reason, "tool_calls")
  for (const arg of ["arg0", "arg1"]) assert.equal(r.chunks.filter(c => c.includes(arg)).length, 1)
})
test("images rejected by the server are not replayed", () => {
  const r = run({method: "images.generate", params: {body: {model: "gpt-image-2", prompt: "fixture"}}, http: [rejected]})
  assert.equal(r.output.error.code, "codex_login_required")
  assert.equal(r.requests.length, 1)
})
test("an in-stream login failure never replays a sent request", () => {
  const r = run({ws: [[{type: "error", status: 401}]]})
  assert.equal(r.output.error.code, "codex_login_required")
  assert.equal(r.calls.filter(c => c === "ws.send").length, 1)
})
test("permission, quota and server errors cannot trigger renewal", () => {
  for (const status of [403, 429, 503]) {
    const r = run({transport: "http-sse", http: [{status, body: {message: "authentication service unavailable"}}]})
    assert.equal(r.output.error.status, status)
    assert.equal(r.requests.length, 1)
  }
})
test("output budget applies across frames", () => {
  const delta = {...text, delta: "x".repeat(512 * 1024)}
  const r = run({ws: [Array(17).fill(delta)]})
  assert.equal(r.output.error.code, "plugin_resource_limit")
  assert.equal(r.diag.outcome, "partial")
})
test("a rejected token without refresh material never reaches OAuth", () => {
  const r = run({secret: {refreshToken: null}, ws: [rejected]})
  assert.equal(r.output.error.code, "codex_login_required")
  assert.equal(r.requests.length, 1)
})
test("rotated refresh credentials are saved after successful renewal", () => {
  const r = run({method: "token.refresh", http: [{body: {access_token: token, refresh_token: "rotated"}}]})
  assert.equal(r.output.result, token)
  assert.equal(r.account.refreshToken, "rotated")
  assert.equal(r.calls.filter(c => c === "account.update").length, 1)
})
test("usage reads after renewal compare against the refreshed account", () => {
  const usage = {rate_limit: {allowed: true, primary_window: {used_percent: 25, limit_window_seconds: 18000}}}
  const r = run({method: "usage.query", http: [rejected, renewed, {body: usage}, {body: {}}]})
  assert.equal(r.output.error, undefined)
  assert.equal(r.output.result.windows.length, 1)
  assert.equal(r.requests[2].headers.Authorization, "Bearer " + token)
})
test("HTTP DONE without a Responses terminal event cannot complete a stream", () => {
  const r = run({transport: "http-sse", http: [{body: sse(text).body + "data: [DONE]\n\n"}]})
  assert.equal(r.output.error.code, "codex_partial_stream")
  assert.equal(r.diag.end_reason, "codex_http_closed")
  assert.equal(r.diag.outcome, "partial")
})

const delta = value => ({...text, delta: value})
const suffix = "一二三四五六七八九十甲乙丙丁戊己庚辛壬癸🌍xyz"
const partial = delta("intro " + suffix)
const resume = [delta("一二三"), delta(suffix.slice(3) + " next"), end]
const enabled = {maxStreamContinues: 1}
function content(r) {
  return r.chunks.filter(c => c.startsWith("data:") && !c.includes("[DONE]"))
    .map(c => JSON.parse(c.slice(5)).choices[0].delta.content ?? "").join("")
}
for (const transport of ["websocket", "http-sse"]) {
  test(transport + " verifies a split Unicode suffix and emits only new text", () => {
    const r = run({...enabled, transport, ws: [[partial], [...resume]], http: [sse(partial), sse(...resume)]})
    assert.equal(r.output.error, undefined)
    assert.equal(content(r), partial.delta + " next")
    assert.equal(r.diag.attempts, 2)
    assert.equal(r.diag.continuation, true)
    assert.equal(r.diag.usage_missing, true)
    assert.equal(r.diag.output_bytes, Buffer.byteLength(content(r)))
    assert.equal(r.calls.filter(c => c === "stream.head").length, 1)
    assert.equal(r.chunks.filter(c => c.includes('"role":"assistant"')).length, 1)
    assert.ok(!JSON.stringify(r.diag).includes(suffix))
    if (transport === "websocket") {
      assert.deepEqual(r.sent[1].input.slice(0,-2), r.sent[0].input)
      assert.equal(r.sent[1].input.at(-2).content[0].text, partial.delta)
      assert.equal(r.sent[1].store, false)
    }
  })
}
test("zero or invalid settings disable continuation", () => {
  for (const maxStreamContinues of [0, "0", false, "true", 6, -1]) {
    const r = run({maxStreamContinues, ws: [[partial]]})
    assert.equal(r.diag.continuation, false)
    assert.equal(r.diag.outcome, "partial")
  }
})
test("no continuation for tools, structured output or explicit budgets", () => {
  for (const extra of [{tools: [{type: "function", function: {name: "test"}}]},
    {response_format: {type: "json_object"}}, {max_tokens: 256}, {stop: "end"}]) {
    const r = run({...enabled, params: {body: {...body, ...extra}}, ws: [[partial]]})
    assert.equal(r.diag.outcome, "partial")
    assert.equal(r.requests.length, 1)
  }
})
test("over-cap, reasoning, refusal and completed text cannot continue", () => {
  for (const events of [[delta("x".repeat(262145))],
    [{type: "response.reasoning_summary_text.delta", delta: "r"}, partial],
    [{...partial, type: "response.refusal.delta"}], [partial, {type: "response.output_text.done"}]]) {
    const r = run({...enabled, ws: [events]})
    assert.equal(r.requests.length, 1)
    assert.equal(r.diag.outcome, "partial")
  }
})
test("empty response, echo without new output and tool insertion fail closed", () => {
  for (const events of [[end], [delta(suffix), end],
    [{type: "response.output_item.added", item: {type: "function_call"}}]]) {
    const r = run({...enabled, ws: [[partial], events]})
    assert.equal(r.output.error.code, "codex_partial_stream")
    assert.equal(content(r), partial.delta)
    assert.equal(r.diag.outcome, "partial")
  }
})
test("continuation shares deadline and connection budget with auth retry", () => {
  for (const second of [[], rejected]) {
    const r = run({...enabled, ws: [[partial], second]})
    assert.equal(r.requests.length, 2)
    assert.equal(r.diag.outcome, "partial")
  }
  const auth = run({...enabled, ws: [rejected, [partial]], http: [renewed]})
  assert.equal(auth.diag.continuation, false)
  const late = run({...enabled, delay: 1300000, ws: [[partial], [...resume]]})
  assert.equal(late.diag.recovery_stop, "budget")
  assert.equal(late.requests.length, 1)
})
test("cancellation and upstream error codes are never transport cuts", () => {
  const cancelled = run({...enabled, ws: [[partial]], cancel: "intro"})
  assert.equal(cancelled.output.error.status, 499)
  const failed = run({...enabled, ws: [[partial, {type:"error", error:{code:"codex_ws_closed"}}]]})
  assert.equal(failed.requests.length, 1)
  const done = run({...enabled, transport: "http-sse", http: [{body: sse(partial).body + "data: [DONE]\n\n"}]})
  assert.equal(done.diag.continuation, false)
})
test("ordinary message lifecycle permits a continuation, partial usage stays marked", () => {
  const start = [
    {type: "response.created"}, {type: "response.in_progress"},
    {type: "response.output_item.added", item: {type: "message", role: "assistant"}},
    {type: "response.content_part.added", part: {type: "output_text"}},
  ]
  const finish = [
    {type: "response.output_text.done"},
    {type: "response.content_part.done", part: {type: "output_text"}},
    {type: "response.output_item.done", item: {type: "message"}},
    {type: "response.completed", response: {usage: {input_tokens: 30, output_tokens: 20, total_tokens: 50}}},
  ]
  const r = run({...enabled, ws: [[...start, partial], [...start, delta(suffix), delta("!"), ...finish]]})
  assert.equal(content(r), partial.delta + "!")
  assert.equal(r.diag.outcome, "finished")
  assert.equal(r.diag.usage_missing, true)
  assert.equal(r.diag.attempts, 2)
})
test("recovery preserves the overall output budget", () => {
  const big = delta("x".repeat(512 * 1024))
  const r = run({...enabled, ws: [[partial], [delta(suffix), ...Array(16).fill(big), end]]})
  assert.equal(r.output.error.code, "plugin_resource_limit")
  assert.equal(r.diag.outcome, "partial")
})
test("content filter and normal length termination never trigger recovery", () => {
  for (const reason of ["content_filter", "max_output_tokens"]) {
    const r = run({...enabled, ws: [[partial, {type: "response.incomplete", response: {incomplete_details: {reason}}}]]})
    assert.equal(r.requests.length, 1)
    assert.equal(r.diag.continuation, false)
    assert.equal(r.diag.end_reason, reason === "content_filter" ? reason : "length")
  }
})
test("default five continuations use bounded backoff and incremental context", () => {
  const r = run({ws: Array.from({length: 6}, (_, i) => [delta("part-" + i)])})
  assert.equal(r.diag.continues, 5)
  assert.equal(r.diag.attempts, 6)
  assert.equal(r.diag.recovery_waits_ms, 5750)
  assert.equal(r.diag.recovery_stop, "limit")
  assert.equal(content(r), "part-0part-1part-2part-3part-4part-5")
  for (let i = 1; i < 6; ++i) {
    assert.equal(r.sent[i].input.length, r.sent[0].input.length + i * 2)
    assert.equal(r.sent[i].input.at(-2).content[0].text, "part-" + (i - 1))
  }
})
test("restarts before output share the cap and never add a continuation prompt", () => {
  const r = run({maxStreamContinues: "2", ws: [[], [text], [delta(" world"), end]]})
  assert.deepEqual(r.sent[0], r.sent[1])
  assert.equal(r.diag.restarts, 1)
  assert.equal(r.diag.continues, 1)
  assert.equal(content(r), "hello world")
})
test("a continued response can start with new content or a short common word", () => {
  for (const value of [" new text", "一二", "xyz abc", "🌍xyz!"]) {
    const r = run({ws: [[partial], [delta(value), end]]})
    assert.equal(content(r), partial.delta + value)
    assert.equal(r.diag.resume_dropped_bytes, 0)
  }
})
test("repeated cuts without progress stop early and do not duplicate transcript", () => {
  const r = run({ws: [[partial], [delta(suffix)], [delta(suffix)]]})
  assert.equal(r.diag.stalled_continues, 2)
  assert.equal(r.diag.recovery_stop, "stalled")
  assert.equal(r.diag.resume_dropped_bytes, 2 * Buffer.byteLength(suffix))
  assert.deepEqual(r.sent[1], r.sent[2])
  assert.equal(content(r), partial.delta)
})
test("recognized read cuts resume but 499 and unrelated timeouts stop", () => {
  for (const readError of [{message:"peer closed"}, {message:"connection reset"},
    {code:"timeout", message:"脚本上游响应空闲超时"}]) {
    const r = run({ws: [[text, {readError}], [delta("!"), end]]})
    assert.equal(content(r), "hello!")
  }
  for (const readError of [{status:499,message:"peer closed"}, {code:"timeout",message:"other"}]) {
    const r = run({ws: [[text, {readError}]]})
    assert.equal(r.requests.length, 1)
  }
})
test("multiple cuts settle incomplete overlaps before the next checkpoint", () => {
  const r = run({ws: [[partial], [delta("一二")], [delta("finish"), end]]})
  assert.equal(r.sent[2].input.at(-2).content[0].text, "一二")
  assert.equal(content(r), partial.delta + "一二finish")
})
test("escaped transcript growth blocks a continuation before another connection", () => {
  const r = run({ws: [[delta("\n".repeat(140000) + "end")]]})
  assert.equal(r.diag.recovery_stop, "size")
  assert.equal(r.diag.attempts, 1)
  assert.equal(r.diag.continues, 0)
})
test("ten minute recovery budget never interrupts a healthy connection", () => {
  const r = run({delay: 310000, ws: [[text, end]]})
  assert.equal(r.diag.outcome, "finished")
  assert.equal(r.diag.attempts, 1)
})
test("a suffix split into individual Unicode scalars is removed across repeated recoveries", () => {
  const phrase = "分帧消息🌍"
  const replay = Array.from(phrase, delta)
  const r = run({ws: [
    [delta("正文" + phrase)],
    [...replay, delta("第二段" + phrase)],
    [...replay, delta("结束"), end],
  ]})
  assert.equal(content(r), "正文" + phrase + "第二段" + phrase + "结束")
  assert.equal(r.diag.resume_dropped_bytes, Buffer.byteLength(phrase) * 2)
  assert.equal(r.diag.continues, 2)
  assert.equal(r.diag.stalled_continues, 0)
})
test("a two-scalar emoji repeat does not meet the character floor", () => {
  const pair = "🌍🌎"
  const r = run({ws: [[delta("intro" + pair)], [delta(pair + "next"), end]]})
  assert.equal(content(r), "intro" + pair + pair + "next")
  assert.equal(r.diag.resume_dropped_bytes, 0)
})
test("idle recovery over HTTP uses the same filtering and cancellation rules", () => {
  for (const status of [504, 499]) {
    const first = sse(partial)
    first.readError = {status, code:"timeout", message:"脚本上游响应空闲超时"}
    const r = run({transport: "http-sse", http: [first, sse(...resume)]})
    if (status === 499) {
      assert.equal(r.output.error.status, 499)
      assert.equal(r.requests.length, 1)
    } else {
      assert.equal(r.diag.continues, 1)
      assert.equal(content(r), partial.delta + " next")
    }
  }
})
test("host classification only emits integer or null upstream codes", () => {
  for (const [status, code, expected, kind] of [
    [401, "unauthorized", null, "token_expired"],
    [429, "rate_limit_exceeded", null, "quota_limited"],
    [400, "content_filter", null, "content_blocked"],
    [502, 1012, 1012, "fatal"], [502, "1012", 1012, "fatal"],
    [502, undefined, null, "fatal"],
  ]) {
    const {output} = run({method: "classify", params: {status, body: {error: {code}}}})
    assert.equal(output.result.kind, kind)
    assert.equal(output.result.upstream_code, expected)
  }
})
test("partial output never advises the host to replay the whole answer", () => {
  const r = run({ws: [[partial], []], maxStreamContinues: 1})
  assert.equal(r.output.error.code, "codex_partial_stream")
  assert.equal(r.diag.outcome, "partial")
  for (const body of [r.output.error, {error: r.output.error}]) {
    const params = {status: 502, body}
    assert.equal(run({method:"error.policy", params}).output.result.stop, true)
    assert.equal(run({method:"retry.decision", params}).output.result.action, "stop")
  }
  const early = run({ws: [[]], maxStreamContinues: 0})
  assert.equal(early.output.error.code, "codex_ws_closed")
  assert.equal(early.diag.outcome, "rejected")
})
// ── 5 小时窗口自动激活 ──────────────────────────────────────────────
const usageReport = (overlap) => ({status: 200, body: {
  plan_type: "plus",
  rate_limit: {allowed: true,
    primary_window: {used_percent: overlap.used, limit_window_seconds: 18000, reset_at: overlap.reset},
    secondary_window: {used_percent: 10, limit_window_seconds: 604800, reset_at: overlap.reset + 400000}},
  credits: {has_credits: false, balance: 0}
}})
const usageNo5h = () => ({status: 200, body: {
  plan_type: "plus",
  rate_limit: {allowed: true, secondary_window: {used_percent: 10, limit_window_seconds: 604800}}
}})
const activationSettings = {autoActivateMaxOutput: 16, autoActivateIntervalMinutes: 10}
const taskRun = (ledger = null, extra = {}) => run({method: "tasks.run",
  params: {task: "codex-5h-activate", account: "acct", scheduled_at: now, manual: true},
  ledger, settings: activationSettings, ...extra})

test("tasks.list declares the 5h activation task disabled by default", () => {
  const r = run({method: "tasks.list", params: {account: "acct"}})
  const task = r.output.result.find(t => t.id === "codex-5h-activate")
  assert.ok(task)
  assert.equal(task.enabled, false)
  assert.equal(task.interval_ms, 600000)
  const c = run({method: "tasks.categories", params: {account: "acct"}})
  assert.equal(c.output.result["codex-5h-activate"], "maintenance")
})

test("tasks.run skips accounts without a 5h window without spending", () => {
  const r = taskRun(null, {http: [usageNo5h()]})
  assert.equal(r.output.result.success, true)
  assert.match(r.output.result.message, /没有 5 小时窗口/)
  assert.equal(r.requests.filter(p => String(p.url).includes("/codex/responses")).length, 0)
})

test("tasks.run waits when the 5h window is exhausted", () => {
  const reset = now + 3600000
  const r = taskRun(null, {http: [usageReport({used: 100, reset})]})
  assert.equal(r.output.result.success, true)
  assert.match(r.output.result.message, /已用尽/)
  assert.equal(r.requests.filter(p => String(p.url).includes("/codex/responses")).length, 0)
})

test("tasks.run activates an available window and records expiry", () => {
  const reset = now + 1000
  const r = taskRun(null, {
    http: [usageReport({used: 5, reset}), sse({type: "response.completed", response: {}})],
  })
  assert.equal(r.output.result.success, true)
  assert.match(r.output.result.message, /已激活/)
  const posts = r.requests.filter(p => String(p.url).includes("/codex/responses"))
  assert.equal(posts.length, 1)
  assert.equal(posts[0].decodedBody.max_output_tokens, 16)
})

test("tasks.run does not re-activate the same window while active", () => {
  const ledger = {state: "activated", activeUntil: now + 1800000, activatedAt: now - 1000}
  const r = taskRun(ledger)
  assert.equal(r.output.result.success, true)
  assert.match(r.output.result.message, /激活中/)
  assert.equal(r.requests.length, 0)
})

test("tasks.run retries after expiry and activates again", () => {
  const ledger = {state: "activated", activeUntil: now - 1, activatedAt: now - 1800001}
  const r = taskRun(ledger, {
    http: [usageReport({used: 1, reset: now + 500}), sse({type: "response.completed", response: {}})],
  })
  assert.match(r.output.result.message, /已激活/)
  assert.equal(r.requests.filter(p => String(p.url).includes("/codex/responses")).length, 1)
})

test("tasks.run reports unconfirmed activation without failing the task", () => {
  const r = taskRun(null, {
    http: [usageReport({used: 5, reset: now + 1000}),
      sse({type: "error", error: {message: "boom"}})],
  })
  assert.equal(r.output.result.success, true)
  assert.match(r.output.result.message, /未成功|重试/)
})
test("usage.query exposes a read-only activation summary", () => {
  const usage = {plan_type: "plus", rate_limit: {allowed: true,
    primary_window: {used_percent: 40, limit_window_seconds: 18000, reset_at: now + 100000}}}
  const r = run({method: "usage.query", http: [{body: usage}, {body: {}}],
    ledger: {state: "activated", activeUntil: now + 5000, activatedAt: now - 1000}})
  assert.equal(r.output.error, undefined)
  assert.equal(r.output.result.activation.state, "activated")
  assert.equal(r.output.result.activation.remainingPercent, 60)
})