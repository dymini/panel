import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { toast } from "sonner";
import { api, ApiError } from "../api";
import { MetricCell, MetricStrip } from "../components/ops-ui";
import { Badge, Button, Card, DataTable, Empty, Td, Th } from "../components/ui";
import { formatTime } from "../format";
import { useT } from "../i18n";
import type { Schemas } from "../types";

export function SecurityChecksPage() {
  const t = useT();
  const queryClient = useQueryClient();

  const findings = useQuery({
    queryKey: ["security-findings"],
    queryFn: () => api<Schemas["SecurityFindingView"][]>("/api/v1/security/findings"),
  });
  const scans = useQuery({
    queryKey: ["security-scans"],
    queryFn: () => api<Schemas["SecurityScanView"][]>("/api/v1/security/scans"),
    refetchInterval: (q) => (q.state.data?.some((s) => s.status === "running") ? 3000 : false),
  });

  const scan = useMutation({
    mutationFn: () => api("/api/v1/security/scans", { method: "POST" }),
    onSuccess: async () => {
      toast.success(t("Security check started"));
      await Promise.all([
        queryClient.invalidateQueries({ queryKey: ["security-scans"] }),
        queryClient.invalidateQueries({ queryKey: ["security-findings"] }),
        queryClient.invalidateQueries({ queryKey: ["security-overview"] }),
      ]);
    },
    onError: (error) =>
      toast.error(error instanceof ApiError ? error.message : t("Could not start the check")),
  });

  const allFindings = findings.data ?? [];
  const allScans = scans.data ?? [];
  const latestScan = allScans[0];
  const highSeverity = allFindings.filter(
    (f) => f.severity === "high" || f.severity === "critical",
  ).length;

  return (
    <>
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div>
          <h1 className="text-2xl font-semibold">{t("Exposure checks")}</h1>
          <p className="mt-1 text-sm text-muted">
            {t(
              "Dymini Panel requests a short list of well-known paths on your domains and reports the ones that answer. The response body is not saved.",
            )}
          </p>
        </div>
        <Button disabled={scan.isPending} onClick={() => scan.mutate()}>
          {scan.isPending ? t("Starting check…") : t("Run check")}
        </Button>
      </div>

      <MetricStrip columns={3}>
        <MetricCell
          label={t("Open findings")}
          value={allFindings.length}
          loading={findings.isPending}
          tone={allFindings.length > 0 ? "danger" : "pine"}
          caption={
            highSeverity > 0
              ? t("{count} high/critical severity", { count: highSeverity })
              : t("No high severity issues")
          }
        />
        <MetricCell
          label={t("Last scan status")}
          value={latestScan ? t(latestScan.status) : "—"}
          loading={scans.isPending}
          tone={
            latestScan?.status === "failed"
              ? "danger"
              : latestScan?.status === "finished" || latestScan?.status === "ok"
                ? "pine"
                : "default"
          }
          caption={latestScan ? formatTime(latestScan.finished_at ?? latestScan.started_at) : t("Never run")}
        />
        <MetricCell
          label={t("Total scans")}
          value={allScans.length}
          loading={scans.isPending}
          caption={t("Recent exposure scans")}
        />
      </MetricStrip>

      <Card title={t("Exposed files")}>
        {findings.isPending ? (
          <p className="text-sm text-muted">{t("Loading…")}</p>
        ) : allFindings.length === 0 ? (
          <Empty>{t("No findings from the latest check.")}</Empty>
        ) : (
          <DataTable
            head={
              <>
                <Th>{t("Severity")}</Th>
                <Th>{t("Hostname")}</Th>
                <Th>{t("Path")}</Th>
                <Th>{t("Summary")}</Th>
                <Th>{t("Detected")}</Th>
              </>
            }
          >
            {allFindings.map((finding) => (
              <tr key={finding.id}>
                <Td>
                  <Badge
                    value={finding.severity}
                    tone={
                      finding.severity === "critical" || finding.severity === "high"
                        ? "danger"
                        : finding.severity === "medium" || finding.severity === "warning"
                          ? "warning"
                          : "neutral"
                    }
                  />
                </Td>
                <Td className="font-mono text-xs">{finding.host}</Td>
                <Td className="font-mono text-xs">{finding.path ?? "—"}</Td>
                <Td className="text-sm">{finding.summary}</Td>
                <Td className="whitespace-nowrap text-xs text-muted">
                  {formatTime(finding.created_at)}
                </Td>
              </tr>
            ))}
          </DataTable>
        )}
      </Card>

      <Card title={t("Scan history")}>
        {scans.isPending ? (
          <p className="text-sm text-muted">{t("Loading…")}</p>
        ) : allScans.length === 0 ? (
          <Empty>{t("No scans have run yet.")}</Empty>
        ) : (
          <DataTable
            head={
              <>
                <Th>{t("Status")}</Th>
                <Th>{t("Started")}</Th>
                <Th>{t("Finished")}</Th>
                <Th>{t("Error")}</Th>
              </>
            }
          >
            {allScans.map((entry) => (
              <tr key={entry.id}>
                <Td>
                  <Badge value={entry.status} />
                </Td>
                <Td className="whitespace-nowrap text-xs text-muted">
                  {formatTime(entry.started_at)}
                </Td>
                <Td className="whitespace-nowrap text-xs text-muted">
                  {entry.finished_at ? formatTime(entry.finished_at) : "—"}
                </Td>
                <Td className="text-xs text-danger">{entry.error ?? "—"}</Td>
              </tr>
            ))}
          </DataTable>
        )}
      </Card>
    </>
  );
}
