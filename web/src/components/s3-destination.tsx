import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { Bar, BarChart, CartesianGrid, ResponsiveContainer, Tooltip, XAxis, YAxis } from "recharts";
import { toast } from "sonner";
import { api } from "../api";
import { useAuth } from "../auth";
import { errorMessage, formatBytes, formatRelative, formatTime } from "../format";
import { useT } from "../i18n";
import type { Schemas } from "../types";
import { Icon } from "./icons";
import { AXIS_LINE, TICK, TOOLTIP_STYLES } from "./metrics";
import { VerifyStorageObjectDialog } from "./storage-backup-verify";
import { Badge, Button, DataTable, Empty, Skeleton, Td, Th } from "./ui";

type Stats = Schemas["DestinationStats"];

function Ledger({ items }: { items: { label: string; value: string; tone?: string }[] }) {
  return (
    <dl className="grid grid-cols-2 gap-3 sm:grid-cols-3 lg:grid-cols-6">
      {items.map((item) => (
        <div key={item.label} className="min-w-0 rounded-alert border border-line bg-paper/60 px-3 py-2.5">
          <dt className="truncate text-xs text-muted">{item.label}</dt>
          <dd className={`mt-1 truncate text-lg font-semibold tabular-nums ${item.tone === "danger" ? "text-danger" : item.tone === "warning" ? "text-amber" : "text-ink"}`}>
            {item.value}
          </dd>
        </div>
      ))}
    </dl>
  );
}

/** Statistics, usage and an object browser for one S3 destination. */
export function DestinationDetail({ id }: { id: string }) {
  const t = useT();
  const stats = useQuery({
    queryKey: ["s3-stats", id],
    queryFn: () => api<Stats>(`/api/v1/s3-destinations/${id}/stats`),
  });
  const usage = useMutation({
    mutationFn: () => api<Schemas["BucketUsage"]>(`/api/v1/s3-destinations/${id}/usage`),
    onError: (error) => toast.error(errorMessage(error, t("Could not read the bucket"))),
  });
  const data = stats.data;
  if (!data) {
    return stats.error ? (
      <p className="text-sm text-danger">{errorMessage(stats.error, t("Could not load"))}</p>
    ) : (
      <Skeleton className="h-40 w-full" />
    );
  }
  const ratio = data.success_ratio_30d;
  return (
    <div className="space-y-5">
      <Ledger
        items={[
          { label: t("Stored backups"), value: data.stored_backups.toLocaleString() },
          { label: t("Stored size"), value: formatBytes(data.stored_bytes) },
          {
            label: t("Success (30 days)"),
            value: ratio == null ? "—" : `${(ratio * 100).toFixed(0)}%`,
            tone: ratio != null && ratio < 0.9 ? "danger" : undefined,
          },
          { label: t("Runs (30 days)"), value: `${data.runs_30d} · ${t("{count} failed", { count: data.failed_30d })}`, tone: data.failed_30d ? "warning" : undefined },
          { label: t("Last success"), value: data.last_success_at ? formatRelative(data.last_success_at) : "—" },
          { label: t("Last failure"), value: data.last_failure_at ? formatRelative(data.last_failure_at) : "—", tone: data.last_failure_at ? "warning" : undefined },
        ]}
      />
      {data.last_failure ? <p className="text-[13px] break-words text-danger">{data.last_failure}</p> : null}
      <div>
        <h3 className="mb-2 text-sm font-semibold text-ink">{t("Backup data written per day")}</h3>
        <ResponsiveContainer width="100%" height={160}>
          <BarChart data={data.daily.map((d) => ({ day: d.day.slice(5), bytes: d.bytes, failed: d.failed }))}>
            <CartesianGrid strokeDasharray="3 3" stroke="var(--line)" vertical={false} />
            <XAxis dataKey="day" tick={TICK} axisLine={AXIS_LINE} tickLine={false} minTickGap={16} />
            <YAxis width={64} tick={TICK} axisLine={false} tickLine={false} tickFormatter={(v: number) => formatBytes(v)} />
            <Tooltip {...TOOLTIP_STYLES} formatter={(value, name) => [name === "bytes" ? formatBytes(Number(value)) : value, name === "bytes" ? t("written") : t("failed runs")]} />
            <Bar dataKey="bytes" fill="var(--chart-1)" radius={[3, 3, 0, 0]} />
            <Bar dataKey="failed" fill="var(--chart-4)" radius={[3, 3, 0, 0]} />
          </BarChart>
        </ResponsiveContainer>
      </div>
      <div className="overflow-hidden rounded-alert border border-line">
        {data.jobs.length === 0 ? (
          <Empty>{t("No backup job uses this destination yet.")}</Empty>
        ) : (
          <DataTable
            head={
              <>
                <Th>{t("Job")}</Th>
                <Th>{t("Schedule")}</Th>
                <Th>{t("Last run")}</Th>
              </>
            }
          >
            {data.jobs.map((job) => (
              <tr key={job.id}>
                <Td>
                  <span className="font-medium">{job.name}</span> <span className="text-xs text-muted">{job.target_kind}</span>
                  {job.enabled ? null : <Badge value="paused" tone="outline" />}
                </Td>
                <Td className="font-mono text-xs">{job.schedule_cron || t("manual")}</Td>
                <Td>
                  {job.last_status ? <Badge value={job.last_status} /> : "—"}{" "}
                  <span className="text-xs text-muted">{job.last_run_at ? formatTime(job.last_run_at) : ""}</span>
                </Td>
              </tr>
            ))}
          </DataTable>
        )}
      </div>
      <div className="space-y-2">
        <div className="flex flex-wrap items-center gap-3">
          <Button size="sm" quiet icon="gauge" disabled={usage.isPending} onClick={() => usage.mutate()}>
            {usage.isPending ? t("Counting objects…") : t("Measure bucket usage")}
          </Button>
          {usage.data ? (
            <span className="text-sm text-muted">
              {t("{count} objects · {size}", { count: usage.data.objects.toLocaleString(), size: formatBytes(usage.data.bytes) })}
              {usage.data.truncated ? ` · ${t("partial: the bucket is larger")}` : ""}
            </span>
          ) : null}
        </div>
        {usage.data?.largest.length ? (
          <ul className="grid gap-1 text-xs">
            {usage.data.largest.map((object) => (
              <li key={object.key} className="flex justify-between gap-3 font-mono">
                <span className="truncate">{object.key}</span>
                <span className="shrink-0 text-muted">{formatBytes(object.size_bytes)}</span>
              </li>
            ))}
          </ul>
        ) : null}
      </div>
      <ObjectBrowser id={id} />
    </div>
  );
}

