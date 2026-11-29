import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { toast } from "sonner";
import { api } from "../api";
import { useAuth } from "../auth";
import { errorMessage, formatBytes, formatRelative } from "../format";
import { useT } from "../i18n";
import type { Schemas } from "../types";
import { Alert, Badge, Button, Card, DataTable, Empty, Meter, Skeleton, Td, TextInput, Th } from "../components/ui";

type Health = Schemas["SystemHealth"];
type Summary = Schemas["ServerHealthSummary"];

const SEVERITY_TONE: Record<string, string> = { critical: "danger", warning: "warning", info: "neutral" };
const SUPPORT_TONE: Record<string, string> = {
  supported: "success",
  ending_soon: "warning",
  end_of_life: "danger",
  unknown: "outline",
};

function uptime(secs?: number | null): string {
  if (secs == null) return "—";
  const days = Math.floor(secs / 86400);
  const hours = Math.floor((secs % 86400) / 3600);
  return days > 0 ? `${days}d ${hours}h` : `${hours}h ${Math.floor((secs % 3600) / 60)}m`;
}

export function SystemHealthPage() {
  const t = useT();
  const health = useQuery({
    queryKey: ["system-health"],
    queryFn: () => api<Health>("/api/v1/system/health"),
    refetchInterval: 60_000,
  });
  const [open, setOpen] = useState<string | null>(null);
  const data = health.data;
  const count = (severity: string) => data?.findings.filter((f) => f.severity === severity).length ?? 0;
  return (
    <>
      <div>
        <h1 className="text-2xl font-semibold">{t("Health check")}</h1>
        <p className="mt-1 text-sm text-muted">
          {t(
            "Operating system support, pending and security updates, disks and outdated components on every server. Servers are scanned automatically every 12 hours with a read-only probe; scan one now for fresh results.",
          )}
        </p>
      </div>
      {health.error ? <Alert tone="error">{errorMessage(health.error, t("Could not load"))}</Alert> : null}
      <div className="grid grid-cols-2 gap-3 lg:grid-cols-4">
        {[
          { label: t("Critical"), value: count("critical"), tone: count("critical") ? "text-danger" : "text-ink" },
          { label: t("Warnings"), value: count("warning"), tone: count("warning") ? "text-amber" : "text-ink" },
          { label: t("Security updates"), value: data?.servers.reduce((sum, s) => sum + s.security_updates, 0) ?? 0, tone: "text-ink" },
          { label: t("Panel version"), value: data ? (data.latest_version ? `${data.panel_version} → ${data.latest_version}` : data.panel_version) : "—", tone: data?.latest_version ? "text-amber" : "text-ink" },
        ].map((item) => (
          <div key={item.label} className="rounded-card border border-line bg-surface p-4 shadow-card">
            <p className="text-[13px] font-medium text-muted">{item.label}</p>
            {data ? <p className={`mt-2 text-2xl font-semibold tabular-nums ${item.tone}`}>{item.value}</p> : <Skeleton className="mt-2 h-7 w-16" />}
          </div>
        ))}
      </div>
      <Card title={t("Findings")} description={data ? t("Checked {when}", { when: formatRelative(data.checked_at) }) : undefined}>
        {data && data.findings.length === 0 ? (
          <Empty icon="check" title={t("Everything looks good")}>
            {t("No problems were found on the scanned servers.")}
          </Empty>
        ) : (
          <ul className="divide-y divide-line">
            {data?.findings.map((finding, index) => (
              <li key={`${finding.check}-${index}`} className="flex flex-wrap items-start gap-3 py-3">
                <Badge value={finding.severity} tone={SEVERITY_TONE[finding.severity] ?? "neutral"} />
                <div className="min-w-0 flex-1">
                  <p className="font-medium text-ink">{finding.title}</p>
                  <p className="text-sm text-muted">{finding.detail}</p>
                </div>
                {finding.server_name ? <Badge value={finding.server_name} tone="outline" /> : null}
              </li>
            ))}
          </ul>
        )}
      </Card>
      <Card flush title={t("Servers")}>
        {data ? (
          <DataTable
            minWidth={760}
            head={
              <>
                <Th>{t("Server")}</Th>
                <Th>{t("Operating system")}</Th>
                <Th>{t("Updates")}</Th>
                <Th>{t("Fullest disk")}</Th>
                <Th>{t("Scanned")}</Th>
                <Th />
              </>
            }
          >
            {data.servers.map((server) => (
              <ServerRow key={server.server_id} server={server} open={open === server.server_id} onToggle={() => setOpen(open === server.server_id ? null : server.server_id)} />
            ))}
          </DataTable>
        ) : (
          <Skeleton className="m-5 h-24" />
        )}
      </Card>
      {open ? <ServerDetail serverId={open} /> : null}
    </>
  );
}

