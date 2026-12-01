#!/usr/bin/env bash
# Regression check: the x86_64 release binary must run on a pre-MOVBE CPU
# (Sandy Bridge: SSE4.2/AVX/AES, NO movbe, avx2, bmi1/2, adx) and complete a
# real TLS handshake there.
#
# Background: the fleet zoder binary SIGILL'd (exit 132) on Ivy Bridge / Sandy
# Bridge the moment it opened HTTPS (the update check), although `--version`
# and plain-HTTP routes worked. Root cause: ring 0.17.14's AES-GCM C/asm was
# compiled by the `cc` crate from the *host* compiler, which ignored the
# repo's `-C target-cpu=x86-64-v2` rustflag and emitted `movbe`/AVX2 on a
# v3-baseline image; ring's runtime CPUID dispatch reached that code on
# MOVBE-less CPUs. See docs/adr/ADR-x86-64-v2-ring-c-asm.md.
#
# This script fails on the BASE artifact (it SIGILLs under `-cpu SandyBridge`)
# and passes on the fixed one. It exercises the exact code path that crashed:
# a TLS client handshake against a local HTTPS server, driven through zoder's
# own reqwest/rustls stack via `zoder health --probe` against a provider whose
# base_url points at that server.
#
# Usage: scripts/ci/qemu-legacy-cpu-tls.sh /path/to/zoder
# Requires: qemu-user (qemu-x86_64), openssl, python3. Skips cleanly (exit 0
# with a "skip" line) when qemu-x86_64 is unavailable, so a host without it is
# not a false failure — CI installs qemu-user-static.
set -euo pipefail

BIN="${1:-}"
if [ -z "$BIN" ] || [ ! -f "$BIN" ]; then
  echo "usage: $0 /path/to/zoder" >&2
  exit 2
fi

QEMU="$(command -v qemu-x86_64 || command -v qemu-x86_64-static || true)"
if [ -z "$QEMU" ]; then
  echo "skip  qemu-x86_64 not installed: legacy-CPU TLS regression skipped"
  exit 0
fi
if ! command -v openssl >/dev/null 2>&1; then
  echo "skip  openssl not installed: legacy-CPU TLS regression skipped"
  exit 0
fi

# Scratch under the repository checkout (or an explicit override), never
# /tmp or /var/tmp: the CI runner's working dir is persistent and the job
# rules forbid off-workspace temp. `mktemp -d` on a directory we control keeps
# the work dir unique per run; the trap removes it.
ROOT="${QEMU_LEGACY_TLS_DIR:-$PWD/.qemu-legacy-tls}"
mkdir -p "$ROOT"
WORK="$(mktemp -d "$ROOT/run.XXXXXX")"
SERVER_PID=""
cleanup() {
  [ -n "$SERVER_PID" ] && kill "$SERVER_PID" 2>/dev/null || true
  rm -rf "$WORK"
  # Remove the scratch root too when we created it (leaves nothing behind in
  # the checkout); an operator-supplied QEMU_LEGACY_TLS_DIR is left in place.
  [ -z "${QEMU_LEGACY_TLS_DIR:-}" ] && rmdir "$ROOT" 2>/dev/null || true
}
trap cleanup EXIT

# `-cpu SandyBridge` in qemu-user enables exactly the ISA of a 2nd-gen Core i5
# (cyclops i5-2415M): sse4.2/avx/aes/pclmulqdq, and NOT movbe/avx2/bmi*/adx.
# That is the class of CPU the fleet crashes on.
LEGACY_CPU="SandyBridge"

pass=0
fail=0
ok()  { printf 'ok    %s\n' "$1"; pass=$((pass + 1)); }
bad() { printf 'FAIL  %s\n' "$1"; fail=$((fail + 1)); }

