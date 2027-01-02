import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useState } from "react";
import { toast } from "sonner";
import { api } from "../api";
import { errorMessage, formatTime } from "../format";
import { useT } from "../i18n";
import { AUTO_UPDATES, MAINTENANCE_WINDOWS, UPDATE_CHANNELS } from "../presets";
import type { Schemas } from "../types";
import { ReleaseNotes } from "./release-notes";
import { AnsiText } from "./AnsiText";
import {
  Badge,
  Button,
  Card,
  CopyButton,
  Empty,
  Field,
  PickField,
  QuickPick,
  TextInput,
} from "./ui";

type Overview = Schemas["UpdateOverview"];
type Release = Schemas["ReleaseInfo"];
type Track = Schemas["UpdateTrack"];

/** Polls /api/health until the panel answers with a version other than `from`. */
function useRestartWatch(from: string | null, onBack: (version: string) => void) {
  useEffect(() => {
    if (!from) {
      return;
    }
    let stopped = false;
    const timer = window.setInterval(async () => {
      try {
        const response = await fetch("/api/health", { cache: "no-store" });
        if (!response.ok) {
          return;
        }
        const health = (await response.json()) as { version?: string };
        if (!stopped && health.version && health.version !== from) {
          stopped = true;
          onBack(health.version);
        }
      } catch {
        // The panel is restarting.
      }
    }, 3000);
    return () => {
      stopped = true;
      window.clearInterval(timer);
    };
  }, [from, onBack]);
}

