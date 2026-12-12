import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useMemo, useState } from "react";
import { Link } from "react-router-dom";
import { toast } from "sonner";
import { api, download } from "../api";
import { BackupJobForm, PanelRestoreHint, RunProgress } from "../components/backups";
import { Icon } from "../components/icons";
import { MetricCell, MetricStrip } from "../components/ops-ui";
import { StorageBackupVerifier } from "../components/storage-backup-verify";
import {
  Alert,
  Badge,
  Button,
  Card,
  Dialog,
  Empty,
  Field,
  Select,
  Tabs,
  TextInput,
} from "../components/ui";
import {
  errorMessage,
  formatBytes,
  formatDuration,
  formatRelative,
  formatTime,
} from "../format";
import { useT } from "../i18n";
import type { Schemas } from "../types";

type BackupTab = "overview" | "copies" | "storage" | "create";
type CheckStatus = "pass" | "warn" | "fail";

interface ReadinessCheck {
  id: string;
  label: string;
  status: CheckStatus;
  detail: string;
  action?: { label: string; to?: string; onClick?: () => void; disabled?: boolean };
}

function formatRetention(retention: unknown, t: ReturnType<typeof useT>): string {
  if (!retention || typeof retention !== "object") return "—";
  const r = retention as Record<string, unknown>;
  const parts: string[] = [];
  if (typeof r.keep_last === "number" && r.keep_last > 0) {
    parts.push(t("keep last {n}", { n: r.keep_last }));
  }
  if (typeof r.keep_days === "number" && r.keep_days > 0) {
    parts.push(t("{n} days", { n: r.keep_days }));
  }
  if (typeof r.daily === "number" && r.daily > 0) {
    parts.push(t("{n} daily", { n: r.daily }));
  }
  if (typeof r.weekly === "number" && r.weekly > 0) {
    parts.push(t("{n} weekly", { n: r.weekly }));
  }
  if (typeof r.monthly === "number" && r.monthly > 0) {
    parts.push(t("{n} monthly", { n: r.monthly }));
  }
  return parts.length > 0 ? parts.join(" · ") : JSON.stringify(retention);
}

