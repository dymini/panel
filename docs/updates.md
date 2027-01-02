# Updates

Dymini Panel updates itself from signed GitHub Releases. The panel replaces its own container, then brings every agent and cache to the same version. Each step checks its health and goes back to the previous version on failure.

Version 0.30.1 removes an optional dependency on RSA 0.9.10. Existing Ed25519 deploy keys need no changes. If you build the panel from source, use Rust 1.94 or newer for SQLx 0.9.

## What a release contains

Version 0.3.0 was published without installation assets after its release build failed. Use 0.3.1 or newer for installation and updates. Version 0.3.1 includes the load guard and dashboard changes intended for 0.3.0, and waits for the agent's staged binary to close before executing its version check.

| Asset | Purpose |
| --- | --- |
| `release.json` | Version, panel, cache and Edge images pinned by `@sha256` digest, SHA-256 of each agent build |
| `dymini-panel-agent-<target>` | Agent binaries for `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` |
| `dymini-panel-server-<target>`, `dymini-panel-cache-<target>`, `dymini-panel-<target>` | Static panel and cache binaries and the `dymini-panel` CLI |
| `install.sh`, `install-agent.sh` | Installers for this version |
| `SHA256SUMS` | Checksums of every other asset |
| `SHA256SUMS.minisig` | [minisign](https://jedisct1.github.io/minisign/) signature of `SHA256SUMS` |

Dymini Edge uses the public `ghcr.io/dymini/panel:edge-<version>` image. The release manifest pins its digest separately from the Panel image.

The panel trusts one minisign public key. Release builds compile it in. You can override it with `DYMINI_PANEL_UPDATE_PUBKEY`, either as the base64 key or as the whole `.pub` file. Without a key the panel still shows new releases, but it refuses to apply them.

A release is **verified** when:

1. the signature over `SHA256SUMS` checks out with the trusted key (legacy, non-prehashed signatures are refused),
2. `SHA256SUMS` lists `release.json` with the matching hash,
3. the manifest's version equals the release tag, so an older signed release cannot be served under a new tag,
4. both images are pinned by digest, and
5. the version is newer than the running one. The stable channel ignores prereleases, and the prerelease channel includes them.

You can check a release by hand:

```sh
minisign -Vm SHA256SUMS -P "$DYMINI_PANEL_UPDATE_PUBKEY"
sha256sum -c SHA256SUMS
```

## Security updates and feature updates

Dymini Panel offers two kinds of update. The version number tells them apart:

| Kind | Example, when 0.35.0 is installed | What it brings |
| --- | --- | --- |
| **Security update** | 0.35.1, 0.35.2 | Security and bug fixes for the version you run. No new features. Released whenever a fix is ready, so these come more often. |
| **Feature update** | 0.36.0 | New features and changes, together with every fix released before it. |

You can stay on a feature version and keep installing its security updates, then move to the next feature version when it suits you. The version is part of the signed manifest, so a feature release cannot be passed off as a security update.

Security updates are made for the newest feature version. If you run an older one, its fixes may only exist in a feature update. The panel says so next to the feature update when its notes list security fixes. Panels older than 0.35.0 do not know the two kinds and always offer the newest release.

## Updating from the panel

Open **System → Updates**. **Check now** reads the releases of the repository set in panel settings (`dymini/panel` by default). When there is something to install, the panel shows a **Security update** box, a **Feature update** box, or both. Each box says whether the release verified and lists, under **What this update installs**, the notes of every release it brings in, newest first. An admin with write access can then press **Install security update** or **Update to …**.

The panel then does the following:

1. Writes an encrypted pre-update backup to `<data dir>/updates/pre-update-<from>-<time>.tar.zst.enc`. The file has mode 0600 and is sealed with the master key, and the last three are kept. It is a normal panel backup, so `dymini-panel-server restore --passphrase <hex master key>` can read it.
2. Pulls the panel image by digest.
3. Starts a one-off `dymini-panel-updater` container from the new image, with the same mounts and environment as the panel.

The updater then does the following:

1. Renames `dymini-panel` to `dymini-panel-previous` and starts a new `dymini-panel` container on the new image. The new container keeps the same environment, mounts, ports, restart policy, and networks.
2. Waits up to 180 seconds for `GET /api/health` inside the new container to report the new version.
3. If the check passes, it removes `dymini-panel-previous` and records the update as `succeeded`.
4. If the check fails, it stops the new container. If the new version had already migrated the database, it restores the pre-update backup. It then renames `dymini-panel-previous` back and waits for the old version to answer. The update is recorded as `rolled_back`, or as `failed` if the old panel did not come back, together with the new container's last output.

The page polls `/api/health` and reloads when the panel answers again. When a rollback restored the database, everyone has to sign in again, because panel backups do not carry sessions. Any changes made between the backup and the rollback are also lost.

The panel can only replace itself when it runs as a Docker container named `dymini-panel`, which is what `install.sh` creates. You can change the name with `DYMINI_PANEL_SELF_CONTAINER`. Any other setup is upgraded by running `install.sh --version <version>` again.

## Update a second primary

First update the panel serving your dashboard. In **System → Updates → Primary panels**, compare the version and online status of each primary. Choose **Update to …** next to one older online node and confirm its name and target version. The target is the signed version running on this dashboard, even if GitHub already has a newer release. The action requires an admin with write access.

- **Before 0.31.0**, the old panel cannot receive requests on its own. Run the one-time command shown by the dashboard on the selected Docker host within 15 minutes. It uses the Docker socket and the standard container name `dymini-panel`. The signed image starts a temporary worker with the existing panel’s networks, mounts and settings. After a reload, expand **Update history** to recover the command. If the request expires, start a new one.
- **From 0.31.0 onward**, the selected node takes the request from the shared database automatically, even with background release checks disabled. No inbound management port or SSH credentials are required.

The target independently verifies the signed release, saves an encrypted backup, then restarts only its panel container. Check **Update history** for the selected node and wait for its new version to appear before updating another node. A failed health check rolls back that container without restoring the shared database. Updating a panel does not retry a previously rolled-back database HA conversion.

## Crossing the Rudder rebrand

A panel still running Rudder cannot update itself into Dymini Panel: the rebranded releases carry a new manifest format, and the old build refuses them. Cross the boundary once by hand:

```sh
curl -fsSL https://github.com/dymini/panel/releases/latest/download/install.sh -o install.sh
sudo sh install.sh
```

The installer migrates in place: it stops the old `rudder*` containers, copies `/etc/rudder` and `/var/lib/rudder` into the new locations, reuses the existing postgres volume, and bridges Traefik onto the old `rudder-proxy` network so deployed services keep their routes until their next deploy. After that the panel updates itself again as usual. Agents do not need a reinstall: the panel still serves the pre-rebrand agent protocol, so every enrolled agent stays connected and receives its rebranded binary through the normal component update. Re-running `install-agent.sh` on a host is safe too — it carries the enrollment and edge state over without re-enrolling.

## Agents and caches

After a panel update, **Agents and caches** lists this host and remote agent servers with its agent version and cache image. **Update components** works through outdated servers one at a time. On each server it updates the agent first, then the cache. A failed agent update skips that server's cache.

- **Agent:** the panel streams the agent binary bundled in its image (`DYMINI_PANEL_DIST_DIR/dymini-panel-agent-<target>`) over the existing session. It checks the hash against the `.sha256` file and the signed manifest first. The agent:
  1. writes the binary next to itself as `.new` and checks its sha256,
  2. runs it with `--version` and expects `dymini-panel-agent <version>`,
  3. moves the current binary to `.prev`, puts the new one in place, writes an `update-pending` marker, and exits with code 75.

  systemd (`Restart=always` in the unit `install-agent.sh` writes) starts the new binary. Once the panel welcomes the new session, the marker is cleared. If no session is welcomed within `DYMINI_PANEL_AGENT_UPDATE_GRACE_SECS` (default 120 seconds), the agent puts `.prev` back and exits, so systemd starts the old version again.
- **Cache:** the server pulls the cache image named in the release and replaces `dymini-panel-cache` with it. The new container keeps the same settings and must answer `GET :9090/health` within 60 seconds. Otherwise the previous container is restored and the update is recorded as `rolled_back`.

Agents installed before self-update existed cannot report their target. Reinstall them once with `install-agent.sh`.

## Automatic updates

| Setting | Default | Meaning |
| --- | --- | --- |
| Channel | `stable` | `stable` or `prerelease` |
| Install automatically | Off | **Off**, **Security updates only**, or **Security and features**. Installs verified releases without a click |
| Maintenance window | none | `HH:MM-HH:MM` in UTC, for example `02:00-04:00`; it may wrap past midnight. With auto-update on and no window, updates apply at any time |

The panel checks every `DYMINI_PANEL_UPDATE_CHECK_SECS` seconds (default `21600`; `0` turns checks off). The first check runs a minute after startup. When automatic updates are on and the current time is inside the window, the panel applies the newest verified release of the kinds you chose. With **Security and features**, a feature release that does not verify does not hold back a verified security update. When there is nothing to apply, it updates outdated components. Panels that installed every release automatically before 0.35.0 keep doing so. An update stuck as `running` for an hour is marked `failed`.

## API

| Method and path | Role | Description |
| --- | --- | --- |
| `GET /api/v1/system/updates` | admin | Versions, last check, settings, components, history |
| `POST /api/v1/system/updates/check` | admin, write | Check for a release now. `latest` is the newest release; `pending` lists every release above the installed version, oldest first, with its notes. `security` is the newest security update, or `null`. Every release has a `kind`: `security` or `feature` |
| `PUT /api/v1/system/updates/settings` | admin, write | `{"channel":"stable","auto_update":false,"auto_security_update":true,"maintenance_window":"02:00-04:00"}`. `auto_update` installs every release, `auto_security_update` only security updates. Leave `auto_security_update` out to keep its value |
| `POST /api/v1/system/updates/apply` | admin, write | Start a panel update (`202 {"history_id": …}`, `409 update_unavailable`). `{"track":"security"}` installs the newest security update; without a body, or with `"latest"`, the newest release |
| `POST /api/v1/system/updates/primaries/{id}` | admin, write | Queue a primary update. Returns `history_id` and, for older nodes, `bootstrap_command`. MCP scope `system:write` |
| `POST /api/v1/system/updates/components` | admin, write | Update outdated agents and caches (`202 {"queued": n}`) |

Starting an update, updating components, and changing update settings are recorded in the audit log.

## Configuration

| Variable | Default | Meaning |
| --- | --- | --- |
| `DYMINI_PANEL_UPDATE_PUBKEY` | built in | minisign public key that signs releases |
| `DYMINI_PANEL_UPDATE_API_URL` | `https://api.github.com` | GitHub API base, or a mirror that serves the same `/repos/<owner>/<repo>/releases` JSON |
| `DYMINI_PANEL_UPDATE_CHECK_SECS` | `21600` | Background check interval; `0` disables it |
| `DYMINI_PANEL_SELF_CONTAINER` | `dymini-panel` | Name of the panel's own container |
| `DYMINI_PANEL_AGENT_UPDATE_GRACE_SECS` | `120` | How long an updated agent waits for the panel before restoring its previous binary |

## Publishing a release

`.github/workflows/release.yml` runs on `v*` tags. A `preflight` job runs first and fails the run when `CHANGELOG.md` has no entries for the tag, a security release lists new features, or the signing settings are missing. Then:

1. It builds musl binaries for x86_64 and aarch64 with `cargo zigbuild`. `DYMINI_PANEL_BUILD_VERSION` is set from the tag and `DYMINI_PANEL_UPDATE_PUBKEY` from the repository variable of the same name.
2. It pushes multi-arch `ghcr.io/<owner>/dymini-panel` and `dymini-panel-cache` images and records their digests.
3. It runs `deploy/release/make-release.sh` to write `release.json` and `SHA256SUMS`.
4. It signs `SHA256SUMS` with the `MINISIGN_SECRET_KEY` secret and checks the signature against the public key before publishing.
5. It adds GitHub build-provenance attestations for every asset and creates the release. The release notes are the `## [x.y.z]` section of `CHANGELOG.md` (`deploy/release/changelog.sh`), which is what the panel shows. Tags with a `-` are published as prereleases.

### Security release or feature release

- **Security release (`x.y.Z`)**: only **Security**, **Fixed** and, where a fix needs it, **Changed** entries. `preflight` refuses a patch release whose changelog section has **Added** or **Removed** entries.
- **Feature release (`x.Y.0`)**: everything else.

When `main` holds only fixes since the last release, cut the security release from `main`. Otherwise:

1. Create a branch such as `release/0.35` from the newest tag of that version.
2. Bring over only the fixes, add their `## [0.35.1]` changelog section, and bump the workspace version.
3. Tag `v0.35.1` on that branch.
4. Copy the changelog section to `main` as well.

A security release for an older version is published without becoming "latest": the installers, the `latest` image tags and the online docs stay on the newest version (`deploy/release/is-newest.sh`).

To create the signing key once (an Ed25519 key, the only kind panels accept):

```sh
minisign -G -W -p dymini-panel.pub -s dymini-panel.key   # -W: no password, for CI
```

Store the contents of `dymini-panel.key` as the `MINISIGN_SECRET_KEY` secret and the second line of `dymini-panel.pub` as the `DYMINI_PANEL_UPDATE_PUBKEY` variable. Keep an offline copy of the secret key. Every installation trusts it.