function ObjectBrowser({ id }: { id: string }) {
  const t = useT();
  const { user } = useAuth();
  const queryClient = useQueryClient();
  const [prefix, setPrefix] = useState("");
  const [verifyKey, setVerifyKey] = useState<string | null>(null);
  const listing = useQuery({
    queryKey: ["s3-objects", id, prefix],
    queryFn: () => api<Schemas["BucketListing"]>(`/api/v1/s3-destinations/${id}/objects?prefix=${encodeURIComponent(prefix)}`),
  });
  const remove = useMutation({
    mutationFn: (key: string) => api(`/api/v1/s3-destinations/${id}/objects?key=${encodeURIComponent(key)}`, { method: "DELETE" }),
    onSuccess: async () => {
      toast.success(t("Object deleted"));
      await queryClient.invalidateQueries({ queryKey: ["s3-objects", id] });
    },
    onError: (error) => toast.error(errorMessage(error, t("Could not delete"))),
  });
  const parts = prefix ? prefix.split("/") : [];
  return (
    <div className="overflow-hidden rounded-alert border border-line">
      <div className="flex flex-wrap items-center gap-1 border-b border-line bg-paper/60 px-3 py-2 text-sm">
        <button type="button" className="font-medium text-pine hover:underline" onClick={() => setPrefix("")}>
          {t("Bucket")}
        </button>
        {parts.map((part, index) => (
          <span key={index} className="flex items-center gap-1">
            <span className="text-faint">/</span>
            <button type="button" className="hover:underline" onClick={() => setPrefix(parts.slice(0, index + 1).join("/"))}>
              {part}
            </button>
          </span>
        ))}
      </div>
      {listing.isLoading ? (
        <Skeleton className="m-3 h-20" />
      ) : listing.error ? (
        <p className="p-3 text-sm text-danger">{errorMessage(listing.error, t("Could not read the bucket"))}</p>
      ) : listing.data && listing.data.prefixes.length + listing.data.objects.length === 0 ? (
        <Empty>{t("This folder is empty.")}</Empty>
      ) : (
        <ul className="max-h-96 divide-y divide-line overflow-auto text-sm">
          {listing.data?.prefixes.map((folder) => (
            <li key={folder}>
              <button type="button" className="flex w-full items-center gap-2 px-3 py-2 text-left hover:bg-paper" onClick={() => setPrefix(folder)}>
                <Icon name="folder" size={15} className="text-faint" />
                <span className="font-mono text-[13px]">{folder.split("/").pop()}/</span>
              </button>
            </li>
          ))}
          {listing.data?.objects.map((object) => (
            <li key={object.key} className="flex flex-wrap items-center gap-3 px-3 py-2">
              <span className="min-w-0 flex-1 truncate font-mono text-[13px]">{object.key.split("/").pop()}</span>
              <span className="text-xs text-muted tabular-nums">{formatBytes(object.size_bytes)}</span>
              <span className="text-xs text-muted">{formatTime(object.last_modified)}</span>
              {user?.role === "admin" ? (
                <div className="flex items-center gap-1">
                  <Button
                    size="sm"
                    variant="ghost"
                    onClick={() => setVerifyKey(object.key)}
                  >
                    {t("Verify")}
                  </Button>
                  <Button
                    size="sm"
                    variant="ghost"
                    icon="trash"
                    aria-label={t("Delete")}
                    className="text-danger"
                    disabled={remove.isPending}
                    onClick={() => {
                      if (window.confirm(t("Delete {key} from the bucket? This cannot be undone.", { key: object.key }))) remove.mutate(object.key);
                    }}
                  />
                </div>
              ) : null}
            </li>
          ))}
        </ul>
      )}
      {listing.data?.truncated ? <p className="border-t border-line px-3 py-2 text-xs text-muted">{t("Only the newest 1000 objects are shown.")}</p> : null}
      {verifyKey ? (
        <VerifyStorageObjectDialog
          destinationId={id}
          objectKey={verifyKey}
          onClose={() => setVerifyKey(null)}
        />
      ) : null}
    </div>
  );
}