export function UpdatesCard() {
  const t = useT();
  const queryClient = useQueryClient();
  const [restartingFrom, setRestartingFrom] = useState<string | null>(null);
  const overview = useQuery({
    queryKey: ["updates"],
    queryFn: () => api<Overview>("/api/v1/system/updates"),
    refetchInterval: (query) =>
      restartingFrom || query.state.data?.history.some((entry) => entry.status === "running")
        ? 4000
        : query.state.data?.components.some((node) => node.panel_outdated)
          ? 15000
          : false,
    retry: restartingFrom ? false : 3,
  });
  const refresh = () => queryClient.invalidateQueries({ queryKey: ["updates"] });

  useRestartWatch(restartingFrom, (version) => {
    setRestartingFrom(null);
    toast.success(t("The panel is back on {version}", { version }));
    void queryClient.invalidateQueries();
  });

  const check = useMutation({
    mutationFn: () =>
      api<Schemas["UpdateCheck"]>("/api/v1/system/updates/check", { method: "POST" }),
    onSuccess: (result) => {
      void refresh();
      if (result.error) {
        toast.error(result.error);
      } else if (result.latest) {
        toast.success(t("Dymini Panel {version} is available", { version: result.latest.version }));
      } else {
        toast.success(t("Dymini Panel is up to date"));
      }
    },
    onError: (error) => toast.error(errorMessage(error, t("Could not check for updates"))),
  });
  const apply = useMutation({
    mutationFn: (track: Track) =>
      api<Schemas["UpdateStarted"]>("/api/v1/system/updates/apply", {
        method: "POST",
        body: JSON.stringify({ track }),
      }),
    onSuccess: () => {
      toast.success(t("Update started: backing up, then the panel restarts"));
      setRestartingFrom(overview.data?.current_version ?? null);
      void refresh();
    },
    onError: (error) => toast.error(errorMessage(error, t("Could not start the update"))),
  });
  const primary = useMutation({
    mutationFn: (id: string) =>
      api<Schemas["PrimaryUpdateStarted"]>(`/api/v1/system/updates/primaries/${id}`, {
        method: "POST",
      }),
    onSuccess: (result) => {
      if (!result.bootstrap_command) toast.success(t("Primary update queued"));
      void refresh();
    },
    onError: (error) => toast.error(errorMessage(error, t("Could not start the update"))),
  });
  const components = useMutation({
    mutationFn: () =>
      api<Schemas["ComponentsStarted"]>("/api/v1/system/updates/components", { method: "POST" }),
    onSuccess: (result) => {
      toast.success(
        result.queued === 0
          ? t("Every agent and cache is current")
          : t("Updating {count}", { count: result.queued }),
      );
      void refresh();
    },
    onError: (error) => toast.error(errorMessage(error, t("Could not update components"))),
  });

  const data = overview.data;
  if (!data) {
    return (
      <Card title={t("Updates")}>
        <p className="text-sm text-muted">
          {restartingFrom ? t("The panel is restarting…") : t("Loading…")}
        </p>
      </Card>
    );
  }
  const latest = data.last_check?.latest;
  const security = data.last_check?.security;
  // A newer release that adds features; without one the security update is the newest release.
  const feature = latest && latest.version !== security?.release.version ? latest : null;
  const pending = data.last_check?.pending ?? [];
  const primaries = data.components.filter((node) => node.kind !== "remote");
  const hosts = data.components.filter((node) => node.is_self || node.kind === "remote");
  const busy =
    primary.isPending ||
    components.isPending ||
    apply.isPending ||
    Boolean(restartingFrom) ||
    data.history.some((entry) => entry.status === "running");
  const canApply = !busy && !data.apply_blocker;
  const confirmApply = (track: Track, version: string) => {
    if (
      window.confirm(
        t(
          "Update the panel to {version}? A backup is taken first, and the panel is unavailable for about a minute.",
          { version },
        ),
      )
    ) {
      apply.mutate(track);
    }
  };
  const outdated = data.components.filter(
    (component) => component.agent_outdated || component.cache_outdated,
  );

  return (
    <>
      <Card title={t("Updates")}>
        {restartingFrom ? (
          <p className="mb-3 rounded-md border border-line bg-sunken p-3 text-sm">
            {t(
              "Updating from {version}. The panel backs itself up, restarts on the new version, and rolls back if the new version does not become healthy. This page reconnects on its own.",
              { version: restartingFrom },
            )}
          </p>
        ) : null}
        <dl className="grid gap-2 text-sm sm:grid-cols-[180px_1fr]">
          <dt className="text-muted">{t("Installed")}</dt>
          <dd>{data.current_version}</dd>
          <dt className="text-muted">{t("Releases from")}</dt>
          <dd>
            <a
              className="underline"
              href={`https://github.com/${data.repository}/releases`}
              target="_blank"
              rel="noreferrer"
            >
              github.com/{data.repository}
            </a>
          </dd>
          <dt className="text-muted">{t("Last checked")}</dt>
          <dd>{data.last_check ? formatTime(data.last_check.checked_at) : t("never")}</dd>
          <dt className="text-muted">{t("Status")}</dt>
          <dd className="flex flex-wrap items-center gap-2">
            {security ? <Badge value="security update available" tone="warning" /> : null}
            {feature ? <Badge value="feature update available" tone="neutral" /> : null}
            {latest
              ? null
              : data.last_check
                ? data.last_check.error
                  ? t("unknown")
                  : t("you are on the newest release")
                : t("not checked yet")}
          </dd>
        </dl>
        {data.last_check?.error ? (
          <p className="mt-3 text-sm text-danger">{data.last_check.error}</p>
        ) : null}
        {security ? (
          <UpdateOffer
            title={t("Security update {version}", { version: security.release.version })}
            description={t(
              "Security and bug fixes for the version you run. No new features, so it is safe to install right away.",
            )}
            releases={security.pending}
            verified={security.verified}
            error={security.error}
            action={t("Install security update")}
            disabled={!canApply}
            onApply={() => confirmApply("security", security.release.version)}
          />
        ) : null}
        {feature ? (
          <UpdateOffer
            title={t("Feature update {version}", { version: feature.version })}
            description={
              !security && pending.some((release) => release.security_fixes)
                ? t(
                    "New features and changes. It also has security fixes that are not available as a separate security update for your version, so install it soon.",
                  )
                : t(
                    "New features and changes, together with every fix released so far. Install it when it suits you.",
                  )
            }
            releases={pending.length ? pending : [feature]}
            verified={Boolean(data.last_check?.verified)}
            action={t("Update to {version}", { version: feature.version })}
            quiet={Boolean(security)}
            disabled={!canApply}
            onApply={() => confirmApply("latest", feature.version)}
          />
        ) : null}
        <div className="mt-4 flex flex-wrap items-center gap-2">
          <Button quiet onClick={() => check.mutate()} disabled={check.isPending}>
            {check.isPending ? t("Checking…") : t("Check now")}
          </Button>
          {data.apply_blocker ? (
            <span className="text-sm text-muted">{data.apply_blocker}</span>
          ) : null}
        </div>
        <UpdateSettingsForm data={data} onSaved={refresh} />
      </Card>
      {primaries.length > 1 ? (
        <Card title={t("Primary panels")}>
          <p className="mb-3 text-sm text-muted">
            {t(
              "Update one primary at a time to the signed version running on this dashboard. Only the selected panel restarts.",
            )}
          </p>
          <ul className="divide-y divide-line text-sm">
            {primaries.map((node) => {
              const job = data.history.find(
                (entry) =>
                  entry.component === "panel" &&
                  entry.server_id === node.server_id &&
                  entry.status === "running",
              );
              const command =
                primary.variables === node.server_id && primary.data?.history_id === job?.id
                  ? primary.data?.bootstrap_command
                  : null;
              return (
                <li key={node.server_id} className="py-3">
                  <div className="flex flex-wrap items-center gap-2">
                    <span className="break-all font-medium">{node.server_name}</span>
                    <Badge
                      value={node.online ? "online" : "offline"}
                      tone={node.online ? "ok" : "stopped"}
                    />
                    <span className="text-muted">{node.panel_version ?? t("unknown")}</span>
                    {node.is_self ? (
                      <span className="text-muted">{t("This dashboard")}</span>
                    ) : null}
                    {job ? <Badge value="running" tone="running" /> : null}
                    {node.panel_outdated && !job ? (
                      <div className="ml-auto flex flex-wrap items-center gap-2">
                        {node.bootstrap_required ? (
                          <span className="text-xs text-muted">
                            {t("One-time host command required")}
                          </span>
                        ) : null}
                        <Button
                          quiet
                          disabled={busy || !node.online || !data.signing_key}
                          onClick={() => {
                            if (
                              window.confirm(
                                t(
                                  "Update {name} to {version}? The selected panel will restart after a backup.",
                                  {
                                    name: node.server_name,
                                    version: data.current_version,
                                  },
                                ),
                              )
                            )
                              primary.mutate(node.server_id);
                          }}
                        >
                          {primary.isPending && primary.variables === node.server_id
                            ? t("Checking…")
                            : t("Update to {version}", { version: data.current_version })}
                        </Button>
                      </div>
                    ) : null}
                  </div>
                  {job && node.awaiting_bootstrap ? (
                    <div className="mt-3 rounded-md bg-sunken p-3">
                      <p>
                        {t(
                          "Run this command once on {name} within 15 minutes. Future updates only need the dashboard.",
                          { name: node.server_name },
                        )}
                      </p>
                      {command ? (
                        <div className="mt-2 flex items-center gap-2">
                          <code className="min-w-0 flex-1 break-all text-xs">{command}</code>
                          <CopyButton value={command} />
                        </div>
                      ) : (
                        <p className="text-muted">
                          {t("Open Update history below to find the command.")}
                        </p>
                      )}
                    </div>
                  ) : null}
                </li>
              );
            })}
          </ul>
        </Card>
      ) : null}
      <Card title={t("Agents and caches")}>
        <p className="mb-3 text-sm text-muted">
          {t(
            "Agents get the binary bundled with this panel and restart; one that cannot reach the panel afterwards puts its previous binary back. Caches are recreated from the release image and rolled back if they fail their health check.",
          )}
        </p>
        <div className="overflow-x-auto">
          <table className="w-full text-left text-sm">
            <thead className="text-muted">
              <tr>
                <th className="py-2 pr-3 font-medium">{t("Server")}</th>
                <th className="py-2 pr-3 font-medium">{t("Agent")}</th>
                <th className="py-2 pr-3 font-medium">{t("Cache image")}</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-line">
              {hosts.map((component) => (
                <tr key={component.server_id}>
                  <td className="py-2 pr-3">
                    {component.server_name}{" "}
                    {component.online ? null : <Badge value="offline" tone="stopped" />}
                  </td>
                  <td className="py-2 pr-3">
                    {component.is_self ? (
                      <span className="text-muted">{t("panel host")}</span>
                    ) : (
                      <span className="flex items-center gap-2">
                        {component.agent_version ?? t("unknown")}
                        {component.agent_outdated ? (
                          <Badge value="outdated" tone="partial" />
                        ) : null}
                      </span>
                    )}
                  </td>
                  <td className="py-2 pr-3">
                    <span className="flex items-center gap-2 break-all font-mono text-xs">
                      {component.cache_image ?? t("not installed")}
                      {component.cache_outdated ? <Badge value="outdated" tone="partial" /> : null}
                    </span>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
        {hosts.length === 0 ? <Empty>{t("No servers yet.")}</Empty> : null}
        <div className="mt-3 flex flex-wrap items-center gap-2">
          <Button
            quiet
            onClick={() => components.mutate()}
            disabled={busy || outdated.length === 0}
          >
            {outdated.length === 0
              ? t("Everything is current")
              : t("Update {count} server(s)", { count: outdated.length })}
          </Button>
          {data.target_cache_image ? null : (
            <span className="text-sm text-muted">
              {t("No signed release is known for {version}, so caches are left as they are.", {
                version: data.current_version,
              })}
            </span>
          )}
        </div>
      </Card>
      <Card title={t("Update history")}>
        <ul className="divide-y divide-line text-sm">
          {data.history.map((entry) => (
            <li key={entry.id} className="py-2">
              <details>
                <summary className="flex min-h-11 cursor-pointer flex-wrap items-center gap-2 [overflow-wrap:anywhere]">
                  <Badge value={entry.status.replace("_", " ")} tone={entry.status} />
                  <span className="min-w-0 max-w-full font-medium">
                    {entry.component}
                    {entry.server_name ? ` ${t("on {name}", { name: entry.server_name })}` : ""}
                  </span>
                  <span className="min-w-0 max-w-full text-muted">
                    {entry.from_version ?? "?"} → {entry.to_version}
                  </span>
                  <span className="ml-auto text-xs text-muted">{formatTime(entry.started_at)}</span>
                </summary>
                <pre
                  tabIndex={0}
                  className="mt-2 min-w-0 max-w-full max-h-[min(18rem,60dvh)] overflow-auto whitespace-pre-wrap [overflow-wrap:anywhere] rounded-md bg-sunken p-3 text-xs"
                >
                  <AnsiText>{entry.logs || t("No output yet.")}</AnsiText>
                </pre>
              </details>
            </li>
          ))}
        </ul>
        {data.history.length === 0 ? <Empty>{t("No updates yet.")}</Empty> : null}
      </Card>
    </>
  );
}

/** One update the panel can install, with the notes of every release it brings in. */
function UpdateOffer({
  title,
  description,
  releases,
  verified,
  error,
  action,
  quiet,
  disabled,
  onApply,
}: {
  title: string;
  description: string;
  /** Oldest first, as the API returns them; shown newest first. */
  releases: Release[];
  verified: boolean;
  error?: string | null;
  action: string;
  quiet?: boolean;
  disabled: boolean;
  onApply: () => void;
}) {
  const t = useT();
  return (
    <section className="mt-4 rounded-md border border-line" aria-label={title}>
      <div className="flex flex-wrap items-center gap-x-3 gap-y-2 border-b border-line px-4 py-3">
        <div className="min-w-0 flex-1 basis-64">
          <h3 className="flex flex-wrap items-center gap-2 text-sm font-semibold text-ink">
            {title}
            <Badge
              value={verified ? "signature verified" : "not verified"}
              tone={verified ? "ok" : "failed"}
            />
          </h3>
          <p className="mt-1 text-sm text-muted">{description}</p>
          {error ? <p className="mt-1 text-sm text-danger">{error}</p> : null}
        </div>
        <Button quiet={quiet} onClick={onApply} disabled={disabled || !verified}>
          {action}
        </Button>
      </div>
      <p className="px-4 pt-3 text-xs font-medium text-muted">
        {releases.length > 1
          ? t("What this update installs ({count} releases)", { count: releases.length })
          : t("What this update installs")}
      </p>
      <div className="max-h-96 divide-y divide-line overflow-y-auto">
        {[...releases].reverse().map((release) => (
          <article key={release.version} className="px-4 py-3">
            <header className="mb-2 flex flex-wrap items-baseline gap-x-3 gap-y-1">
              <span className="font-semibold text-ink">{release.version}</span>
              {release.published_at ? (
                <time className="text-xs text-muted" dateTime={release.published_at}>
                  {formatTime(release.published_at)}
                </time>
              ) : null}
              {release.html_url ? (
                <a
                  className="ml-auto text-xs underline"
                  href={release.html_url}
                  target="_blank"
                  rel="noreferrer"
                >
                  {t("Open on GitHub")}
                </a>
              ) : null}
            </header>
            {release.notes?.trim() ? (
              <ReleaseNotes notes={release.notes} />
            ) : (
              <p className="text-sm text-muted">
                {t("No release notes were published for this version.")}
              </p>
            )}
          </article>
        ))}
      </div>
    </section>
  );
}

function UpdateSettingsForm({ data, onSaved }: { data: Overview; onSaved: () => void }) {
  const t = useT();
  const [channel, setChannel] = useState(data.channel);
  const [automatic, setAutomatic] = useState(
    data.auto_update ? "all" : data.auto_security_update ? "security" : "off",
  );
  const [maintenance, setMaintenance] = useState(data.maintenance_window ?? "");
  const save = useMutation({
    mutationFn: () =>
      api<Overview>("/api/v1/system/updates/settings", {
        method: "PUT",
        body: JSON.stringify({
          channel,
          auto_update: automatic === "all",
          auto_security_update: automatic !== "off",
          maintenance_window: maintenance.trim() || null,
        }),
      }),
    onSuccess: () => {
      toast.success(t("Update settings saved"));
      onSaved();
    },
    onError: (error) => toast.error(errorMessage(error, t("Could not save update settings"))),
  });
  return (
    <form
      className="mt-5 grid gap-3 border-t border-line pt-4 md:grid-cols-2"
      onSubmit={(event) => {
        event.preventDefault();
        save.mutate();
      }}
    >
      <PickField
        label={t("Channel")}
        options={UPDATE_CHANNELS}
        value={channel}
        onPick={setChannel}
      />
      <Field
        label={t("Maintenance window (UTC)")}
        presets={
          <QuickPick
            label={t("Maintenance window presets")}
            options={MAINTENANCE_WINDOWS}
            value={maintenance}
            onPick={setMaintenance}
          />
        }
      >
        <TextInput
          placeholder="02:00-05:00"
          pattern="\d\d:\d\d-\d\d:\d\d"
          value={maintenance}
          onChange={(event) => setMaintenance(event.target.value)}
        />
      </Field>
      <div className="md:col-span-2">
        <PickField
          label={t("Install automatically")}
          hint={t(
            "Only releases with a valid signature are installed, inside the maintenance window, after a backup.",
          )}
          options={AUTO_UPDATES}
          value={automatic}
          onPick={setAutomatic}
        />
      </div>
      <div className="md:col-span-2">
        <Button type="submit" quiet disabled={save.isPending}>
          {t("Save")}
        </Button>
      </div>
    </form>
  );
}
