# Dymini Edge

Dymini Edge is a standalone Rust reverse proxy for Dymini Panel. It serves HTTP and HTTPS, selects routes by host and path, and streams request and response bodies to application containers. The proxy uses TLS SNI to select certificates and advertises HTTP/2 and HTTP/1.1.

The runtime accepts a Panel route snapshot with `--config` and listens on ports 8080 and 8443 by default. It validates a replacement snapshot before serving it, so a malformed update leaves existing routes in service. Run `dymini-edge --config /path/to/routes.json --check` to validate a snapshot before starting the listeners. Restrict read access to the snapshot and certificate directory because they contain gate credentials and TLS keys.
