import { useMutation, useQuery } from "@tanstack/react-query";
import { Link } from "react-router-dom";
import { toast } from "sonner";
import { api, download } from "../api";
import { Icon } from "../components/icons";
import { Badge, Button, Card } from "../components/ui";
import { UpdatesCard } from "../components/updates";
import { errorMessage, formatDuration, formatTime } from "../format";
import { useT } from "../i18n";
import type { Schemas } from "../types";

export function SystemPage() {
  const t = useT();
  const info = useQuery({
    queryKey: ["system"],
    queryFn: () => api<Schemas["SystemInfo"]>("/api/v1/system"),
  });
  const backupHealth = useQuery({
    queryKey: ["panel-backup-health"],
    queryFn: () => api<Schemas["PanelBackupHealth"]>("/api/v1/system/panel-backups/health"),
    retry: false,
  });

  const exportSettings = useMutation({
    mutationFn: () => download("/api/v1/system/settings-export"),
    onError: (error) => toast.error(errorMessage(error, t("Could not export settings"))),
  });

  return (
    <>
      <div>
        <h1 className="text-2xl font-semibold">{t("System")}</h1>
        <p className="mt-1 text-sm text-muted">
          {t("Panel runtime version, database schema, updates, and configuration export.")}
        </p>
      </div>

      <Card title={t("Version")}>
        {info.data ? (
          <dl className="grid gap-2 text-sm sm:grid-cols-[180px_1fr]">
            <dt className="text-muted">Dymini Panel</dt>
            <dd className="font-mono text-xs sm:text-sm">{info.data.version}</dd>
            <dt className="text-muted">{t("Database schema")}</dt>
            <dd>
              {info.data.schema}
              {info.data.schema === info.data.known_schema
                ? ` (${t("current")})`
                : ` (${t("binary knows {version}", { version: info.data.known_schema })})`}
            </dd>
            <dt className="text-muted">pg_dump</dt>
            <dd>{info.data.pg_dump ?? t("not available — panel backups cannot run")}</dd>
          </dl>
        ) : (
          <p className="text-sm text-muted">{t("Loading…")}</p>
        )}
      </Card>

      <UpdatesCard />

      <Card
        title={t("Panel backups")}
        description={t(
          "Scheduled encrypted panel backups, remote copy verification, readiness checks, and on-demand recovery archives now live in their own workspace.",
        )}
        actions={
          <Link
            to="/system/backups"
            className="inline-flex items-center gap-1.5 text-xs font-medium text-accent hover:underline"
          >
            {t("Open backups")}
            <Icon name="arrowRight" size={13} />
          </Link>
        }
      >
        {backupHealth.data ? (
          <div className="flex flex-wrap items-center gap-3 text-sm">
            {backupHealth.data.warning ? (
              <Badge value="warning" tone="warning" />
            ) : backupHealth.data.configured ? (
              <Badge value="healthy" tone="success" />
            ) : (
              <Badge value="not configured" tone="neutral" />
            )}
            <span className="text-muted">
              {t("Last successful panel backup")}: {formatTime(backupHealth.data.last_success)}
            </span>
            {backupHealth.data.age_seconds != null ? (
              <span className="text-muted">
                · {t("Age")}: {formatDuration(backupHealth.data.age_seconds * 1000)}
              </span>
            ) : null}
            {backupHealth.data.warning ? (
              <span className="text-danger">· {t(backupHealth.data.warning)}</span>
            ) : null}
          </div>
        ) : (
          <p className="text-sm text-muted">
            {t("Manage panel backup schedules, verification, and manual downloads on the Backups sub-page.")}
          </p>
        )}
      </Card>

      <Card title={t("Settings export")}>
        <p className="mb-3 text-sm text-muted">
          {t(
            "The panel configuration as JSON for review or version control. Passwords, tokens, keys, and environment values are left out, so it cannot be used to restore.",
          )}
        </p>
        <Button quiet onClick={() => exportSettings.mutate()} disabled={exportSettings.isPending}>
          {t("Download settings export")}
        </Button>
      </Card>
    </>
  );
}
