# Dymini Edge

Dymini Edge is a standalone Rust reverse proxy for Dymini Panel. It serves HTTP and HTTPS, selects routes by host and path, and streams request and response bodies to application containers. The proxy uses TLS SNI to select certificates and advertises HTTP/2 and HTTP/1.1.

The runtime accepts a Panel route snapshot with `--config` and listens on ports 8080 and 8443 by default. It validates a replacement snapshot before serving it, so a malformed update leaves existing routes in service. Run `dymini-edge --config /path/to/routes.json --check` to validate a snapshot before starting the listeners. Restrict read access to the snapshot and certificate directory because they contain gate credentials and TLS keys.

For migration, pass the Traefik ACME file using `--legacy-acme`. Edge can serve valid certificates from that file and ignores the Traefik account key. Use `--check --require-certificates` to verify that each direct HTTPS host has usable TLS material before switching traffic.

Pass a persistent, private directory with `--acme-state-dir` to enable HTTP-01 issuance and renewal for direct Let's Encrypt domains. Edge saves its own account credentials and renewed keys in that directory. Port 80 must reach Edge for HTTP-01 validation.
