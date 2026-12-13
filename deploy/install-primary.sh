#!/bin/sh
# Deploy a second (or additional) Dymini Panel primary node with a single command.
#
#   curl -fsSL https://panel.example.com/mcp/install-primary.sh | sudo sh -s -- \
#     --server https://panel.example.com --token pjoin_...
#
# Options:
#   --server URL          Primary panel URL (required; https://, or http:// only for localhost)
#   --token TOKEN         One-time primary join token from the panel (required)
#   --version VERSION     Override release tag (e.g. v0.28.0) when image is not pinned by primary
#   --database-url URL    Override shared PostgreSQL URL (forces direct database mode)
#   --peer-url URL        Override direct peer origin URL advertised to peer primary nodes
#   --close-ports         Stop publishing ports 80, 443, and 3000 (use Cloudflare Tunnel only)
#   --open-ports          Publish ports 80, 443, and 3000 on this primary node
#   --no-docker-install   Fail instead of installing Docker when it is missing
#
# Every value is passed to programs as its own argument; nothing is evaluated.
set -eu

REPO="${DYMINI_PANEL_GITHUB_REPO:-dymini/panel}"
REGISTRY="${DYMINI_PANEL_REGISTRY:-ghcr.io/dymini}"
TRAEFIK_IMAGE="${DYMINI_PANEL_TRAEFIK_IMAGE:-traefik:v3.3}"
ETC="/etc/dymini-panel"
DATA="/var/lib/dymini-panel"
PANEL="dymini-panel"
DB_BRIDGE="dymini-panel-db-bridge"

server=""
token=""
version=""
db_url_override=""
peer_url_override=""
ports_override=""
install_docker=1

die() {
	printf 'dymini-panel: %s\n' "$1" >&2
	exit 1
}

info() {
	printf 'dymini-panel: %s\n' "$1"
}

need_value() {
	[ "$2" -ge 2 ] || die "$1 needs a value"
}

while [ $# -gt 0 ]; do
	case "$1" in
	--server)
		need_value "$1" $#
		server="$2"
		shift 2
		;;
	--token)
		need_value "$1" $#
		token="$2"
		shift 2
		;;
	--version)
		need_value "$1" $#
		version="$2"
		shift 2
		;;
	--database-url)
		need_value "$1" $#
		db_url_override="$2"
		shift 2
		;;
	--peer-url)
		need_value "$1" $#
		peer_url_override="$2"
		shift 2
		;;
	--close-ports)
		ports_override="close"
		shift
		;;
	--open-ports)
		ports_override="open"
		shift
		;;
	--no-docker-install)
		install_docker=0
		shift
		;;
	-h | --help)
		sed -n '2,18p' "$0" 2>/dev/null | sed 's/^# \{0,1\}//'
		exit 0
		;;
	*)
		die "unknown option $1"
		;;
	esac
done

[ -n "$server" ] || die "--server is required"
[ -n "$token" ] || die "--token is required"
server="${server%/}"

case "$server" in
*@*) die "--server must not contain credentials" ;;
https://*) ;;
http://localhost | http://localhost[:/]* | http://127.0.0.1 | http://127.0.0.1[:/]* | http://\[::1\] | http://\[::1\][:/]*) ;;
http://*) die "--server must use https:// (http:// is allowed only for localhost)" ;;
*) die "--server must start with https://" ;;
esac

if [ -n "$version" ]; then
	case "$version" in
	latest | v[0-9]*) ;;
	*) die "--version must look like v1.2.3" ;;
	esac
fi

[ "$(id -u)" -eq 0 ] || die "run as root (sudo)"
command -v curl >/dev/null 2>&1 || die "curl is required"
command -v python3 >/dev/null 2>&1 || die "python3 is required"

ensure_docker() {
	if ! command -v docker >/dev/null 2>&1; then
		[ "$install_docker" -eq 1 ] || die "Docker is required: https://docs.docker.com/engine/install/"
		info "installing Docker with get.docker.com"
		curl -fsSL https://get.docker.com -o /tmp/dymini-panel-get-docker.sh
		sh /tmp/dymini-panel-get-docker.sh
		rm -f /tmp/dymini-panel-get-docker.sh
	fi
	docker info >/dev/null 2>&1 || die "Docker is installed but not running"
}

ensure_docker

tmp="$(mktemp -d)"
chmod 0700 "$tmp"
trap 'rm -rf "$tmp"' EXIT

host_name="$(hostname 2>/dev/null || printf 'primary-node')"
python3 - "$token" "$host_name" "$tmp/join-req.json" <<'PY'
import json, sys
with open(sys.argv[3], "w", encoding="utf-8") as fh:
    json.dump({"join_token": sys.argv[1], "hostname": sys.argv[2]}, fh)
