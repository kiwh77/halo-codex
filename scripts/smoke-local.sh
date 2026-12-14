#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
export HALO_CODEX_EXPECTED_VERSION="${HALO_CODEX_EXPECTED_VERSION:-$VERSION}"
export AGENT2API_HOST="${AGENT2API_HOST:-http://127.0.0.1:3065}"

python3 -u - <<'PY'
import json, os, pathlib, sys, time, urllib.error, urllib.request

HOST = os.environ["AGENT2API_HOST"].rstrip("/")
EXPECT = os.environ["HALO_CODEX_EXPECTED_VERSION"]
PROVIDER = "halo-codex"
PACK = "agent2api-wasm-halo-codex"

key = os.environ.get("AGENT2API_API_KEY")
cfg = pathlib.Path.home() / ".agent2api" / "config.json"
if not key and cfg.exists():
    data = json.loads(cfg.read_text())
    key = data.get("apiKey") or data.get("api_key")
if not key:
    creds = pathlib.Path.home() / ".dsh" / ".credentials.yaml"
    if creds.exists():
        try:
            import yaml  # type: ignore

            refs = (yaml.safe_load(creds.read_text()) or {}).get("refs") or {}
            key = refs.get("AGENT2API_API_KEY")
        except Exception:
            key = None
if not key:
    print(
        "FAIL: set AGENT2API_API_KEY, ~/.agent2api/config.json apiKey, or .dsh credentials",
        file=sys.stderr,
    )
    raise SystemExit(2)

# Match Agent2API builtin Codex client catalog (product token in UA).
# Keep the version segment aligned with src/config.rs DEFAULT_CLIENT_VERSION.
CLIENT_UA = os.environ.get(
    "HALO_CODEX_SMOKE_UA",
    f"codex_cli_rs/0.177.4 (Halo-Codex-smoke-{os.getpid()}; darwin)",
)
H = {
    "Authorization": f"Bearer {key}",
    "Content-Type": "application/json",
    "User-Agent": CLIENT_UA,
}


