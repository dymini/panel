#!/bin/sh
# Write release.json and SHA256SUMS for a Dymini Panel release.
#
#   deploy/release/make-release.sh VERSION DIR PANEL_IMAGE CACHE_IMAGE [EDGE_IMAGE]
#
# DIR holds the release files (binaries, install scripts) and an agents/
# directory with dymini-panel-agent-<target>. Images must be pinned by digest
# (name@sha256:...). Sign the result with:
#
#   minisign -S -s dymini-panel.key -m DIR/SHA256SUMS -t "dymini-panel VERSION"
set -eu

if [ "$#" -lt 4 ] || [ "$#" -gt 5 ]; then
    echo "usage: $0 VERSION DIR PANEL_IMAGE CACHE_IMAGE [EDGE_IMAGE]" >&2
    exit 2
fi
version=$1
dir=$2
panel=$3
cache=$4
edge=${5:-}

if ! printf '%s' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$'; then
    echo "version must look like 1.2.3 or 1.2.3-rc.1, got '$version'" >&2
    exit 2
fi
shift 2
for image do
    if ! printf '%s' "$image" | grep -Eq '^[a-z0-9./_:-]+@sha256:[0-9a-f]{64}$'; then
        echo "image must be pinned by digest (name@sha256:...), got '$image'" >&2
        exit 2
    fi
done

agents=""
for target in x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
    file="$dir/agents/dymini-panel-agent-$target"
    if [ -f "$file" ]; then
        sum=$(sha256sum "$file" | cut -d ' ' -f 1)
        cp "$file" "$dir/dymini-panel-agent-$target"
        [ -z "$agents" ] || agents="$agents,"
        agents="$agents
    \"$target\": \"$sum\""
    fi
done
if [ -z "$agents" ]; then
    echo "no agent binaries in $dir/agents" >&2
    exit 1
fi

edge_json=""
if [ -n "$edge" ]; then
    edge_json=",
    \"edge\": \"$edge\""
fi

cat > "$dir/release.json" <<EOF
{
  "format": "dymini-panel-release",
  "version": "$version",
  "images": {
    "panel": "$panel",
    "cache": "$cache"$edge_json
  },
  "agents": {$agents
  }
}
EOF

(
    cd "$dir"
    rm -f SHA256SUMS SHA256SUMS.minisig
    find . -maxdepth 1 -type f ! -name 'SHA256SUMS*' -printf '%f\n' | LC_ALL=C sort | xargs sha256sum > SHA256SUMS
)
echo "wrote $dir/release.json and $dir/SHA256SUMS"