function ServerRow({ server, open, onToggle }: { server: Summary; open: boolean; onToggle: () => void }) {
  const t = useT();
  return (
    <tr className={open ? "bg-pine-soft/30" : undefined}>
      <Td>
        <span className="font-medium">{server.name}</span>
        <span className="block text-xs text-muted">{server.kind} · {t(server.status)}</span>
      </Td>
      <Td>
        {server.os ?? "—"}
        {server.support_status ? (
          <span className="ml-2">
            <Badge value={server.support_status} tone={SUPPORT_TONE[server.support_status] ?? "outline"} />
          </span>
        ) : null}
      </Td>
      <Td>
        {server.security_updates ? <Badge value={t("{count} security", { count: server.security_updates })} tone="danger" /> : null}{" "}
        <span className="text-sm text-muted">{t("{count} total", { count: server.updates })}</span>
        {server.reboot_required ? <span className="ml-2"><Badge value="reboot required" tone="warning" /></span> : null}
      </Td>
      <Td className="w-40">
        {server.disk_max_percent != null ? (
          <div className="space-y-1">
            <span className="text-sm tabular-nums">{server.disk_max_percent.toFixed(0)}%</span>
            <Meter value={server.disk_max_percent} label={t("Disk usage")} />
          </div>
        ) : "—"}
      </Td>
      <Td className="text-sm text-muted">
        {server.scanned_at ? formatRelative(server.scanned_at) : t("never")}
        {server.error ? <span className="block text-xs text-danger">{server.error}</span> : null}
      </Td>
      <Td className="text-right">
        <Button size="sm" quiet icon={open ? "chevronDown" : "chevronRight"} onClick={onToggle}>
          {t("Details")}
        </Button>
      </Td>
    </tr>
  );
}

function ServerDetail({ serverId }: { serverId: string }) {
  const t = useT();
  const { user } = useAuth();
  const queryClient = useQueryClient();
  const health = useQuery({
    queryKey: ["server-health", serverId],
    queryFn: () => api<Schemas["HostHealthView"]>(`/api/v1/servers/${serverId}/health`),
  });
  const scan = useMutation({
    mutationFn: () => api<Schemas["HostHealthView"]>(`/api/v1/servers/${serverId}/health/scan`, { method: "POST" }),
    onSuccess: async (view) => {
      queryClient.setQueryData(["server-health", serverId], view);
      if (view.error) toast.error(view.error);
      else toast.success(t("Scan finished"));
      await queryClient.invalidateQueries({ queryKey: ["system-health"] });
    },
    onError: (error) => toast.error(errorMessage(error, t("Scan failed"))),
  });
  const report = health.data?.report;
  return (
    <>
      <Card
        title={report ? report.os.pretty_name || report.os.name : t("Server details")}
        description={
          report
            ? t("Kernel {kernel} · up {uptime} · support until {date}", {
                kernel: report.os.kernel,
                uptime: uptime(report.os.uptime_secs),
                date: report.os.support_ends ?? t("unknown"),
              })
            : t("Not scanned yet.")
        }
        actions={
          user?.role === "admin" ? (
            <Button size="sm" icon="refresh" disabled={scan.isPending} onClick={() => scan.mutate()}>
              {scan.isPending ? t("Scanning…") : t("Scan now")}
            </Button>
          ) : null
        }
      >
        {report ? (
          <div className="space-y-4">
            <p className="text-sm text-muted">
              {report.packages.manager
                ? t("{manager}: {count} updates, {security} security", {
                    manager: report.packages.manager,
                    count: report.packages.upgradable,
                    security: report.packages.security,
                  })
                : t("No supported package manager found.")}
              {report.packages.lists_age_days != null ? ` · ${t("package lists {days} days old", { days: report.packages.lists_age_days })}` : ""}
            </p>
            {report.packages.sample.length ? (
              <pre className="max-h-48 overflow-auto rounded-alert border border-line bg-paper p-3 font-mono text-xs text-ink-soft">
                {report.packages.sample.join("\n")}
              </pre>
            ) : null}
          </div>
        ) : health.isLoading ? (
          <Skeleton className="h-16 w-full" />
        ) : null}
      </Card>
      {report ? (
        <Card flush title={t("Filesystems")}>
          <DataTable
            minWidth={720}
            head={
              <>
                <Th>{t("Mount")}</Th>
                <Th>{t("Device")}</Th>
                <Th>{t("Used")}</Th>
                <Th className="text-right">{t("Free")}</Th>
                <Th>{t("Inodes")}</Th>
              </>
            }
          >
            {report.filesystems.map((fs) => (
              <tr key={fs.mount}>
                <Td className="font-mono text-[13px]">
                  {fs.mount} {fs.read_only ? <Badge value="read-only" tone="warning" /> : null}
                </Td>
                <Td className="max-w-56 truncate font-mono text-xs text-muted">
                  {fs.source} · {fs.fstype}
                </Td>
                <Td className="w-52">
                  <span className="text-sm tabular-nums">
                    {fs.used_percent.toFixed(0)}% · {formatBytes(fs.used_bytes)} / {formatBytes(fs.size_bytes)}
                  </span>
                  <Meter value={fs.used_percent} label={t("Disk usage")} />
                </Td>
                <Td className="text-right tabular-nums">{formatBytes(fs.available_bytes)}</Td>
                <Td className="text-sm tabular-nums">{fs.inodes_total ? `${fs.inodes_percent.toFixed(0)}%` : "—"}</Td>
              </tr>
            ))}
          </DataTable>
        </Card>
      ) : null}
      {report?.disks.length ? (
        <Card flush title={t("Disks")} description={t("I/O measured over one second during the scan.")}>
          <DataTable
            head={
              <>
                <Th>{t("Disk")}</Th>
                <Th className="text-right">{t("Size")}</Th>
                <Th className="text-right">{t("Busy")}</Th>
                <Th className="text-right">{t("Read")}</Th>
                <Th className="text-right">{t("Write")}</Th>
              </>
            }
          >
            {report.disks.map((disk) => (
              <tr key={disk.name}>
                <Td>
                  <span className="font-mono">{disk.name}</span>
                  <span className="block text-xs text-muted">{[disk.model, disk.rotational ? "HDD" : "SSD"].filter(Boolean).join(" · ")}</span>
                </Td>
                <Td className="text-right tabular-nums">{formatBytes(disk.size_bytes)}</Td>
                <Td className="text-right tabular-nums">{disk.busy_percent.toFixed(0)}%</Td>
                <Td className="text-right tabular-nums">{formatBytes(disk.read_bytes_per_sec)}/s</Td>
                <Td className="text-right tabular-nums">{formatBytes(disk.write_bytes_per_sec)}/s</Td>
              </tr>
            ))}
          </DataTable>
        </Card>
      ) : null}
      <DiskUsage serverId={serverId} />
    </>
  );
}