export function SystemBackupsPage() {
  const t = useT();
  const client = useQueryClient();
  const [tab, setTab] = useState<BackupTab>("overview");
  const [limit, setLimit] = useState(50);
  const [remove, setRemove] = useState<Schemas["PanelBackupObject"] | null>(null);
  const [verifyWithPassphrase, setVerifyWithPassphrase] =
    useState<Schemas["PanelBackupObject"] | null>(null);
  const [customPassphrase, setCustomPassphrase] = useState("");
  const [watching, setWatching] = useState<{ runId: string; name: string } | null>(null);
  const runJob = useMutation({
    mutationFn: (job: { id: string; name: string }) =>
      api<Schemas["RunAccepted"]>(`/api/v1/backup-jobs/${job.id}/run`, { method: "POST" }),
    onSuccess: (accepted, job) => {
      toast.success(t("Backup started"));
      setWatching({ runId: accepted.run_id, name: job.name });
      void client.invalidateQueries({ queryKey: ["panel-backups"] });
      void client.invalidateQueries({ queryKey: ["panel-backup-health"] });
    },
    onError: (e) => toast.error(errorMessage(e, t("Could not start the backup"))),
  });

  // Filters for Remote Copies tab
  const [search, setSearch] = useState("");
  const [presenceFilter, setPresenceFilter] = useState<"all" | "present" | "missing" | "unavailable">("all");
  const [verifyFilter, setVerifyFilter] = useState<
    "all" | "succeeded" | "failed" | "unverified" | "running"
  >("all");
  const [destinationFilter, setDestinationFilter] = useState("all");

  // One-off download form state
  const [passphrase, setPassphrase] = useState("");
  const [confirm, setConfirm] = useState("");
  const [includeHistory, setIncludeHistory] = useState(false);

  const info = useQuery({
    queryKey: ["system"],
    queryFn: () => api<Schemas["SystemInfo"]>("/api/v1/system"),
  });
  const inventory = useQuery({
    queryKey: ["panel-backups", limit],
    queryFn: () =>
      api<Schemas["PanelBackupInventory"]>(`/api/v1/system/panel-backups?limit=${limit}`),
    refetchInterval: (query) =>
      query.state.data?.objects.some((o) => o.verification?.status === "running") ? 3000 : 60000,
  });
  const destinations = useQuery({
    queryKey: ["s3-destinations"],
    queryFn: () => api<{ id: string; name: string }[]>("/api/v1/s3-destinations"),
  });

  const refreshAll = () => {
    void client.invalidateQueries({ queryKey: ["panel-backups"] });
    void client.invalidateQueries({ queryKey: ["panel-backup-health"] });
    void client.invalidateQueries({ queryKey: ["statistics"] });
  };

  const action = useMutation({
    mutationFn: ({
      url,
      method,
      body,
    }: {
      url: string;
      method: string;
      body?: unknown;
      successMessage?: string;
    }) =>
      api(url, {
        method,
        body: body === undefined ? undefined : JSON.stringify(body),
      }),
    onSuccess: (_, vars) => {
      if (vars.successMessage) {
        toast.success(vars.successMessage);
      }
      setRemove(null);
      setVerifyWithPassphrase(null);
      setCustomPassphrase("");
      refreshAll();
    },
    onError: (e) => toast.error(errorMessage(e, t("Save failed"))),
  });

  const fetchCopy = useMutation({
    mutationFn: (o: Schemas["PanelBackupObject"]) =>
      download(`/api/v1/system/panel-backups/${o.run_id}/copies/${o.destination_id}/download`),
    onError: (e) => toast.error(errorMessage(e, t("Could not load"))),
  });

  const manualBackup = useMutation({
    mutationFn: () =>
      download("/api/v1/system/backup", {
        method: "POST",
        body: JSON.stringify({ passphrase, include_history: includeHistory }),
      }),
    onSuccess: () => {
      toast.success(t("Panel backup downloaded; keep the passphrase with it"));
      setPassphrase("");
      setConfirm("");
    },
    onError: (error) => toast.error(errorMessage(error, t("Could not create the panel backup"))),
  });

  const data = inventory.data;
  const jobs = data?.jobs ?? [];
  const objects = data?.objects ?? [];
  const health = data?.health;
  const destList = destinations.data ?? [];

  const destName = (id: string) => destList.find((d) => d.id === id)?.name ?? id;

  const presentObjects = useMemo(
    () => objects.filter((o) => o.presence === "present"),
    [objects],
  );
  const verifiedPassed = useMemo(
    () => presentObjects.filter((o) => o.verification?.status === "succeeded"),
    [presentObjects],
  );
  const verifiedFailed = useMemo(
    () => presentObjects.filter((o) => o.verification?.status === "failed"),
    [presentObjects],
  );
  const anyVerifying = useMemo(
    () => objects.some((o) => o.verification?.status === "running"),
    [objects],
  );
  const totalBytes = useMemo(
    () => presentObjects.reduce((sum, o) => sum + (o.size_bytes ?? 0), 0),
    [presentObjects],
  );
  const enabledPanelDbJobs = useMemo(
    () => jobs.filter((j) => j.enabled && j.target_kind === "panel_db"),
    [jobs],
  );
  const latestPresent = useMemo(
    () => presentObjects.find((o) => o.target_kind === "panel_db") ?? presentObjects[0],
    [presentObjects],
  );

  const readinessChecks = useMemo<ReadinessCheck[]>(() => {
    const checks: ReadinessCheck[] = [];

    // 1. pg_dump binary
    checks.push({
      id: "pg_dump",
      label: t("pg_dump tool available"),
      status: info.data?.pg_dump ? "pass" : info.isPending ? "warn" : "fail",
      detail: info.data?.pg_dump
        ? info.data.pg_dump
        : t("pg_dump is missing — panel backups cannot run."),
    });

    // 2. S3 destinations
    checks.push({
      id: "s3",
      label: t("S3 destination configured"),
      status: destList.length > 0 ? "pass" : "fail",
      detail:
        destList.length > 0
          ? t("{count} S3 destination(s) available", { count: destList.length })
          : t("Add an S3 or R2 destination to store off-server backups."),
      action:
        destList.length === 0
          ? { label: t("Add S3 destination"), to: "/storage/s3" }
          : undefined,
    });

    // 3. Scheduled full-panel job
    const scheduledEnabled = enabledPanelDbJobs.filter((j) => Boolean(j.schedule_cron));
    checks.push({
      id: "schedule",
      label: t("Scheduled full-panel backup active"),
      status:
        scheduledEnabled.length > 0
          ? "pass"
          : enabledPanelDbJobs.length > 0
            ? "warn"
            : "fail",
      detail:
        scheduledEnabled.length > 0
          ? t("{count} active scheduled full-panel job(s)", { count: scheduledEnabled.length })
          : enabledPanelDbJobs.length > 0
            ? t("Panel backup jobs exist, but none have an automatic cron schedule.")
            : t("No enabled full-panel backup job configured."),
      action:
        scheduledEnabled.length === 0
          ? { label: t("Create schedule"), onClick: () => setTab("create") }
          : undefined,
    });

    // 4. Backup freshness
    checks.push({
      id: "freshness",
      label: t("Recent successful backup"),
      status:
        health?.last_success && !health.stale
          ? "pass"
          : health?.last_success
            ? "warn"
            : "fail",
      detail: health?.last_success
        ? t("Last succeeded {when} (age {age})", {
            when: formatRelative(health.last_success),
            age:
              health.age_seconds != null
                ? formatDuration(health.age_seconds * 1000)
                : "—",
          })
        : t("No successful full-panel backup has completed yet."),
    });

    // 5. Failing streak
    const streak = health?.failing_streak ?? 0;
    checks.push({
      id: "streak",
      label: t("No consecutive backup failures"),
      status: streak === 0 ? "pass" : "fail",
      detail:
        streak === 0
          ? t("Latest scheduled runs completed without a failing streak.")
          : t("{count} consecutive failed backup run(s)", { count: streak }),
    });

    // 6. Encryption coverage
    const unencryptedJobs = jobs.filter((j) => j.target_kind === "panel_db" && !j.encrypted);
    checks.push({
      id: "encryption",
      label: t("Backup encryption enabled"),
      status:
        jobs.length === 0
          ? "warn"
          : unencryptedJobs.length === 0
            ? "pass"
            : "warn",
      detail:
        jobs.length === 0
          ? t("Configure a passphrase when creating a panel backup job.")
          : unencryptedJobs.length === 0
            ? t("All panel database backup jobs encrypt archives before upload.")
            : t("{count} panel backup job(s) do not have encryption enabled.", {
                count: unencryptedJobs.length,
              }),
    });

    // 7. Remote verification: the newest full-panel run counts as verified when
    // any of its present copies passed verification.
    const latestCopies = latestPresent
      ? presentObjects.filter((o) => o.run_id === latestPresent.run_id)
      : [];
    const copyStatuses = latestCopies.map((o) => o.verification?.status);
    const latestStatus = copyStatuses.includes("succeeded")
      ? "succeeded"
      : copyStatuses.includes("running")
        ? "running"
        : copyStatuses.length > 0 && copyStatuses.every((status) => status === "failed")
          ? "failed"
          : undefined;
    const failedCopy = latestCopies.find((o) => o.verification?.status === "failed");
    const toVerify =
      latestCopies.find((o) => !o.verification || o.verification.status !== "failed") ??
      latestPresent;
    const latestIsSettings = latestPresent?.target_kind === "panel_settings";
    checks.push({
      id: "verification",
      label: t("Latest remote copy verification"),
      status:
        latestStatus === "succeeded"
          ? "pass"
          : latestStatus === "failed"
            ? "fail"
            : "warn",
      detail: !latestPresent
        ? t("No remote copy is available to verify yet.")
        : latestStatus === "succeeded"
          ? latestIsSettings
            ? t("Latest settings export copy passed SHA-256 and JSON integrity checks.")
            : t("Latest copy passed SHA-256, decryption, and pg_restore --list checks.")
          : latestStatus === "running"
            ? t("Verification is currently running…")
            : latestStatus === "failed"
              ? failedCopy?.verification?.error || t("Latest copy failed verification.")
              : t("Latest remote copy has not been verified yet."),
      action:
        toVerify && latestStatus !== "succeeded" && latestStatus !== "running"
          ? {
              label: t("Verify latest"),
              disabled: action.isPending || anyVerifying,
              onClick: () =>
                action.mutate({
                  url: `/api/v1/system/panel-backups/${toVerify.run_id}/verify`,
                  method: "POST",
                  body: { destination_id: toVerify.destination_id },
                  successMessage: t("Backup verification started"),
                }),
            }
          : undefined,
    });

    return checks;
  }, [info.data, info.isPending, destList.length, enabledPanelDbJobs, health, jobs, latestPresent, presentObjects, action, anyVerifying, t]);

  const passedChecks = readinessChecks.filter((c) => c.status === "pass").length;

  const filteredObjects = useMemo(() => {
    const q = search.trim().toLowerCase();
    return objects.filter((o) => {
      if (presenceFilter !== "all" && o.presence !== presenceFilter) return false;
      if (destinationFilter !== "all" && o.destination_id !== destinationFilter) return false;
      if (verifyFilter !== "all") {
        const st = o.verification?.status ?? "unverified";
        if (st !== verifyFilter) return false;
      }
      if (q) {
        const hit =
          o.key.toLowerCase().includes(q) ||
          o.job_name.toLowerCase().includes(q) ||
          (o.version ?? "").toLowerCase().includes(q) ||
          destName(o.destination_id).toLowerCase().includes(q);
        if (!hit) return false;
      }
      return true;
    });
  }, [objects, search, presenceFilter, verifyFilter, destinationFilter, destList]);

  const mismatch = confirm.length > 0 && confirm !== passphrase;
  const healthTone = health?.warning
    ? "danger"
    : health?.configured && !health?.stale
      ? "pine"
      : "warning";

  return (
    <>
      {watching ? (
        <RunProgress
          runId={watching.runId}
          title={t("Backup: {name}", { name: watching.name })}
          onClose={() => {
            setWatching(null);
            refreshAll();
          }}
        />
      ) : null}
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div>
          <h1 className="text-2xl font-semibold">{t("Panel backups")}</h1>
          <p className="mt-1 text-sm text-muted">
            {t(
              "Monitor panel backup readiness, verify remote S3 copies without touching live data, and manage full-panel recovery archives.",
            )}
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <Link
            to="/storage/backups"
            className="inline-flex h-8.5 items-center gap-1.5 rounded-control border border-line bg-surface px-3 text-xs font-medium text-ink-soft transition-colors hover:border-line-strong hover:text-ink"
          >
            <Icon name="archive" size={14} />
            {t("Archive backups")}
          </Link>
          <Button
            quiet
            size="sm"
            disabled={inventory.isFetching}
            onClick={() => {
              void inventory.refetch();
            }}
          >
            <Icon name="refresh" size={14} className={inventory.isFetching ? "animate-spin" : ""} />
            {t("Refresh")}
          </Button>
        </div>
      </div>

      {health?.warning ? (
        <Alert tone="warning" title={t("Backup attention needed")}>
          {t(health.warning)}
        </Alert>
      ) : null}

      {inventory.error ? (
        <Alert tone="error">{errorMessage(inventory.error, t("Could not load"))}</Alert>
      ) : null}

      <MetricStrip columns={4}>
        <MetricCell
          label={t("Backup health")}
          value={
            health?.warning
              ? t("Warning")
              : health?.configured
                ? t("Healthy")
                : t("Not set up")
          }
          loading={inventory.isPending}
          tone={healthTone}
          caption={
            health?.last_success
              ? t("Last ok: {when}", { when: formatRelative(health.last_success) })
              : t("No completed backup yet")
          }
        />
        <MetricCell
          label={t("Readiness checks")}
          value={passedChecks}
          suffix={`/ ${readinessChecks.length}`}
          loading={inventory.isPending || info.isPending}
          tone={passedChecks === readinessChecks.length ? "pine" : "warning"}
          caption={
            health?.failing_streak
              ? t("{count} failing streak", { count: health.failing_streak })
              : t("{enabled} of {total} jobs enabled", {
                  enabled: jobs.filter((j) => j.enabled).length,
                  total: jobs.length,
                })
          }
        />
        <MetricCell
          label={t("Remote copies")}
          value={presentObjects.length}
          suffix={objects.length !== presentObjects.length ? `/ ${objects.length}` : undefined}
          loading={inventory.isPending}
          caption={formatBytes(totalBytes)}
        />
        <MetricCell
          label={t("Verified copies")}
          value={verifiedPassed.length}
          suffix={`/ ${presentObjects.length}`}
          loading={inventory.isPending}
          tone={
            verifiedFailed.length > 0
              ? "danger"
              : verifiedPassed.length > 0
                ? "pine"
                : "default"
          }
          caption={
            anyVerifying
              ? t("Verification running…")
              : verifiedFailed.length > 0
                ? t("{count} failed verification", { count: verifiedFailed.length })
                : t("Non-destructive integrity checks")
          }
        />
      </MetricStrip>

      <Tabs
        tabs={[
          ["overview", "Readiness & schedules"],
          ["copies", "Remote copies & verification"],
          ["storage", "Verify from storage"],
          ["create", "New schedule & manual backup"],
        ]}
        active={tab}
        onChange={setTab}
      />

      {tab === "overview" ? (
        <div className="space-y-6">
          <Card
            title={t("Backup readiness checks")}
            description={t(
              "Automated checks covering dump tools, S3 storage, scheduling, freshness, encryption, and remote integrity verification.",
            )}
          >
            <ul className="divide-y divide-line">
              {readinessChecks.map((check) => (
                <li
                  key={check.id}
                  className="flex flex-wrap items-center justify-between gap-3 py-3 text-sm"
                >
                  <div className="flex min-w-0 items-start gap-3">
                    <span
                      className={`mt-0.5 inline-flex size-5 shrink-0 items-center justify-center rounded-full text-xs font-semibold ${
                        check.status === "pass"
                          ? "bg-pine/15 text-pine"
                          : check.status === "warn"
                            ? "bg-amber/15 text-amber"
                            : "bg-danger-soft text-danger"
                      }`}
                    >
                      {check.status === "pass" ? "✓" : check.status === "warn" ? "!" : "✗"}
                    </span>
                    <div className="min-w-0">
                      <p className="font-medium text-ink">{check.label}</p>
                      <p className="text-xs text-muted">{check.detail}</p>
                    </div>
                  </div>
                  <div className="flex shrink-0 items-center gap-2">
                    {check.action?.to ? (
                      <Link
                        to={check.action.to}
                        className="text-xs font-medium text-accent hover:underline"
                      >
                        {check.action.label}
                      </Link>
                    ) : check.action?.onClick ? (
                      <Button
                        quiet
                        size="sm"
                        disabled={check.action.disabled}
                        onClick={check.action.onClick}
                      >
                        {check.action.label}
                      </Button>
                    ) : null}
                    <Badge
                      value={
                        check.status === "pass"
                          ? "ok"
                          : check.status === "warn"
                            ? "warning"
                            : "failed"
                      }
                      tone={
                        check.status === "pass"
                          ? "success"
                          : check.status === "warn"
                            ? "warning"
                            : "danger"
                      }
                    />
                  </div>
                </li>
              ))}
            </ul>
          </Card>

          <Card
            title={t("Scheduled panel backup jobs")}
            description={t(
              "Jobs targeting the panel database (with master key) or panel settings exports.",
            )}
            actions={
              <Button size="sm" onClick={() => setTab("create")}>
                {t("New schedule")}
              </Button>
            }
          >
            {inventory.isPending ? (
              <p className="text-sm text-muted">{t("Loading…")}</p>
            ) : jobs.length === 0 ? (
              <Empty>
                {t("No panel backup jobs configured yet. Create a scheduled full-panel backup.")}
              </Empty>
            ) : (
              <div className="grid gap-3">
                {jobs.map((job) => (
                  <article
                    key={job.id}
                    className="flex flex-wrap items-start justify-between gap-4 rounded-lg border border-line p-4 text-sm"
                  >
                    <div className="min-w-0 space-y-1.5">
                      <div className="flex flex-wrap items-center gap-2">
                        <h3 className="font-semibold text-ink">{job.name}</h3>
                        <Badge value={job.enabled ? "enabled" : "disabled"} />
                        <Badge value={job.target_kind} tone="neutral" />
                        {job.encrypted ? (
                          <Badge value="encrypted" tone="success" />
                        ) : (
                          <Badge value="unencrypted" tone="warning" />
                        )}
                      </div>
                      <p className="text-xs text-muted">
                        {t("Schedule")}:{" "}
                        <span className="font-mono text-ink">
                          {job.schedule_cron || t("Manual only")}
                        </span>{" "}
                        ({job.timezone}) · {t("Retention")}: {formatRetention(job.retention, t)}
                      </p>
                      <p className="text-xs text-muted">
                        {t("S3 destinations")}:{" "}
                        <span className="text-ink">
                          {job.destination_ids.map(destName).join(", ") || "—"}
                        </span>{" "}
                        · {t("Include history")}:{" "}
                        {job.includes_history ? t("Enabled") : t("Disabled")}
                      </p>
                    </div>
                    <Button
                      quiet
                      size="sm"
                      disabled={runJob.isPending}
                      onClick={() => runJob.mutate({ id: job.id, name: job.name })}
                    >
                      {t("Run now")}
                    </Button>
                  </article>
                ))}
              </div>
            )}
          </Card>
        </div>
      ) : null}

      {tab === "copies" ? (
        <div className="space-y-6">
          <Card
            title={t("Destination backups")}
            description={t(
              "Managed destination copies are checked remotely. Verification checks SHA-256, authenticated decryption, archive contents and pg_restore --list without changing live data.",
            )}
          >
            <div className="mb-4 grid gap-2 sm:grid-cols-2 lg:grid-cols-4">
              <TextInput
                value={search}
                onChange={(e) => setSearch(e.target.value)}
                placeholder={t("Search key, version, destination…")}
              />
              <Select
                value={presenceFilter}
                onChange={(e) =>
                  setPresenceFilter(
                    e.target.value as "all" | "present" | "missing" | "unavailable",
                  )
                }
              >
                <option value="all">{t("All presence states")}</option>
                <option value="present">{t("Present on S3")}</option>
                <option value="missing">{t("Missing on S3")}</option>
                <option value="unavailable">{t("Unavailable")}</option>
              </Select>
              <Select
                value={verifyFilter}
                onChange={(e) =>
                  setVerifyFilter(
                    e.target.value as "all" | "succeeded" | "failed" | "unverified" | "running",
                  )
                }
              >
                <option value="all">{t("All verification states")}</option>
                <option value="succeeded">{t("Verified (passed)")}</option>
                <option value="failed">{t("Verification failed")}</option>
                <option value="unverified">{t("Not verified")}</option>
                <option value="running">{t("Running")}</option>
              </Select>
              <Select
                value={destinationFilter}
                onChange={(e) => setDestinationFilter(e.target.value)}
              >
                <option value="all">{t("All S3 destinations")}</option>
                {destList.map((d) => (
                  <option key={d.id} value={d.id}>
                    {d.name}
                  </option>
                ))}
              </Select>
            </div>

            {inventory.isPending ? (
              <p className="text-sm text-muted">{t("Loading…")}</p>
            ) : filteredObjects.length === 0 ? (
              <Empty>
                {objects.length === 0
                  ? t("No completed panel backup copies are recorded.")
                  : t("No backup copies match the selected filters.")}
              </Empty>
            ) : (
              <div className="space-y-3">
                {filteredObjects.map((o) => (
                  <article
                    key={`${o.run_id}-${o.destination_id}-${o.key}`}
                    className="min-w-0 space-y-2.5 rounded-lg border border-line p-4 text-sm"
                  >
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <div className="flex flex-wrap items-center gap-2">
                        <span className="font-medium text-ink">{formatTime(o.created_at)}</span>
                        <span className="text-xs text-muted">{o.job_name}</span>
                        <Badge value={o.target_kind} tone="neutral" />
                        <span className="text-xs text-muted tabular-nums">
                          {formatBytes(o.size_bytes)}
                        </span>
                        <Badge
                          value={o.presence}
                          tone={
                            o.presence === "present"
                              ? "success"
                              : o.presence === "missing"
                                ? "danger"
                                : "warning"
                          }
                        />
                        <Badge value={`v${o.version ?? "—"}`} tone="neutral" />
                        <Badge
                          value={o.encrypted ? "encrypted" : "unencrypted"}
                          tone={o.encrypted ? "success" : "warning"}
                        />
                      </div>
                      <span className="text-xs font-medium text-muted">
                        {destName(o.destination_id)}
                      </span>
                    </div>

                    <p className="break-all font-mono text-xs text-muted">{o.key}</p>

                    <div className="flex flex-wrap items-center justify-between gap-2 rounded-control bg-paper px-3 py-2 text-xs">
                      {o.verification ? (
                        <div className="flex flex-wrap items-center gap-2">
                          <span className="text-muted">{t("Verification")}:</span>
                          <Badge value={o.verification.status} />
                          <span className="text-muted">
                            {formatTime(
                              o.verification.finished_at ?? o.verification.started_at,
                            )}
                          </span>
                          {o.verification.error ? (
                            <span role="alert" className="break-words text-danger">
                              — {o.verification.error}
                            </span>
                          ) : null}
                        </div>
                      ) : (
                        <span className="text-muted">{t("Not verified yet")}</span>
                      )}
                      <div className="flex flex-wrap gap-2">
                        <Button
                          quiet
                          size="sm"
                          disabled={
                            action.isPending || o.presence !== "present" || anyVerifying
                          }
                          onClick={() =>
                            action.mutate({
                              url: `/api/v1/system/panel-backups/${o.run_id}/verify`,
                              method: "POST",
                              body: { destination_id: o.destination_id },
                              successMessage: t("Backup verification started"),
                            })
                          }
                        >
                          {t("Verify backup")}
                        </Button>
                        {o.encrypted && o.verification?.status === "failed" ? (
                          <Button
                            quiet
                            size="sm"
                            disabled={
                              action.isPending || o.presence !== "present" || anyVerifying
                            }
                            onClick={() => {
                              setCustomPassphrase("");
                              setVerifyWithPassphrase(o);
                            }}
                          >
                            {t("Verify with passphrase")}
                          </Button>
                        ) : null}
                        <Button
                          quiet
                          size="sm"
                          disabled={fetchCopy.isPending || o.presence !== "present"}
                          onClick={() => fetchCopy.mutate(o)}
                        >
                          {t("Download")}
                        </Button>
                        <Button
                          quiet
                          size="sm"
                          disabled={action.isPending}
                          onClick={() => setRemove(o)}
                        >
                          {t("Delete")}
                        </Button>
                      </div>
                    </div>

                    <details className="text-xs">
                      <summary className="cursor-pointer py-1 font-medium text-muted hover:text-ink">
                        {t("Contents manifest")}
                      </summary>
                      <pre className="mt-2 max-h-64 overflow-auto rounded-control border border-line bg-paper p-3 whitespace-pre-wrap break-all font-mono text-[11px]">
                        {o.manifest
                          ? JSON.stringify(o.manifest, null, 2)
                          : t("Manifest unknown until verification.")}
                      </pre>
                    </details>
                  </article>
                ))}
              </div>
            )}

            {limit < 200 && objects.length >= limit ? (
              <div className="mt-4">
                <Button quiet onClick={() => setLimit(Math.min(200, limit + 50))}>
                  {t("Load more")}
                </Button>
              </div>
            ) : null}
          </Card>

          <PanelRestoreHint />
        </div>
      ) : null}

      {tab === "storage" ? <StorageBackupVerifier /> : null}

      {tab === "create" ? (
        <div className="space-y-6">
          <Card title={t("Scheduled panel backups")}>
            <p className="mb-3 text-sm text-muted">
              {t(
                "Upload encrypted panel backups or settings exports to S3 on a schedule. Completed copies appear in the Remote copies tab.",
              )}
            </p>
            <BackupJobForm
              target={{ panel: true }}
              onSaved={() => {
                refreshAll();
                setTab("overview");
              }}
            />
          </Card>

          <Card title={t("Download on-demand panel backup")}>
            <p className="mb-3 text-sm text-muted">
              {t(
                "A complete copy of the panel: the database (projects, services, domains, users, backup jobs, encrypted secrets) and the master key that decrypts it. It is encrypted with the passphrase you choose here; Dymini Panel does not store it.",
              )}
            </p>
            <form
              className="space-y-3"
              onSubmit={(event) => {
                event.preventDefault();
                if (!mismatch) {
                  manualBackup.mutate();
                }
              }}
            >
              <div className="grid gap-3 md:grid-cols-2">
                <Field label={t("Passphrase (12+ characters)")}>
                  <TextInput
                    type="password"
                    autoComplete="new-password"
                    required
                    minLength={12}
                    value={passphrase}
                    onChange={(event) => setPassphrase(event.target.value)}
                  />
                </Field>
                <Field label={t("Repeat passphrase")}>
                  <TextInput
                    type="password"
                    autoComplete="new-password"
                    required
                    value={confirm}
                    onChange={(event) => setConfirm(event.target.value)}
                  />
                </Field>
              </div>
              {mismatch ? (
                <p className="text-sm text-danger">{t("The passphrases differ.")}</p>
              ) : null}
              <label className="flex items-center gap-2 text-sm">
                <input
                  type="checkbox"
                  checked={includeHistory}
                  onChange={(event) => setIncludeHistory(event.target.checked)}
                />
                {t("Include log lines, metric samples, and sessions (larger)")}
              </label>
              <Button type="submit" disabled={manualBackup.isPending || mismatch}>
                {manualBackup.isPending ? t("Creating backup…") : t("Download panel backup")}
              </Button>
            </form>
            <PanelRestoreHint />
          </Card>
        </div>
      ) : null}

      {remove ? (
        <Dialog
          open
          onClose={() => {
            if (!action.isPending) setRemove(null);
          }}
          title={t("Delete backup copy?")}
        >
          <p className="mb-3 break-all font-mono text-xs">{remove.key}</p>
          <p className="mb-4 text-sm text-danger">
            {t(
              "Only this destination copy is deleted. This cannot be undone; keep another verified recovery copy.",
            )}
          </p>
          <div className="flex justify-end gap-2">
            <Button quiet disabled={action.isPending} onClick={() => setRemove(null)}>
              {t("Cancel")}
            </Button>
            <Button
              variant="danger"
              disabled={action.isPending}
              onClick={() =>
                action.mutate({
                  url: `/api/v1/system/panel-backups/${remove.run_id}/copies/${remove.destination_id}`,
                  method: "DELETE",
                  successMessage: t("Backup copy deleted"),
                })
              }
            >
              {t("Delete")}
            </Button>
          </div>
        </Dialog>
      ) : null}

      {verifyWithPassphrase ? (
        <Dialog
          open
          onClose={() => {
            if (!action.isPending) {
              setVerifyWithPassphrase(null);
              setCustomPassphrase("");
            }
          }}
          title={t("Verify with passphrase")}
          description={t(
            "Provide the passphrase originally used to encrypt this backup copy. The job's stored passphrase is not modified.",
          )}
        >
          <p className="mb-3 break-all font-mono text-xs text-muted">
            {verifyWithPassphrase.key}
          </p>
          <form
            className="space-y-4"
            onSubmit={(e) => {
              e.preventDefault();
              if (!customPassphrase.trim()) return;
              action.mutate({
                url: `/api/v1/system/panel-backups/${verifyWithPassphrase.run_id}/verify`,
                method: "POST",
                body: {
                  destination_id: verifyWithPassphrase.destination_id,
                  passphrase: customPassphrase,
                },
                successMessage: t("Backup verification started"),
              });
            }}
          >
            <Field label={t("Passphrase")}>
              <TextInput
                type="password"
                autoComplete="off"
                required
                value={customPassphrase}
                onChange={(e) => setCustomPassphrase(e.target.value)}
              />
            </Field>
            <div className="flex justify-end gap-2">
              <Button
                quiet
                type="button"
                disabled={action.isPending}
                onClick={() => {
                  setVerifyWithPassphrase(null);
                  setCustomPassphrase("");
                }}
              >
                {t("Cancel")}
              </Button>
              <Button type="submit" disabled={action.isPending || !customPassphrase.trim()}>
                {t("Verify backup")}
              </Button>
            </div>
          </form>
        </Dialog>
      ) : null}
    </>
  );
}