def call(method, path, body=None, timeout=120, stream=False, headers=None):
    data = None if body is None else json.dumps(body).encode()
    req_headers = dict(H)
    if headers:
        req_headers.update(headers)
    req = urllib.request.Request(
        f"{HOST}{path}", data=data, headers=req_headers, method=method
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            if stream:
                chunks = []
                while True:
                    line = resp.readline()
                    if not line:
                        break
                    text = line.decode("utf-8", "replace")
                    chunks.append(text)
                    if text.strip() == "data: [DONE]":
                        break
                return resp.status, "".join(chunks)
            raw = resp.read().decode()
            return resp.status, json.loads(raw) if raw else None
    except urllib.error.HTTPError as err:
        raw = err.read().decode("utf-8", "replace")
        try:
            payload = json.loads(raw) if raw else raw
        except json.JSONDecodeError:
            payload = raw
        return err.code, payload


def fail(msg):
    print(f"FAIL: {msg}", file=sys.stderr)
    raise SystemExit(1)


def ok(msg):
    print(f"OK: {msg}")


def check_models_refresh(status, response):
    if status != 200 or not isinstance(response, dict):
        fail(f"models.refresh HTTP {status}: {response}")
    result = response.get("data", response)
    if not isinstance(result, dict) or (not result.get("results") and result.get("failed")) or response.get("success") is False:
        fail("models.refresh reported a failure")
    rows = result.get("results") or []
    if rows:
        if any(row.get("provider") == PROVIDER and row.get("status") in {"refreshed", "unchanged"} for row in rows):
            return
    elif result.get("refreshed") or (
        result.get("refreshed") is False and result.get("count", 0) > 0 and not result.get("message")
    ):
        return
    fail("models.refresh did not report a refreshed or unchanged catalog")


def assistant_text(status, raw, label):
    if status != 200 or not isinstance(raw, str):
        fail(f"{label} HTTP {status}: {raw}")
    parts = []
    finished = done = False
    for line in raw.splitlines():
        if not line.startswith("data:"):
            continue
        payload = line[5:].strip()
        if payload == "[DONE]":
            done = True
            break
        if not payload:
            continue
        try:
            event = json.loads(payload)
        except json.JSONDecodeError:
            fail(f"{label} returned invalid SSE JSON")
        if not isinstance(event, dict) or event.get("error") is not None or event.get("type") == "error":
            fail(f"{label} returned an error event")
        for choice in event.get("choices") or []:
            finish = choice.get("finish_reason")
            if finish in {"content_filter", "error"}:
                fail(f"{label} finished with {finish}")
            finished |= bool(finish)
            content = (choice.get("delta") or {}).get("content")
            if isinstance(content, str):
                parts.append(content)
    text = "".join(parts)
    if not text.strip() or not finished or not done:
        fail(f"{label} missing text, finish_reason, or [DONE]")
    return text


status, plugins = call("GET", "/api/plugins")
if status != 200:
    fail(f"plugins HTTP {status}: {plugins}")
packs = ((plugins.get("data") or plugins).get("packs") or [])
pack = next((item for item in packs if item.get("id") == PACK), None)
if not pack:
    fail(f"pack {PACK} not installed")
phase = (pack.get("startup") or {}).get("phase")
if pack.get("version") != EXPECT or phase != "ready":
    fail(f"pack version/phase want {EXPECT}/ready got {pack.get('version')}/{phase}")
ok(f"plugin {EXPECT} ready")

status, refresh = call("POST", "/api/models/refresh", {"provider": PROVIDER, "force": True})
check_models_refresh(status, refresh)
ok("models.refresh returned a usable catalog")
status, models = call("GET", "/v1/models")
if status != 200:
    fail(f"models HTTP {status}")
# Agent2API can collapse several providers under the canonical owner.
# Model names are candidates only. Verify each actual route against stats.
chat_models = [r["id"] for r in models.get("data", []) if r.get("id") and r.get("kind") != "image"]
model = os.environ.get("HALO_CODEX_SMOKE_MODEL", "gpt-6-luna")
if model not in chat_models:
    fail(f"{model} missing from /v1/models")

status, accounts = call("GET", "/api/accounts?includeHidden=true")
if status != 200:
    fail(f"accounts HTTP {status}: {accounts}")
account = next(
    (
        item
        for item in ((accounts.get("data") or accounts).get("accounts") or [])
        if item.get("provider") == PROVIDER and item.get("enabled")
    ),
    None,
)
if not account:
    fail("no enabled halo-codex account")
account_id = account["id"]
ok(f"account enabled canRefresh={account.get('canRefresh')}")

# Rewrite public name/email from nested JWT claims (fixes stale "Halo Codex" labels).
status, refreshed = call("POST", "/api/accounts/refresh", {"id": account_id}, timeout=90)
if status != 200:
    fail(f"account.refresh HTTP {status}: {refreshed}")
status, accounts = call("GET", "/api/accounts?includeHidden=true")
if status != 200:
    fail(f"accounts recheck HTTP {status}: {accounts}")
account = next(
    (
        item
        for item in ((accounts.get("data") or accounts).get("accounts") or [])
        if item.get("id") == account_id
    ),
    None,
)
if not account:
    fail("halo-codex account missing after refresh")
account_name = (
    account.get("displayName")
    or account.get("name")
    or account.get("email")
    or account.get("loginName")
    or ""
)
if account_name.strip() in {"", "Halo Codex"} or "@" not in account_name:
    fail(f"account display name still generic after refresh: {account_name!r}")
ok("account label verified")

status, usage_start = call(
    "POST",
    "/api/accounts/usage/start",
    {"accountIds": [account_id]},
)
if status != 200:
    fail(f"usage.start HTTP {status}: {usage_start}")

usage_ok = False
last = None
for _ in range(40):
    status, snap = call("GET", "/api/accounts/usage/snapshot")
    if status != 200:
        time.sleep(0.5)
        continue
    data = snap.get("data") or snap
    results = data.get("results") or []
    if isinstance(results, dict):
        row = results.get(account_id) or {}
    else:
        row = next((item for item in results if item.get("id") == account_id), {}) or {}
    usage = row.get("usage") if isinstance(row.get("usage"), dict) else row
    last = usage if isinstance(usage, dict) else row
    if row and not row.get("error") and isinstance(last, dict) and (
        last.get("windows")
        or last.get("credits")
        or last.get("subscription")
        or last.get("quotaSources")
        or last.get("plan")
        or last.get("available") is not None
    ):
        usage_ok = True
        break
    queries = data.get("queries") or []
    active = next((q for q in queries if q.get("id") == account_id), None)
    if active and active.get("error"):
        fail(f"usage query error: {active.get('error')}")
    if active and active.get("status") in {"queued", "running", None}:
        time.sleep(0.5)
        continue
    time.sleep(0.5)
if not usage_ok:
    fail(f"usage snapshot empty/failed: {json.dumps(last, ensure_ascii=False)[:300]}")
ok(
    f"usage available={last.get('available')} windows={len(last.get('windows') or [])} "
    f"credits={bool(last.get('credits'))}"
)

# Host rotate/sticky can land gpt-6-luna on another provider (e.g. halo-cursor).
# Temporarily disable competing enabled accounts that advertise the same model.
paused = []


def competing_accounts(target_model):
    status, groups = call("GET", "/api/routing/groups")
    if status != 200:
        fail(f"routing.groups HTTP {status}: {groups}")
    catalog = ((groups.get("data") or groups).get("catalog") or [])
    rivals = {
        item.get("provider")
        for item in catalog
        if item.get("model") == target_model
        and item.get("enabled")
        and item.get("provider")
        and item.get("provider") != PROVIDER
        and (item.get("accountCount") or 0) > 0
    }
    if not rivals:
        return []
    status, rows = call("GET", "/api/accounts?includeHidden=true")
    if status != 200:
        fail(f"accounts for route pin HTTP {status}: {rows}")
    return [
        item
        for item in ((rows.get("data") or rows).get("accounts") or [])
        if item.get("enabled") and item.get("provider") in rivals
    ]


def pause_competitors(target_model):
    for item in competing_accounts(target_model):
        status, body = call("PATCH", f"/api/accounts/{item['id']}", {"enabled": False})
        if status != 200:
            fail(f"disable competitor {item.get('provider')} HTTP {status}: {body}")
        paused.append(item["id"])
        ok(f"paused competitor {item.get('provider')} for model {target_model}")


def restore_competitors():
    while paused:
        account = paused.pop()
        status, body = call("PATCH", f"/api/accounts/{account}", {"enabled": True})
        if status != 200:
            print(
                f"WARN: re-enable {account} HTTP {status}: {body}",
                file=sys.stderr,
            )
        else:
            ok(f"restored competitor account {account}")


pause_competitors(model)

def host_entry(ua):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        status, stats = call("GET", "/api/stats/requests?limit=80")
        if status != 200:
            fail(f"stats.requests HTTP {status}")
        entries = (stats.get("data") or stats).get("entries") or []
        for entry in entries:
            if (entry.get("clientEvidence") or {}).get("userAgent") != ua:
                continue
            if not entry.get("status"):
                continue
            if entry.get("provider") != PROVIDER or entry.get("accountId") != account_id:
                fail(f"unexpected route: provider={entry.get('provider')} model={entry.get('model')}")
            if entry["status"] != 200 or entry.get("providerLabel") != "Halo Codex":
                fail(f"unexpected request stats: status={entry['status']} label={entry.get('providerLabel')}")
            if "@" not in (entry.get("accountName") or ""):
                fail("request account label missing")
            if "codex" not in (entry.get("client") or "").lower() and "codex" not in (entry.get("clientLabel") or "").lower():
                fail("host did not recognize the Codex client")
            return entry
        time.sleep(0.25)
    fail("no matching request in host stats")


def chat(label, messages, limit, timeout=180):
    ua = f"{CLIENT_UA} smoke/{time.time_ns()}"
    status, stream = call("POST", "/v1/chat/completions",
        {"model": model, "stream": True, "messages": messages, "max_tokens": limit},
        timeout=timeout, stream=True, headers={"User-Agent": ua})
    entry = host_entry(ua)
    text = assistant_text(status, stream, label)
    prefix = ": halo-codex-diagnostics "
    records = [json.loads(line[len(prefix):]) for line in stream.splitlines() if line.startswith(prefix)]
    if len(records) != 1:
        fail(f"{label}: missing or ambiguous diagnostics")
    record = records[0]
    if record.get("outcome") != "finished" or record.get("end_reason") not in {"stop", "length"}:
        fail(f"{label}: abnormal completion")
    ok(f"{label} {model} via {PROVIDER} {record['transport']} chars={len(text)} end={record['end_reason']}")
    return text, record, entry


try:
    # Use a fresh content hash per run and reuse it for all three requests.
    messages = [{"role": "user", "content": f"冒烟测试 {time.time_ns()}。只回：ready"}]
    reply, _, _ = chat("basic", messages, 32)
    messages.extend(
        [{"role": "assistant", "content": reply}, {"role": "user", "content": "重复上一条回答"}]
    )
    reply, _, _ = chat("multi-turn", messages, 32)
    # Preserve the first user message for hosts with content-based session affinity.
    # The long test still opens a new stream and uses only its own diagnostics.
    messages.append({"role": "assistant", "content": reply})

    target = float(os.environ.get("HALO_CODEX_LUNA_LONG_SECONDS", "40"))
    if not 0 < target <= 3600:
        fail("long stream target must be in (0, 3600]")
    _, record, entry = chat(
        "long stream",
        messages
        + [
            {
                "role": "user",
                "content": (
                    "请编写一份详尽的中文软件测试实战手册，共二十节，每节至少四百字。"
                    "逐节讲解测试设计、具体案例、预期结果和故障排查。直接输出完整正文。"
                ),
            }
        ],
        12000,
        max(180, int(target) + 120),
    )
    if record.get("continues") != 0 or record.get("restarts") != 0:
        fail("single-connection test unexpectedly used recovery")
    if record.get("attempts") != 1 or entry.get("attempts") != 1:
        fail(
            f"expected a single connection, plugin attempts={record.get('attempts')} "
            f"host attempts={entry.get('attempts')}"
        )
    span = (record["elapsed_ms"] - record["first_output_ms"]) / 1000
    if span < target:
        print(
            f"SMOKE INCOMPLETE: single stream ended after {span:.1f}s (target {target:.1f}s)",
            file=sys.stderr,
        )
        raise SystemExit(3)
    ok(f"single stream {span:.1f}s from first output, one attempt")
    print("SMOKE PASS")
finally:
    restore_competitors()
PY
