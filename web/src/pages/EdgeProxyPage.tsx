import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { toast } from "sonner";
import { api } from "../api";
import { useAuth } from "../auth";
import { Badge, Button, Card } from "../components/ui";
import { errorMessage } from "../format";
import { useT } from "../i18n";
import type { Schemas } from "../types";

export function EdgeProxyPage() {
  const t = useT();
  const { user } = useAuth();
  const isAdmin = user?.role === "admin";
  const servers = useQuery({
    queryKey: ["servers"],
    queryFn: () => api<Schemas["ServerView"][]>("/api/v1/servers"),
    enabled: isAdmin,
  });

  return (
    <>
      <div>
        <div className="flex flex-wrap items-center gap-3">
          <h1 className="text-2xl font-semibold">{t("Edge proxy")}</h1>
          <Badge value="Beta" tone="warning" />
        </div>
        <p className="mt-1 text-sm text-muted">
          {t("Choose which proxy handles public traffic on each server.")}
        </p>
      </div>
      {isAdmin ? (
        <>
          {servers.isPending && <p className="text-sm text-muted">{t("Loading…")}</p>}
          {servers.error && <p role="alert" className="text-sm text-danger">{errorMessage(servers.error, t("Could not load servers"))}</p>}
          {servers.data?.length === 0 && <p className="text-sm text-muted">{t("No servers yet")}</p>}
          {servers.data?.map((server) => <ServerProxy key={server.id} server={server} />)}
        </>
      ) : (
        <p className="text-sm text-muted">{t("Only administrators can manage edge proxies.")}</p>
      )}
    </>
  );
}

function ServerProxy({ server }: { server: Schemas["ServerView"] }) {
  const t = useT();
  const client = useQueryClient();
  const key = ["edge-proxy", server.id];
  const path = `/api/v1/servers/${server.id}/edge-proxy`;
  const edge = useQuery({
    queryKey: key,
    queryFn: () => api<Schemas["EdgeProxyView"]>(path),
    refetchInterval: (query) => (query.state.data?.status.switching ? 1000 : false),
    retry: (attempt) =>
      client.getQueryData<Schemas["EdgeProxyView"]>(key)?.status.switching === true && attempt < 3,
  });
  const proxyChange = useMutation({
    mutationFn: (engine: Schemas["EdgeEngine"]) =>
      api<Schemas["EdgeProxyView"]>(path, { method: "PUT", body: JSON.stringify({ engine }) }),
    onSuccess: (result) => {
      client.setQueryData(key, result);
      void client.invalidateQueries({ queryKey: key });
    },
    onError: (error) => toast.error(errorMessage(error, t("Could not start the proxy switch"))),
  });

  const current = edge.data?.status.engine;
  const target = current === "dymini_edge" ? "traefik" : "dymini_edge";
  const canSwitch = edge.data?.available && current != null && !edge.error;
  const busy = edge.data?.status.switching || proxyChange.isPending;
  const report = edge.data?.status.report;

  return (
    <Card
      title={server.name}
      description={server.kind === "local" ? t("Panel server") : t("Remote server")}
      actions={
        <Button
          quiet={target === "traefik"}
          disabled={!canSwitch || busy}
          onClick={() => {
            const confirmation = target === "traefik"
              ? t("Switch this server back to Traefik? Active connections may briefly reconnect.")
              : t("Switch this server to Dymini Edge Beta? Active connections may briefly reconnect.");
            if (window.confirm(confirmation)) proxyChange.mutate(target);
          }}
        >
          {target === "traefik" ? t("Switch back to Traefik") : t("Try Dymini Edge")}
        </Button>
      }
    >
      <div className="flex flex-wrap items-center gap-2 text-sm" aria-live="polite">
        {current === "dymini_edge" && <><Badge value="Dymini Edge" tone="success" /><Badge value="Beta" tone="warning" /></>}
        {current === "traefik" && <Badge value="Traefik" tone="success" />}
        {edge.isPending && <span className="text-muted">{t("Loading…")}</span>}
        {edge.data && current == null && !busy && <Badge value="Proxy unavailable" tone="danger" />}
        {busy && <Badge value="Switching proxy" tone="warning" />}
      </div>
      {edge.data && !edge.data.available && (
        <p className="mt-3 text-sm text-muted">{t("This release has no verified Dymini Edge image.")}</p>
      )}
      {edge.error && !busy && <p role="alert" className="mt-3 text-sm text-danger">{errorMessage(edge.error, t("Could not check the edge proxy"))}</p>}
      {report && (
        <p className={`mt-3 text-sm ${report.phase === "failed" || report.phase === "rolled_back" ? "text-danger" : "text-muted"}`}>
          {t(report.message)}
        </p>
      )}
    </Card>
  );
}
