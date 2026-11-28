import { useQuery } from "@tanstack/react-query";
import { Link } from "react-router-dom";
import { api } from "../api";
import { BackupJobForm, BackupJobs } from "../components/backups";
import { Badge, Card, Empty } from "../components/ui";
import { formatTime } from "../format";
import type { Schemas } from "../types";
import { useT } from "../i18n";

export function BackupsPage() {
  const t = useT();
  const events = useQuery({
    queryKey: ["events"],
    queryFn: () => api<Schemas["EventView"][]>("/api/v1/events?limit=20"),
    refetchInterval: 10000,
  });
  return (
    <>
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div>
          <h1 className="text-2xl font-semibold">{t("Archive backups")}</h1>
          <p className="mt-1 text-sm text-muted">
            {t(
              "Database dumps and volume, bind, or host-path archives streamed to {link}. Database backups are easiest to create from the database's Backups tab.",
              {
                link: (
                  <Link className="text-accent" to="/storage/s3">
                    {t("S3 destinations")}
                  </Link>
                ),
              },
            )}
          </p>
        </div>
        <Link
          to="/system/backups"
          className="text-xs font-medium text-accent hover:underline"
        >
          {t("Manage panel backups")}
        </Link>
      </div>
      <Card title={t("Jobs")}>
        <BackupJobs />
      </Card>
      <Card title={t("New archive job")}>
        <BackupJobForm target={{}} />
      </Card>
      <Card title={t("Recent events")}>
        <ul className="divide-y divide-line text-sm">
          {(events.data ?? []).map((event) => (
            <li key={event.id} className="flex flex-wrap items-center gap-2 py-2">
              <Badge
                value={
                  event.severity === "critical"
                    ? "failed"
                    : event.severity === "warning"
                      ? "partial"
                      : "ok"
                }
              />
              <span className="font-medium">{event.title}</span>
              <span className="text-muted">{event.message}</span>
              <span className="ml-auto text-xs text-muted">{formatTime(event.created_at)}</span>
            </li>
          ))}
        </ul>
        {events.data?.length === 0 ? <Empty>{t("No events yet.")}</Empty> : null}
      </Card>
    </>
  );
}
