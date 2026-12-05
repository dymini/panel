# Dymini Edge

Dymini Edge is a standalone Rust reverse proxy for Dymini Panel. It serves HTTP and HTTPS, selects routes by host and path, and streams request and response bodies to application containers. The proxy uses TLS SNI to select certificates and serves HTTP/1.1, HTTP/2, WebSockets and gRPC to HTTP/2 upstreams.

## Try Dymini Edge Beta

1. Open **System → Edge proxy** as an administrator and find the server you want to switch.
2. Select **Try Dymini Edge** and confirm. The server checks that the candidate has usable TLS material and can connect to the configured upstreams on its private Docker network before handing over the public listeners. Existing TCP and WebSocket connections may need to reconnect.
3. Wait for **Dymini Edge** to appear as the active proxy. Open your dashboard and one deployed app using their usual domains.

A failed handover restores the previous proxy on the server. Choose **Switch back to Traefik** for a manual rollback. A remote server needs a connected, up-to-date Panel agent. The switch uses the Edge image identified by the signed release manifest. For a development build, set `DYMINI_PANEL_EDGE_IMAGE` on the panel to your trusted image reference including its SHA-256 digest.

The switch covers Panel-managed HTTP and HTTPS routes, including Compose apps, cache, Basic Auth, and Panel Access. Managed Cloudflare Tunnel hostnames continue to use the private Rust origin. Custom Traefik listeners, TCP/UDP routers, and HTTP/3 are outside the Beta. Existing port bindings are preserved. Switch to Traefik before using installer options that change public port bindings.

Agents can read status with `get_v1_servers__id__edge_proxy` and request a switch with `put_v1_servers__id__edge_proxy`. See the [MCP guide](mcp.md#switching-the-edge-proxy) for scopes and polling.

## Standalone runtime

The runtime accepts a Panel route snapshot with `--config` and listens on ports 8080 and 8443 by default. It validates a replacement snapshot before serving it, so a malformed update leaves existing routes in service. Run `dymini-edge --config /path/to/routes.json --check` to validate a snapshot before starting the listeners. Restrict read access to the snapshot and certificate directory because they contain gate credentials and TLS keys.

For migration, pass the Traefik ACME file using `--legacy-acme`. Edge can serve valid certificates from that file and ignores the Traefik account key. Use `--check --require-certificates` to verify that each direct HTTPS host has usable TLS material before switching traffic.

Pass a persistent, private directory with `--acme-state-dir` to enable HTTP-01 issuance and renewal for direct Let's Encrypt domains. Edge saves its own account credentials and renewed keys in that directory. Port 80 must reach Edge for HTTP-01 validation.
