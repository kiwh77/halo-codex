#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
NAME="$(sed -n 's/^ *"id": "\(.*\)".*/\1/p' pack.json | head -1)"
ZIP="${ROOT}/dist/${NAME}-${VERSION}-wasm32-unknown-unknown.zip"
export AGENT2API_HOST="${AGENT2API_HOST:-http://127.0.0.1:3065}"
export HALO_CODEX_ZIP="$ZIP"

if [[ ! -f "$ZIP" ]]; then
  ./scripts/pack.sh
fi

python3 - <<'PY'
import base64, hashlib, json, os, pathlib, urllib.parse, urllib.request, time

host = os.environ["AGENT2API_HOST"].rstrip("/")
zip_path = pathlib.Path(os.environ["HALO_CODEX_ZIP"])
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
    raise SystemExit(
        "set AGENT2API_API_KEY, ~/.agent2api/config.json apiKey, or .dsh credentials"
    )

headers = {"Authorization": f"Bearer {key}", "Content-Type": "application/json"}
archive = zip_path.read_bytes()
b64 = base64.b64encode(archive).decode()

def post(url, body, timeout=120):
    req = urllib.request.Request(url, data=json.dumps(body).encode(), headers=headers, method="POST")
    with urllib.request.urlopen(req, timeout=timeout) as response:
        return json.load(response)

preview = post(f"{host}/api/plugins/install?preview=true", {"packB64": b64})
pack = (preview.get("data") or preview)["preview"]
if pack["sha256"] != hashlib.sha256(archive).hexdigest():
    raise SystemExit("install preview SHA-256 mismatch")
print("preview", pack["id"], pack["version"])


def installed():
    req = urllib.request.Request(f"{host}/api/plugins", headers=headers)
    with urllib.request.urlopen(req, timeout=30) as response:
        data = json.load(response)
    packs = (data.get("data") or data).get("packs") or []
    return next((item for item in packs if item["id"] == pack["id"]), None)


def generation(item):
    return item.get("installedAt"), (item.get("startup") or {}).get("startedAt")


before = installed()

qs = urllib.parse.urlencode({
    "background": "true",
    "expected_id": pack["id"],
    "expected_version": pack["version"],
    "expected_sha256": pack["sha256"],
})
post(f"{host}/api/plugins/install?{qs}", {"packB64": b64})
for _ in range(40):
    current = installed()
    # A same-version background install can initially return the old ready instance.
    if current is None or (before and generation(current) == generation(before)):
        time.sleep(0.4)
        continue
    phase = (current.get("startup") or {}).get("phase")
    print(f"v={current.get('version')} phase={phase}")
    if current.get("version") == pack["version"] and phase == "ready":
        break
    time.sleep(0.4)
else:
    raise SystemExit("install did not become ready")
print("installed", pack["id"], pack["version"])
PY
