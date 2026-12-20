"""Exercise the real installer bootstrap without starting Docker."""
import json
import subprocess
import sys
import tempfile
from pathlib import Path

script = Path(__file__).with_name("install-primary.sh").read_text()
bootstrap = script.split("# Extract bootstrap fields", 1)[1].split("<<'PY'\n", 1)[1].split("\nPY\n", 1)[0]
server = "https://panel.example.com"
old = "http://192.0.2.1:3000"
path = "/mcp/api/v1/cluster/db-tunnel"


def check(mode, public, upstream, explicit, expected):
    data = dict(node_id="id", node_name="edge", master_key_hex="key",
                database_mode=mode, database_url="postgres://db",
                public_url=public, bridge_upstream=upstream,
                bridge_url_explicit=explicit)
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        response = root / "response.json"
        response.write_text(json.dumps(data))
        subprocess.run([sys.executable, "-c", bootstrap, response, root, server], check=True)
        assert (root / "public_url").read_text() == server
        assert (root / "bridge_upstream").read_text() == expected


check("bridge", old, old + path, False, server + path)
check("bridge", old, "https://private" + path, True, "https://private" + path)
check("bridge", server, server + path, False, server + path)
check("direct", old, None, False, "")