function DiskUsage({ serverId }: { serverId: string }) {
  const t = useT();
  const [path, setPath] = useState("/");
  const usage = useMutation({
    mutationFn: (target: string) =>
      api<Schemas["DiskUsageView"]>(`/api/v1/servers/${serverId}/disk-usage?path=${encodeURIComponent(target)}`),
    onError: (error) => toast.error(errorMessage(error, t("Disk analysis failed"))),
  });
  const entries = usage.data?.entries ?? [];
  const total = entries[0]?.size_bytes ?? 0;
  function analyze(target: string) {
    setPath(target);
    usage.mutate(target);
  }
  return (
    <Card
      title={t("Disk analysis")}
      description={t("Largest folders below a path, on the same filesystem. Click a folder to look inside it.")}
    >
      <form
        className="mb-4 flex flex-wrap gap-2"
        onSubmit={(event) => {
          event.preventDefault();
          analyze(path);
        }}
      >
        <TextInput aria-label={t("Path")} value={path} onChange={(event) => setPath(event.target.value)} className="w-64! font-mono" />
        <Button type="submit" disabled={usage.isPending}>
          {usage.isPending ? t("Analyzing…") : t("Analyze")}
        </Button>
        {usage.data && usage.data.path !== "/" ? (
          <Button quiet type="button" onClick={() => analyze(usage.data.path.split("/").slice(0, -1).join("/") || "/")}>
            {t("Up one level")}
          </Button>
        ) : null}
      </form>
      {usage.isPending ? (
        <Skeleton className="h-32 w-full" />
      ) : entries.length ? (
        <ul className="space-y-2">
          {entries.map((entry, index) => (
            <li key={entry.path} className="grid gap-1">
              <div className="flex items-center justify-between gap-3 text-sm">
                {index === 0 ? (
                  <span className="font-mono font-medium">{entry.path} ({t("total")})</span>
                ) : (
                  <button type="button" className="truncate text-left font-mono text-pine hover:underline" onClick={() => analyze(entry.path)}>
                    {entry.path}
                  </button>
                )}
                <span className="shrink-0 tabular-nums text-muted">{formatBytes(entry.size_bytes)}</span>
              </div>
              {index > 0 && total > 0 ? <Meter value={(entry.size_bytes / total) * 100} label={entry.path} /> : null}
            </li>
          ))}
        </ul>
      ) : usage.data ? (
        <Empty>{t("Nothing found at this path.")}</Empty>
      ) : null}
    </Card>
  );
}
