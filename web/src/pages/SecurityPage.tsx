import { useQuery } from "@tanstack/react-query";
import { Link } from "react-router-dom";
import { api } from "../api";
import { Icon, type IconName } from "../components/icons";
import { MetricCell, MetricStrip } from "../components/ops-ui";
import { Card, DataTable, Empty, Td, Th } from "../components/ui";
import { formatTime } from "../format";
import { useT } from "../i18n";
import type { Schemas } from "../types";

export function SecurityPage() {
  const t = useT();
  const overview = useQuery({
    queryKey: ["security-overview"],
    queryFn: () => api<Schemas["SecurityOverview"]>("/api/v1/security/overview"),
  });
  const edge = useQuery({
    queryKey: ["security-edge"],
    queryFn: () => api<Schemas["EdgeStats"]>("/api/v1/security/edge"),
  });
  const rateStats = useQuery({
    queryKey: ["rate-limit-stats"],
    queryFn: () => api<Schemas["RateLimitStat"][]>("/api/v1/security/rate-limits/stats"),
  });

  const data = overview.data;
  const totalBlocked = (rateStats.data ?? []).reduce((sum, item) => sum + item.blocked, 0);
  const httpCount = edge.data?.http_requests ?? data?.http_requests ?? 0;
  const ipCount = edge.data?.ip_requests ?? data?.ip_requests ?? 0;

  const modules: readonly {
    to: string;
    icon: IconName;
    title: string;
    description: string;
  }[] = [
    {
      to: "/security/rate-limits",
      icon: "sliders",
      title: t("Rate limits"),
      description: t("Configure per-host, path, method, burst, and IP/header rate-limiting rules and inspect blocked traffic."),
    },
    {
      to: "/security/cloudflare",
      icon: "globe",
      title: t("Cloudflare"),
      description: t("Manage Cloudflare account zones, tunnel connectors, domain publishing, Access, and SSH."),
    },
    {
      to: "/security/ssl",
      icon: "lock",
      title: t("SSL & TLS"),
      description: t("Monitor Let's Encrypt and uploaded certificates, expiry countdowns, and SSL activity logs."),
    },
    {
      to: "/security/checks",
      icon: "alert",
      title: t("Exposure checks"),
      description: t("Scan routed domains for accidentally exposed paths and review scan history."),
    },
  ];

  return (
    <>
      <div>
        <h1 className="text-2xl font-semibold">{t("Security")}</h1>
        <p className="mt-1 text-sm text-muted">
          {t("Certificates, exposed files, plain HTTP, raw IP access, Cloudflare Zero Trust, and shared rate limits.")}
        </p>
      </div>

      <MetricStrip columns={4}>
        <MetricCell
          to="/security/ssl"
          label={t("Certificates")}
          value={data?.certificates ?? 0}
          loading={overview.isPending}
          tone={(data?.expired ?? 0) > 0 ? "danger" : (data?.expiring ?? 0) > 0 ? "warning" : "pine"}
          caption={
            data
              ? t("{expiring} expiring · {expired} expired", {
                  expiring: data.expiring,
                  expired: data.expired,
                })
              : undefined
          }
        />
        <MetricCell
          to="/security/checks"
          label={t("Open findings")}
          value={data?.open_findings ?? 0}
          loading={overview.isPending}
          tone={(data?.open_findings ?? 0) > 0 ? "danger" : "pine"}
          caption={
            (data?.open_findings ?? 0) === 0
              ? t("No exposed paths detected")
              : t("Review exposure check results")
          }
        />
        <MetricCell
          to="/security/rate-limits"
          label={t("Rate limit rules")}
          value={data?.rate_rules ?? 0}
          loading={overview.isPending}
          tone={totalBlocked > 0 ? "warning" : "default"}
          caption={t("{count} blocked in 24h", { count: totalBlocked })}
        />
        <MetricCell
          label={t("Unencrypted & raw IP")}
          value={httpCount + ipCount}
          loading={overview.isPending && edge.isPending}
          tone={httpCount + ipCount > 0 ? "warning" : "default"}
          caption={t("{http} HTTP · {ip} raw IP", { http: httpCount, ip: ipCount })}
        />
      </MetricStrip>

      <div className="grid gap-4 md:grid-cols-2">
        {modules.map((mod) => (
          <Link
            key={mod.to}
            to={mod.to}
            className="group flex items-start gap-3.5 rounded-card border border-line bg-surface p-4 transition-colors hover:border-line-strong hover:bg-paper"
          >
            <span className="mt-0.5 inline-flex size-9 shrink-0 items-center justify-center rounded-control border border-line bg-paper text-pine">
              <Icon name={mod.icon} size={18} />
            </span>
            <div className="min-w-0 flex-1">
              <div className="flex items-center justify-between gap-2">
                <h2 className="text-sm font-semibold text-ink">{mod.title}</h2>
                <Icon
                  name="arrowRight"
                  size={14}
                  className="text-faint transition-transform group-hover:translate-x-0.5 group-hover:text-ink"
                />
              </div>
              <p className="mt-1 text-xs leading-relaxed text-muted">{mod.description}</p>
            </div>
          </Link>
        ))}
      </div>

      <Card
        title={t("Recent blocks")}
        description={t(
          "These are the requests a rate limit stopped in the last day. A spike here may mean a real visitor is being blocked.",
        )}
        actions={
          <Link to="/security/rate-limits" className="text-xs font-medium text-accent hover:underline">
            {t("Manage rate limits")}
          </Link>
        }
      >
        {(edge.data?.recent_blocks ?? []).length === 0 ? (
          <Empty>{t("No blocked requests yet.")}</Empty>
        ) : (
          <DataTable
            head={
              <>
                <Th>{t("Time")}</Th>
                <Th>{t("Hostname")}</Th>
                <Th>{t("Path")}</Th>
                <Th>{t("Client IP")}</Th>
              </>
            }
          >
            {(edge.data?.recent_blocks ?? []).map((block) => (
              <tr key={`${block.created_at}-${block.ip}-${block.path}`}>
                <Td className="whitespace-nowrap text-xs text-muted">{formatTime(block.created_at)}</Td>
                <Td className="font-mono text-xs">{block.host}</Td>
                <Td className="font-mono text-xs">{block.path}</Td>
                <Td className="font-mono text-xs">{block.ip}</Td>
              </tr>
            ))}
          </DataTable>
        )}
      </Card>
    </>
  );
}