PY

info "joining primary cluster at $server"
joined=0
for endpoint in "$server/mcp/api/v1/cluster/join" "$server/api/v1/cluster/join"; do
	http_code="$(curl -sS --proto '=https,http' -o "$tmp/join-resp.json" -w '%{http_code}' \
		-X POST -H 'Content-Type: application/json' \
		--data-binary "@$tmp/join-req.json" "$endpoint" 2>/dev/null || printf '000')"
	if [ "$http_code" = "200" ]; then
		joined=1
		break
	fi
	if [ "$http_code" = "401" ] || [ "$http_code" = "400" ] || [ "$http_code" = "409" ] || [ "$http_code" = "429" ]; then
		err_msg="$(python3 - "$tmp/join-resp.json" <<'PY'
import json, sys
try:
    d = json.load(open(sys.argv[1], encoding="utf-8"))
    print(d.get("message") or d.get("error") or "")
except Exception:
    print("")
PY
)"
		die "join rejected (HTTP $http_code): ${err_msg:-check the one-time token and try again}"
	fi
done
[ "$joined" -eq 1 ] || die "could not complete cluster join at $server"

# Extract bootstrap fields securely into files (secrets stay in 0600 files).
umask 077
python3 - "$tmp/join-resp.json" "$tmp" "$server" <<'PY'
import json, os, sys

data = json.load(open(sys.argv[1], encoding="utf-8"))
out = sys.argv[2]

def write(name, value):
    path = os.path.join(out, name)
    with open(path, "w", encoding="utf-8") as fh:
        fh.write("" if value is None else str(value))
    os.chmod(path, 0o600)

write("node_id", data["node_id"])
write("node_name", data["node_name"])
write("master_key", data["master_key_hex"])
write("database_mode", data["database_mode"])
write("database_url", data["database_url"])
write("bridge_token", data.get("bridge_token") or "")
# Never fall back to a stale HTTP install address after joining over HTTPS.
server = sys.argv[3]
public = data.get("public_url") or ""
upstream = data.get("bridge_upstream") or ""
if server.startswith("https://") and not public.startswith("https://"):
    public = server
    if data["database_mode"] == "bridge" and not data.get("bridge_url_explicit"):
        upstream = server + "/mcp/api/v1/cluster/db-tunnel"
write("bridge_upstream", upstream)
write("public_url", public)
write("cookie_secure", "true" if data.get("cookie_secure", True) else "false")
write("close_ports", "1" if data.get("close_ports", False) else "0")
write("peer_url", data.get("peer_url") or "")
write("panel_version", data.get("panel_version") or "latest")
write("panel_image", data.get("panel_image") or "")
write("cache_image", data.get("cache_image") or "")
write("edge_image", data.get("edge_image") or "")
tunnel = data.get("tunnel") or {}
write("tunnel_id", tunnel.get("tunnel_id") or "")
write("tunnel_token", tunnel.get("tunnel_token") or "")
write("cloudflared_image", tunnel.get("cloudflared_image") or "")
write("tunnel_replicas", str(tunnel.get("replicas") or 0))
PY
umask 022

node_id="$(cat "$tmp/node_id")"
node_name="$(cat "$tmp/node_name")"
database_mode="$(cat "$tmp/database_mode")"
database_url="$(cat "$tmp/database_url")"
bridge_upstream="$(cat "$tmp/bridge_upstream")"
public_url="$(cat "$tmp/public_url")"
cookie_secure="$(cat "$tmp/cookie_secure")"
close_ports="$(cat "$tmp/close_ports")"
peer_url="$(cat "$tmp/peer_url")"
panel_version="$(cat "$tmp/panel_version")"
panel_image="$(cat "$tmp/panel_image")"
cache_image="$(cat "$tmp/cache_image")"
edge_image="$(cat "$tmp/edge_image")"
tunnel_id="$(cat "$tmp/tunnel_id")"
cloudflared_image="$(cat "$tmp/cloudflared_image")"
tunnel_replicas="$(cat "$tmp/tunnel_replicas")"

if [ -n "$db_url_override" ]; then
	database_mode="direct"
	database_url="$db_url_override"
fi
if [ -n "$peer_url_override" ]; then
	peer_url="$peer_url_override"
fi
if [ "$ports_override" = "close" ]; then
	close_ports=1
elif [ "$ports_override" = "open" ]; then
	close_ports=0
fi

tag="${version:-$panel_version}"
tag="${tag#v}"
[ -n "$tag" ] || tag="latest"
PANEL_IMAGE="${DYMINI_PANEL_IMAGE:-${panel_image:-$REGISTRY/panel:$tag}}"
CACHE_IMAGE="${DYMINI_PANEL_CACHE_IMAGE:-${cache_image:-$REGISTRY/panel-cache:$tag}}"

