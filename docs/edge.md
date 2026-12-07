# Dymini Edge

Dymini Edge is a standalone Rust reverse proxy for Dymini Panel. It serves HTTP and HTTPS, selects routes by host and path, and streams request and response bodies to application containers. The proxy uses TLS SNI to select certificates and serves HTTP/1.1, HTTP/2, WebSockets and gRPC to HTTP/2 upstreams.

## Try Dymini Edge Beta

1. Open **System → Edge proxy** as an administrator and find the server you want to switch.
2. Select **Try Dymini Edge** and confirm. The server checks that the candidate has usable TLS material and can connect to the configured upstreams on its private Docker network before handing over the public listeners. Existing TCP and WebSocket connections may need to reconnect.
3. Wait for **Dymini Edge** to appear as the active proxy. Open your dashboard and one deployed app using their usual domains.

A failed handover restores the previous proxy on the server. Choose **Switch back to Traefik** for a manual rollback. A remote server needs a connected, up-to-date Panel agent. The switch uses the Edge image identified by the signed release manifest. For a development build, set `DYMINI_PANEL_EDGE_IMAGE` on the panel to your trusted image reference including its SHA-256 digest.

The switch covers Panel-managed HTTP and HTTPS routes, including Compose apps, cache, Basic Auth, and Panel Access. Managed Cloudflare Tunnel hostnames continue to use the private Rust origin. Custom Traefik listeners, TCP/UDP routers, and HTTP/3 are outside the Beta. Existing port bindings are preserved. Switch to Traefik before using installer options that change public port bindings.

Proxy latency percentiles (`p50`, `p95`, and `p99`) and dedicated proxy container CPU and memory usage are shown on **Statistics** and **Overview**.

Agents can read status with `get_v1_servers__id__edge_proxy` and request a switch with `put_v1_servers__id__edge_proxy`. See the [MCP guide](mcp.md#switching-the-edge-proxy) for scopes and polling.

## Standalone runtime

The runtime accepts a Panel route snapshot with `--config` and listens on ports 8080 and 8443 by default. It validates a replacement snapshot before serving it, so a malformed update leaves existing routes in service. Run `dymini-edge --config /path/to/routes.json --check` to validate a snapshot before starting the listeners. Restrict read access to the snapshot and certificate directory because they contain gate credentials and TLS keys.

For migration, pass the Traefik ACME file using `--legacy-acme`. Edge can serve valid certificates from that file and ignores the Traefik account key. Use `--check --require-certificates` to verify that each direct HTTPS host has usable TLS material before switching traffic.

Pass a persistent, private directory with `--acme-state-dir` to enable HTTP-01 issuance and renewal for direct Let's Encrypt domains. Edge saves its own account credentials and renewed keys in that directory. Port 80 must reach Edge for HTTP-01 validation.

### Runtime tuning & observability flags

Dymini Edge runs a **Thread-per-Core** architecture: one pinned `current_thread` Tokio runtime per logical CPU (automatically honoring Linux `sched_getaffinity` cpusets and cgroup v1/v2 CPU quotas), each with its own `SO_REUSEPORT` listeners, worker-private route snapshot copy, and exclusive HTTP/1.1 & HTTP/2 upstream connection pool. Rate-limit rules published in `routes.json` and Dymini Panel Access bypass paths are evaluated directly in-process without a panel round-trip, and TLS session tickets persist across reloads.

| Flag | Default | Description |
| --- | --- | --- |
| `--workers <N>` | Auto (cgroup/cpuset) | Number of Thread-per-Core worker threads (also respects `TOKIO_WORKER_THREADS`). |
| `--no-pin` | Off | Disable Linux CPU core affinity pinning for worker threads. |
| `--access-log <MODE>` | `all` if `edge_access=info`, else `off` | Non-blocking JSON access log policy: `all`, `errors`, `sample:N`, or `off`. |
| `--metrics-listen <ADDR>` | Disabled | Internal HTTP listener exposing Prometheus `/metrics`, JSON `/stats` (HDR `p50`/`p95`/`p99` histograms), and `POST /cache/purge`. |
| `--cache-rules <PATH>` | Disabled | Path to `cache/rules.json` enabling the zero-hop 64-shard in-process L1 HTTP cache (hot-reloaded on change). |
| `--cache-memory-bytes <N>` | Policy budget | Override the L1 HTTP cache memory ceiling in bytes. |

## Performance benchmark

We compared the optimized Linux x86-64 Dymini Edge binary (Thread-per-Core + PGO, `release-edge` profile) on an AMD Ryzen 5 5500U with 2 pinned CPU threads against the previous `v0.25.1` Edge release and Traefik v3.3. All HTTPS measurements use TLS 1.3 with 32 concurrent clients and return 100% HTTP 200 (`err=0`).

### Proxy throughput (2 pinned CPU threads, 64 B HTTPS payload)

| Workload | Traefik v3.3 | Dymini Edge v0.25.1 | Dymini Edge (optimized) |
| --- | ---: | ---: | ---: |
| HTTPS HTTP/1.1 (`c=32`, logs off) | 22,124 req/s (p99 4.37 ms) | 38,215 req/s (p99 1.18 ms) | **62,886 req/s (p99 0.65 ms)** |
| HTTPS HTTP/1.1 (`c=32`, piped JSON logs) | — | 31,755 req/s (p99 1.43 ms) | **60,820 req/s (p99 0.87 ms)** |
| HTTPS HTTP/2 (`c=32`, logs off) | 14,658 req/s (p99 5.79 ms) | 32,844 req/s (p99 1.39 ms) | **55,519 req/s (p99 0.77 ms)** |
| HTTPS HTTP/2 (`c=32`, piped JSON logs) | — | 29,003 req/s (p99 1.58 ms) | **53,902 req/s (p99 0.88 ms)** |
| HTTPS HTTP/1.1 Basic Auth (bcrypt cost 10, `c=16`) | — | 17 req/s (503 errors) | **56,902 req/s (p99 0.38 ms, 0 err)** |
| HTTPS HTTP/1.1 with in-process GCRA rate limit (`c=32`) | — | — | **59,252 req/s (p99 0.66 ms)** |
| HTTPS HTTP/1.1 L1 in-process cache HIT (`c=32`) | — | — | **107,002 req/s (p99 0.47 ms)** |
| HTTPS HTTP/2 mux L1 in-process cache HIT (`8×16`) | — | — | **274,373 req/s (p99 0.70 ms, 28 MiB RSS)** |
| HTTPS HTTP/2 streaming (`4×32`, 256 KiB payload) | — | 8.00 Gbps (227 MiB RSS) | **8.15 Gbps (85 MiB RSS)** |
| HTTPS HTTP/1.1 4-core scaling (`c=64`) | — | 63,488 req/s (p99 1.94 ms) | **99,497 req/s (p99 1.08 ms)** |
