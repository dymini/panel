import { useQuery } from "@tanstack/react-query";
import { Link } from "react-router-dom";
import { api } from "../api";
import { MetricCell, MetricStrip } from "../components/ops-ui";
import { Badge, Card, DataTable, Empty, Td, Th } from "../components/ui";
import { formatTime } from "../format";
import { useT } from "../i18n";
import type { Schemas } from "../types";

export function SecuritySslPage() {
  const t = useT();
  const summary = useQuery({
    queryKey: ["security-ssl"],
    queryFn: () => api<Schemas["SslSummary"]>("/api/v1/security/ssl"),
  });
  const events = useQuery({
    queryKey: ["security-ssl-events"],
    queryFn: () => api<Schemas["SslEventView"][]>("/api/v1/security/ssl/events"),
  });

  const certs = summary.data?.certificates ?? [];

  return (
    <>
      <div>
        <h1 className="text-2xl font-semibold">{t("SSL & TLS")}</h1>
        <p className="mt-1 text-sm text-muted">
          {t("How domains are served over HTTPS, certificate expiry tracking, and recent SSL events.")}
        </p>
      </div>

      <MetricStrip columns={4}>
        <MetricCell
          label="Let's Encrypt"
          value={summary.data?.letsencrypt ?? 0}
          loading={summary.isPending}
          tone="pine"
          caption={t("Automatic HTTPS domains")}
        />
        <MetricCell
          to="/network/certificates"
          label={t("Custom certificates")}
          value={summary.data?.custom ?? 0}
          loading={summary.isPending}
          caption={t("Uploaded TLS certificates")}
        />
        <MetricCell
          label={t("No TLS")}
          value={summary.data?.none ?? 0}
          loading={summary.isPending}
          tone={(summary.data?.none ?? 0) > 0 ? "warning" : "default"}
          caption={t("Domains served without HTTPS")}
        />
        <MetricCell
          label={t("Tracked certificates")}
          value={certs.length}
          loading={summary.isPending}
          caption={t("Monitored for expiry")}
        />
      </MetricStrip>

      <Card
        title={t("Certificates")}
        actions={
          <Link to="/network/certificates" className="text-xs font-medium text-accent hover:underline">
            {t("Manage certificates")}
          </Link>
        }
      >
        {summary.isPending ? (
          <p className="text-sm text-muted">{t("Loading…")}</p>
        ) : certs.length === 0 ? (
          <Empty>{t("No uploaded certificates recorded yet.")}</Empty>
        ) : (
          <DataTable
            head={
              <>
                <Th>{t("Name")}</Th>
                <Th>{t("Domains")}</Th>
                <Th>{t("Expires")}</Th>
                <Th>{t("Status")}</Th>
              </>
            }
          >
            {certs.map((cert) => {
                const days = cert.days_left;
                const tone =
                  days == null
                    ? "neutral"
                    : days <= 0
                      ? "danger"
                      : days <= 14
                        ? "warning"
                        : "success";
                const statusLabel =
                  days == null
                    ? t("Unknown")
                    : days <= 0
                      ? t("Expired")
                      : t("{days} days left", { days });
                return (
                  <tr key={cert.id}>
                    <Td className="font-medium text-ink">{cert.name}</Td>
                    <Td className="tabular-nums">{cert.domains}</Td>
                    <Td className="text-xs text-muted">
                      {cert.not_after ? formatTime(cert.not_after) : "—"}
                    </Td>
                    <Td>
                      <Badge value={statusLabel} tone={tone} />
                    </Td>
                  </tr>
                );
              })}
          </DataTable>
        )}
      </Card>

      <Card title={t("SSL events")}>
        {(events.data ?? []).length === 0 ? (
          <Empty>{t("No SSL events recorded yet.")}</Empty>
        ) : (
          <DataTable
            head={
              <>
                <Th>{t("Time")}</Th>
                <Th>{t("Type")}</Th>
                <Th>{t("Hostname")}</Th>
                <Th>{t("Summary")}</Th>
              </>
            }
          >
            {(events.data ?? []).map((event) => (
              <tr key={event.id}>
                <Td className="whitespace-nowrap text-xs text-muted">{formatTime(event.created_at)}</Td>
                <Td className="font-mono text-xs">{event.kind}</Td>
                <Td className="font-mono text-xs">{event.host || "—"}</Td>
                <Td className="text-sm">{event.summary}</Td>
              </tr>
            ))}
          </DataTable>
        )}
      </Card>
    </>
  );
}