info "configuring primary node '$node_name' ($node_id, database mode: $database_mode)"

install -d -m 0700 "$ETC"
install -m 0600 "$tmp/master_key" "$ETC/master.key"
install -m 0600 "$tmp/node_id" "$ETC/node-id"
if [ -s "$tmp/bridge_token" ]; then
	install -m 0600 "$tmp/bridge_token" "$ETC/bridge.token"
fi

if [ "$close_ports" -eq 1 ]; then
	: >"$ETC/ports.closed"
	traefik_ports=""
	panel_ports="-p 127.0.0.1:3000:3000 -p 7443:7443"
else
	rm -f "$ETC/ports.closed"
	traefik_ports="-p 80:80 -p 443:443"
	panel_ports="-p 3000:3000 -p 7443:7443"
fi

install -d -m 0755 "$DATA" "$DATA/traefik" "$DATA/traefik/dynamic" "$DATA/traefik/certs" "$DATA/cache"
chown -R 65532:65532 "$DATA/cache" 2>/dev/null || true
chmod 2775 "$DATA/cache" 2>/dev/null || true
[ -f "$DATA/traefik/acme.json" ] || install -m 0600 /dev/null "$DATA/traefik/acme.json"
[ -f "$DATA/cache/rules.json" ] || printf '{"version":0,"sites":[],"policies":[]}\n' >"$DATA/cache/rules.json"

for network in dymini-panel-proxy dymini-panel-internal; do
	docker network inspect "$network" >/dev/null 2>&1 || docker network create "$network" >/dev/null
done

info "pulling images"
for image in "$TRAEFIK_IMAGE" "$PANEL_IMAGE"; do
	docker image inspect "$image" >/dev/null 2>&1 && [ "$tag" != "latest" ] && continue
	docker pull -q "$image" >/dev/null || die "could not pull $image"
done

if [ "$database_mode" = "bridge" ]; then
	[ -n "$bridge_upstream" ] || die "bridge mode requires an upstream URL"
	[ -s "$ETC/bridge.token" ] || die "bridge mode requires a bridge token"
	info "starting $DB_BRIDGE to $bridge_upstream"
	docker rm -f "$DB_BRIDGE" >/dev/null 2>&1 || true
	docker run -d --name "$DB_BRIDGE" --restart unless-stopped \
		--network dymini-panel-internal \
		--oom-score-adj -900 --cpu-shares 4096 --memory-reservation 64m \
		-v "$ETC/bridge.token:/etc/dymini-panel/bridge.token:ro" \
		"$PANEL_IMAGE" db-bridge \
		--upstream "$bridge_upstream" \
		--token-file /etc/dymini-panel/bridge.token \
		--listen 0.0.0.0:5432 >/dev/null
	sleep 1
	docker container inspect -f '{{.State.Running}}' "$DB_BRIDGE" 2>/dev/null | grep -q '^true$' || {
		docker logs --tail 20 "$DB_BRIDGE" >&2 || true
		die "$DB_BRIDGE failed to start"
	}
else
	docker rm -f "$DB_BRIDGE" >/dev/null 2>&1 || true
fi

info "writing the Traefik configuration"
{
	echo "entryPoints:"
	echo "  web:"
	echo "    address: \":80\""
	echo "  websecure:"
	echo "    address: \":443\""
	echo "providers:"
	echo "  file:"
	echo "    directory: /etc/dymini-panel/traefik/dynamic"
	echo "    watch: true"
	echo "accessLog:"
	echo "  format: json"
	echo "log:"
	echo "  format: json"
	echo "certificatesResolvers:"
	echo "  letsencrypt:"
	echo "    acme:"
	echo "      storage: /etc/dymini-panel/traefik/acme.json"
	echo "      httpChallenge:"
	echo "        entryPoint: web"
} >"$DATA/traefik/traefik.yml"

docker rm -f dymini-panel-traefik >/dev/null 2>&1 || true
# shellcheck disable=SC2086
docker run -d --name dymini-panel-traefik --restart unless-stopped \
	--network dymini-panel-proxy $traefik_ports \
	--oom-score-adj -900 --cpu-shares 2048 --memory-reservation 64m \
	-v "$DATA/traefik:/etc/dymini-panel/traefik" \
	"$TRAEFIK_IMAGE" --configFile=/etc/dymini-panel/traefik/traefik.yml >/dev/null

