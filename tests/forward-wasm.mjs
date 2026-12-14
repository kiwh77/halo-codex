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
              credentialChange, cancel, delay = 0, transport = "websocket"} = {}) {
  let account = {accessToken: "old", accountId: "acct", identity: "acct:acct",
    refreshToken: "refresh", expiresAt: now + 3600000, ...secret}
  let reply, instance, tick = now, frames, diag
  const calls = [], chunks = [], requests = [], buffers = new Map()
  const memory = () => Buffer.from(instance.exports.memory.buffer)
  function call(ptr, len) {
    const {method, params: p} = JSON.parse(memory().subarray(ptr, ptr + len))
    calls.push(method)
    let result = null, error
    switch (method) {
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
      case "settings.get": if (p.key === "transport") result = transport; break
      case "state.get": result = {revision: 0, schema: 1, compatible: true, value: null}; break
      case "state.compare_exchange": result = {updated: true}; break
      case "session.put": diag = p.value.at(-1); break
      case "session.get": case "catalog.get": case "stream.head": case "lock.release":
      case "ws.send": case "ws.close": case "http.close": break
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
        result = frames.length ? {type: "text", data: JSON.stringify(frames.shift())} : {type: "close"}
        break
      case "http.open": {
        requests.push(p)
        const config = http.shift()
        assert.ok(config, "unexpected HTTP request " + p.url)
        const id = String(requests.length)
        const bytes = typeof config.body === "string" ? config.body : JSON.stringify(config.body ?? {})
        buffers.set(id, [Buffer.from(bytes).toString("base64")])
        result = {id, status: config.status ?? 200, headers: {}}
        break
      }
      case "http.read": {
        const data = buffers.get(p.id).shift()
        result = data ? {data} : {done: true}; break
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
  return {output, calls, chunks, requests, diag, account}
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
    const r = run({transport, ws: [[text]], http: [sse(text)]})
    assert.equal(r.diag.outcome, "partial")
    assert.equal(r.diag.end_reason, r.output.error.code)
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
  assert.equal(r.output.error.code, "codex_http_closed")
  assert.equal(r.diag.outcome, "partial")
})
