#!/bin/sh
# Build a Profile-Guided Optimization (PGO) release binary for `dymini-edge`.
#
# Usage:
#   deploy/release/pgo-edge.sh [--target <triple>] [--builder cargo|zigbuild] [--train-secs 6]
#
# Requires Rust `llvm-tools` component (`rustup component add llvm-tools`) and
# `python3` (used to drive the local HTTP/HTTPS training workload).

set -eu

TARGET=""
BUILDER="cargo"
TRAIN_SECS=6

while [ $# -gt 0 ]; do
  case "$1" in
    --target)
      TARGET="$2"
      shift 2
      ;;
    --builder)
      BUILDER="$2"
      shift 2
      ;;
    --train-secs)
      TRAIN_SECS="$2"
      shift 2
      ;;
    *)
      echo "unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

RUST_LLVM_BIN="$(rustc --print target-libdir)/../bin"
LLVM_PROFDATA=""
if [ -x "$RUST_LLVM_BIN/llvm-profdata" ]; then
  LLVM_PROFDATA="$RUST_LLVM_BIN/llvm-profdata"
elif command -v llvm-profdata >/dev/null 2>&1; then
  LLVM_PROFDATA="$(command -v llvm-profdata)"
else
  echo "error: llvm-profdata not found; install via 'rustup component add llvm-tools'" >&2
  exit 1
fi

WORK_DIR="$(mktemp -d)"
cleanup() {
  rm -rf "$WORK_DIR"
}
trap cleanup EXIT

PROF_DIR="$WORK_DIR/profraw"
PROF_DATA="$WORK_DIR/merged.profdata"
mkdir -p "$PROF_DIR" "$WORK_DIR/certs"

BIN_PATH="target/release-edge/dymini-edge"
TRAIN_BIN_PATH="target/release-edge/dymini-edge"
if [ -n "$TARGET" ]; then
  BIN_PATH="target/$TARGET/release-edge/dymini-edge"
fi

run_final_cargo() {
  if [ "$BUILDER" = "zigbuild" ]; then
    if [ -n "$TARGET" ]; then
      cargo zigbuild --profile release-edge -p dymini-panel-edge --bin dymini-edge --target "$TARGET"
    else
      cargo zigbuild --profile release-edge -p dymini-panel-edge --bin dymini-edge
    fi
  else
    if [ -n "$TARGET" ]; then
      cargo build --profile release-edge -p dymini-panel-edge --bin dymini-edge --target "$TARGET"
    else
      cargo build --profile release-edge -p dymini-panel-edge --bin dymini-edge
    fi
  fi
}

echo "==> [1/4] Building native PGO-instrumented dymini-edge..."
# Always build the instrumented training binary with the native host toolchain:
# zig cc rejects rustc's `-u __llvm_profile_runtime` linker flag on musl, while
# the resulting `.profdata` applies cleanly to `-Cprofile-use` on musl/zigbuild.
RUSTFLAGS="${RUSTFLAGS:-} -Cprofile-generate=$PROF_DIR" \
  cargo build --profile release-edge -p dymini-panel-edge --bin dymini-edge

echo "==> [2/4] Running representative training workload (${TRAIN_SECS}s)..."
python3 - "$WORK_DIR" "$TRAIN_BIN_PATH" "$TRAIN_SECS" <<'PY'
import http.client
import json
import os
import signal
import socket
import ssl
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

work_dir, bin_path, train_secs = sys.argv[1], sys.argv[2], int(sys.argv[3])

def free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]

origin_port = free_port()
http_port = free_port()
https_port = free_port()
metrics_port = free_port()

BODY_SMALL = b"x" * 128
BODY_ASSET = b"a" * 4096

class Origin(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    disable_nagle_algorithm = True
    def log_message(self, fmt, *args):
        pass
    def do_GET(self):
        body = BODY_ASSET if self.path.startswith("/assets/") else BODY_SMALL
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "public, max-age=60")
        self.end_headers()
        self.wfile.write(body)