CACHE_MEMORY="${DYMINI_PANEL_CACHE_MEMORY:-512m}"
if ! docker container inspect dymini-panel-cache >/dev/null 2>&1; then
	if docker image inspect "$CACHE_IMAGE" >/dev/null 2>&1 || docker pull -q "$CACHE_IMAGE" >/dev/null 2>&1; then
		info "starting dymini-panel-cache"
		docker run -d --name dymini-panel-cache --restart unless-stopped \
			--network dymini-panel-proxy \
			--memory "$CACHE_MEMORY" --memory-reservation 64m --oom-score-adj 200 \
			-v "$DATA/cache:/var/lib/dymini-panel/cache" \
			"$CACHE_IMAGE" --rules /var/lib/dymini-panel/cache/rules.json \
			--listen 0.0.0.0:8080 --admin-listen 0.0.0.0:9090 >/dev/null
	else
		info "could not pull $CACHE_IMAGE; HTTP caching stays off until it is available"
	fi
fi

info "starting the primary panel container ($PANEL_IMAGE)"
docker rm -f "$PANEL" >/dev/null 2>&1 || true
db_bridge_flag="false"
[ "$database_mode" = "bridge" ] && db_bridge_flag="true"

# shellcheck disable=SC2086
DATABASE_URL="$database_url" docker run -d --name "$PANEL" --restart unless-stopped \
	--network dymini-panel-internal \
	--oom-score-adj -900 --cpu-shares 8192 --memory-reservation 128m \
	$panel_ports \
	-e DATABASE_URL \
	-e DYMINI_PANEL_NODE_ID="$node_id" \
	-e DYMINI_PANEL_DB_BRIDGE="$db_bridge_flag" \
	-e DYMINI_PANEL_PEER_URL="$peer_url" \
	-e DYMINI_PANEL_MASTER_KEY_FILE=/etc/dymini-panel/master.key \
	-e DYMINI_PANEL_DATA_DIR="$DATA" \
	-e DYMINI_PANEL_HOST_PROC=/host/proc \
	-e DYMINI_PANEL_EDGE_IMAGE="$edge_image" \
	-e DYMINI_PANEL_CACHE_ADMIN_URL=http://dymini-panel-cache:9090 \
	-e DYMINI_PANEL_PUBLIC_URL="$public_url" \
	-e DYMINI_PANEL_COOKIE_SECURE="$cookie_secure" \
	-v /var/run/docker.sock:/var/run/docker.sock \
	-v "$DATA:$DATA" \
	-v "$ETC/master.key:/etc/dymini-panel/master.key:ro" \
	-v /proc:/host/proc:ro \
	"$PANEL_IMAGE" >/dev/null

docker network connect dymini-panel-proxy "$PANEL" >/dev/null 2>&1 || true

info "waiting for primary node '$node_name' to become healthy"
tries=0
until docker exec "$PANEL" wget -q -O /dev/null http://127.0.0.1:3000/api/health 2>/dev/null; do
	tries=$((tries + 1))
	if [ "$tries" -ge 60 ]; then
		docker logs --tail 40 "$PANEL" >&2 || true
		die "the primary panel container did not become healthy"
	fi
	sleep 1
done

if [ -n "$tunnel_id" ] && [ -s "$tmp/tunnel_token" ] && [ "$tunnel_replicas" -gt 0 ] 2>/dev/null; then
	cf_image="${cloudflared_image:-cloudflare/cloudflared:latest}"
	info "verifying $tunnel_replicas shared Cloudflare Tunnel connector(s) ($cf_image)"
	# Give the panel's built-in cluster reconciler a brief window to start replicas;
	# if any are missing, start them directly with the exact same tunnel token.
	sleep 3
	i=1
	while [ "$i" -le "$tunnel_replicas" ]; do
		cname="dymini-panel-cloudflared-$i"
		if [ "$(docker container inspect -f '{{.State.Running}}' "$cname" 2>/dev/null || true)" != "true" ]; then
			docker pull -q "$cf_image" >/dev/null 2>&1 || true
			docker rm -f "$cname" >/dev/null 2>&1 || true
			TUNNEL_TOKEN="$(cat "$tmp/tunnel_token")" docker run -d \
				--name "$cname" --restart unless-stopped \
				--network dymini-panel-proxy \
				--memory 192m \
				--label dymini-panel.managed=cloudflared \
				-e TUNNEL_TOKEN \
				"$cf_image" tunnel --no-autoupdate --metrics 0.0.0.0:2000 run >/dev/null
		fi
		i=$((i + 1))
	done
	info "shared Cloudflare Tunnel connectors are running on '$node_name' (tunnel $tunnel_id)"
fi

info "primary node '$node_name' ($node_id) is online and sharing traffic with the cluster"
if [ -n "$public_url" ]; then
	info "panel URL: $public_url"
fi