# --- 1. `<binary> --version` under the legacy CPU ----------------------------
# Binary-agnostic canary: a SIGILL inside any statically-linked init (ring's
# perlasm / cc-compiled objects) trips here first. Any binary that answers
# `--version` on exit 0 is proven to execute on the emulated CPU; a SIGILL
# shows up as exit 132.
ver_out="$("$QEMU" -cpu "$LEGACY_CPU" "$BIN" --version 2>&1)" && ver_rc=0 || ver_rc=$?
if [ "$ver_rc" -eq 0 ] && [ -n "$ver_out" ]; then
  ok "$(basename "$BIN") --version under -cpu $LEGACY_CPU ($ver_out)"
else
  bad "$(basename "$BIN") --version under -cpu $LEGACY_CPU exited $ver_rc: $ver_out"
fi

# --- 2. Real TLS handshake under the legacy CPU ------------------------------
SRV="127.0.0.1"
PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"

openssl req -x509 -newkey rsa:2048 -nodes -days 1 \
  -subj "/CN=$SRV" -addext "subjectAltName=IP:$SRV" \
  -keyout "$WORK/key.pem" -out "$WORK/cert.pem" >/dev/null 2>&1

# Minimal HTTPS server: loads the TLS context, signals readiness, then serves
# exactly one request and exits. Written to the scratch dir.
cat >"$WORK/tls_server.py" <<'PY'
import http.server
import ssl
import sys

port, key, cert, ready = int(sys.argv[1]), sys.argv[2], sys.argv[3], sys.argv[4]

class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(b'{"data":[]}')
    def log_message(self, *_a):
        pass

httpd = http.server.HTTPServer(("127.0.0.1", port), H)
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain(certfile=cert, keyfile=key)
httpd.socket = ctx.wrap_socket(httpd.socket, server_side=True)
open(ready, "w").close()
httpd.timeout = 30
httpd.handle_request()
PY

READY="$WORK/ready"
python3 "$WORK/tls_server.py" "$PORT" "$WORK/key.pem" "$WORK/cert.pem" "$READY" &
SERVER_PID=$!
for _ in $(seq 1 100); do
  [ -f "$READY" ] && break
  sleep 0.1
done

if [ ! -f "$READY" ]; then
  bad "local TLS test server did not start"
else
  # A config whose single provider points at the local HTTPS server. The
  # provider uses kind=openai-chat, so `health --probe --all` issues a real
  # `GET /v1/models` over TLS through reqwest/rustls/ring — the handshake that
  # SIGILLs on a MOVBE-less CPU when ring was miscompiled. Cert verification
  # may fail AFTER the handshake (a self-signed cert, and rustls uses
  # webpki-roots), but the SIGILL happens during the handshake itself, which
  # is what this asserts. Health reports the failure and exits non-zero; only
  # a signal death (132) is a test failure.
  cat >"$WORK/config.json" <<JSON
{
  "providers": [
    {
      "id": "local-tls",
      "base_url": "https://$SRV:$PORT/v1",
      "kind": "openai-chat",
      "auth": { "type": "none" },
      "billing": "free",
      "serves": ["local-"]
    }
  ],
  "default_provider": "local-tls",
  "corpus_path": "$WORK/corpus.json",
  "ledger_path": "$WORK/ledger.jsonl",
  "health_path": "$WORK/health.json",
  "free_api_hosts": ["127.0.0.1"]
}
JSON

  tls_out="$("$QEMU" -cpu "$LEGACY_CPU" env \
      "ZODER_HOME=$WORK" \
      "$BIN" health --probe --all 2>&1)" && tls_rc=0 || tls_rc=$?

  if printf '%s' "$tls_out" | grep -qiE 'illegal instruction|uncaught target signal 4|invalid opcode|SIGILL'; then
    bad "TLS handshake under -cpu $LEGACY_CPU hit an illegal instruction: $(printf '%s' "$tls_out" | head -1)"
  elif [ "$tls_rc" -eq 132 ] || [ "$tls_rc" -eq 139 ]; then
    bad "TLS handshake under -cpu $LEGACY_CPU died with a signal (exit $tls_rc)"
  else
    ok "TLS handshake under -cpu $LEGACY_CPU ran without SIGILL (exit $tls_rc)"
  fi
fi

echo ""
echo "$pass passed; $fail failed"
[ "$fail" -eq 0 ]