server = ThreadingHTTPServer(("127.0.0.1", origin_port), Origin)
origin_thread = threading.Thread(target=server.serve_forever, daemon=True)
origin_thread.start()

cert_dir = os.path.join(work_dir, "certs")
has_tls = False
if subprocess.run(["which", "openssl"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0:
    res = subprocess.run([
        "openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1",
        "-keyout", os.path.join(cert_dir, "site.key"),
        "-out", os.path.join(cert_dir, "site.crt"),
        "-days", "1", "-nodes", "-subj", "/CN=pgo.example.com",
        "-addext", "subjectAltName=DNS:pgo.example.com"
    ], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    has_tls = (res.returncode == 0)

routes = {
    "routes": [
        {
            "name": "pgo-https",
            "host": "pgo.example.com",
            "path_prefix": "/",
            "container": "localhost",
            "port": origin_port,
            "https_redirect": False,
            "tls": "custom" if has_tls else "none",
            "gate": True,
            "access_handoff": False,
            "access_required": False,
            "access_bypass_paths": [],
        },
        {
            "name": "pgo-http",
            "host": "plain.example.com",
            "path_prefix": "/",
            "container": "localhost",
            "port": origin_port,
            "https_redirect": False,
            "tls": "none",
            "gate": True,
            "access_handoff": False,
            "access_required": False,
            "access_bypass_paths": [],
        },
    ],
    "certificates": (
        [{"cert_file": "/etc/dymini-panel/traefik/certs/site.crt", "key_file": "/etc/dymini-panel/traefik/certs/site.key"}]
        if has_tls else []
    ),
    "gate": None,
    "tunnel_hosts": [],
    "rate_limits": [
        {
            "id": "pgo-rl",
            "host": "pgo.example.com",
            "path_prefix": "/api/",
            "methods": ["GET"],
            "limit": 100000,
            "window_secs": 1,
            "burst": 100000,
            "key": "ip",
            "header_name": "",
        }
    ],
}
routes_path = os.path.join(work_dir, "routes.json")
with open(routes_path, "w") as f:
    json.dump(routes, f)

cache_doc = {
    "version": 1,
    "memory_max_bytes": 16 * 1024 * 1024,
    "sites": [{
        "host": "pgo.example.com",
        "path_prefix": "/",
        "upstream": f"127.0.0.1:{origin_port}",
        "policy": "assets",
    }],
    "policies": [{
        "id": "assets",
        "name": "Assets",
        "max_object_bytes": 1024 * 1024,
        "rules": [{
            "name": "assets",
            "match": {"path_prefixes": ["/assets/"]},
            "action": {"mode": "cache", "ttl_secs": 60, "respect_origin": True},
        }],
    }],
}
cache_path = os.path.join(work_dir, "cache.json")
with open(cache_path, "w") as f:
    json.dump(cache_doc, f)

env = os.environ.copy()
env["RUST_LOG"] = "warn"
env["LLVM_PROFILE_FILE"] = os.path.join(work_dir, "profraw", "edge-%p-%m.profraw")

edge = subprocess.Popen(
    [
        bin_path,
        "--config", routes_path,
        "--certificate-dir", cert_dir,
        "--http", f"127.0.0.1:{http_port}",
        "--https", f"127.0.0.1:{https_port}",
        "--workers", "2",
        "--access-log", "errors",
        "--metrics-listen", f"127.0.0.1:{metrics_port}",
        "--cache-rules", cache_path,
    ],
    env=env,
    stdout=subprocess.DEVNULL,
    stderr=subprocess.PIPE,
)

try:
    ready = False
    for _ in range(50):
        if edge.poll() is not None:
            err_out = edge.stderr.read().decode("utf-8", errors="replace") if edge.stderr else ""
            raise RuntimeError(f"dymini-edge exited early during PGO training (rc={edge.returncode}): {err_out}")
        try:
            with socket.create_connection(("127.0.0.1", http_port), timeout=0.1):
                ready = True
                break
        except OSError:
            time.sleep(0.1)
    if not ready:
        raise RuntimeError("dymini-edge did not open listener during PGO training")

    stop_at = time.monotonic() + train_secs
    ssl_ctx = ssl._create_unverified_context()
    ok_requests = [0]
    ok_lock = threading.Lock()

    def worker(use_tls: bool):
        paths = ["/api/ping", "/assets/app.txt", "/assets/style.css", "/hello?a=1"]
        host_hdr = "pgo.example.com" if use_tls else "plain.example.com"
        idx = 0
        local_ok = 0
        while time.monotonic() < stop_at:
            try:
                if use_tls:
                    conn = http.client.HTTPSConnection("127.0.0.1", https_port, context=ssl_ctx, timeout=2)
                    raw = socket.create_connection(("127.0.0.1", https_port), timeout=2)
                    raw.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                    conn.sock = ssl_ctx.wrap_socket(raw, server_hostname="pgo.example.com")
                else:
                    conn = http.client.HTTPConnection("127.0.0.1", http_port, timeout=2)
                    conn.connect()
                    conn.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                for _ in range(250):
                    if time.monotonic() >= stop_at:
                        break
                    p = paths[idx & 3]
                    idx += 1
                    conn.putrequest("GET", p, skip_host=True)
                    conn.putheader("Host", host_hdr)
                    conn.endheaders()
                    resp = conn.getresponse()
                    resp.read()
                    if resp.status == 200:
                        local_ok += 1
                conn.close()
            except Exception:
                time.sleep(0.01)
        with ok_lock:
            ok_requests[0] += local_ok

    def h2_worker():
        urls = [
            f"https://pgo.example.com:{https_port}/api/ping",
            f"https://pgo.example.com:{https_port}/assets/app.txt",
            f"https://pgo.example.com:{https_port}/hello?h2=1",
        ] * 40
        local_ok = 0
        while time.monotonic() < stop_at:
            res = subprocess.run(
                [
                    "curl", "-sk", "--http2", "--parallel", "--parallel-max", "16",
                    "--resolve", f"pgo.example.com:{https_port}:127.0.0.1",
                    "-o", os.devnull,
                ] + urls,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=max(5, train_secs + 5),
            )
            if res.returncode == 0:
                local_ok += len(urls)
            else:
                break
        with ok_lock:
            ok_requests[0] += local_ok

    threads = [
        threading.Thread(target=worker, args=(False,)),
        threading.Thread(target=worker, args=(False,)),
    ]
    if has_tls:
        threads.extend([
            threading.Thread(target=worker, args=(True,)),
            threading.Thread(target=worker, args=(True,)),
        ])
        if subprocess.run(["which", "curl"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0:
            threads.append(threading.Thread(target=h2_worker))
    for t in threads:
        t.start()
    for t in threads:
        t.join()

    if ok_requests[0] < 500:
        raise RuntimeError(f"PGO training completed too few successful requests ({ok_requests[0]})")
    print(f"    PGO training completed {ok_requests[0]} HTTP/HTTPS/H2 requests", flush=True)

    try:
        m = http.client.HTTPConnection("127.0.0.1", metrics_port, timeout=2)
        m.request("GET", "/metrics")
        m.getresponse().read()
        m.request("GET", "/stats")
        m.getresponse().read()
        m.close()
    except Exception:
        pass
finally:
    edge.send_signal(signal.SIGTERM)
    try:
        edge.wait(timeout=10)
    except subprocess.TimeoutExpired:
        edge.kill()
        edge.wait()
    server.shutdown()
PY

set -- "$PROF_DIR"/*.profraw
if [ ! -f "$1" ]; then
  echo "error: no .profraw files produced during PGO training" >&2
  exit 1
fi

echo "==> [3/4] Merging $# PGO profile(s)..."
"$LLVM_PROFDATA" merge -o "$PROF_DATA" "$@"

echo "==> [4/4] Building final PGO-optimized dymini-edge..."
RUSTFLAGS="${RUSTFLAGS:-} -Cprofile-use=$PROF_DATA -Cllvm-args=-pgo-warn-missing-function=false" run_final_cargo

ls -lh "$BIN_PATH"
