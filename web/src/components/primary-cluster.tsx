import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState, type FormEvent } from "react";
import { Link } from "react-router-dom";
import { toast } from "sonner";
import { api, ApiError } from "../api";
import { formatTime } from "../format";
import { useT } from "../i18n";
import type { Schemas } from "../types";
import { Alert, Badge, Button, Card, CodeBlock, Field, NameInput, Select, TextInput } from "./ui";

type ClusterOverview = Schemas["ClusterOverview"];
type PrimaryNode = Schemas["PrimaryNodeView"];
type CreatedPrimary = Schemas["CreatedPrimaryNode"];
type PrimaryJoinToken = Schemas["PrimaryJoinToken"];
type ServiceReplication = Schemas["ServiceReplicationView"];
type ClusterSettings = Schemas["ClusterSettingsView"];
type DatabaseHa = Schemas["DatabaseHaView"];

const CLUSTER_KEY = ["cluster", "primaries"];

interface JoinDisplay {
  nodeName: string;
  command: string;
  expiresAt: string;
}

export function PrimaryClusterPanel() {
  const t = useT();
  const queryClient = useQueryClient();
  const cluster = useQuery({
    queryKey: CLUSTER_KEY,
    queryFn: () => api<ClusterOverview>("/api/v1/cluster/primaries"),
    refetchInterval: 10000,
  });

  const [name, setName] = useState("");
  const [publicIp, setPublicIp] = useState("");
  const [peerUrl, setPeerUrl] = useState("");
  const [databaseMode, setDatabaseMode] = useState<"bridge" | "direct">("bridge");
  const [databaseUrl, setDatabaseUrl] = useState("");
  const [bridgeUrl, setBridgeUrl] = useState("");
  const [tunnelEnabled, setTunnelEnabled] = useState(true);
  const [tunnelReplicas, setTunnelReplicas] = useState("2");
  const [closePorts, setClosePorts] = useState(true);
  const [joinInfo, setJoinInfo] = useState<JoinDisplay | null>(null);

  const refresh = async () => {
    await queryClient.invalidateQueries({ queryKey: CLUSTER_KEY });
    await queryClient.invalidateQueries({ queryKey: ["servers"] });
    await queryClient.invalidateQueries({ queryKey: ["cloudflare"] });
    await queryClient.invalidateQueries({ queryKey: ["cloudflare", "tunnel-management"] });
  };

  const createPrimary = useMutation({
    mutationFn: () =>
      api<CreatedPrimary>("/api/v1/cluster/primaries", {
        method: "POST",
        body: JSON.stringify({
          name: name.trim(),
          public_ip: publicIp.trim() || undefined,
          peer_url: peerUrl.trim() || undefined,
          database_mode: databaseMode,
          database_url: databaseMode === "direct" && databaseUrl.trim() ? databaseUrl.trim() : undefined,
          bridge_url: databaseMode === "bridge" && bridgeUrl.trim() ? bridgeUrl.trim() : undefined,
          tunnel_enabled: tunnelEnabled,
          tunnel_replicas: Number(tunnelReplicas),
          close_ports: closePorts,
        }),
      }),
    onSuccess: async (created) => {
      setJoinInfo({
        nodeName: created.node.name,
        command: created.join_command,
        expiresAt: created.expires_at,
      });
      setName("");
      setPublicIp("");
      setPeerUrl("");
      setDatabaseUrl("");
      setBridgeUrl("");
      toast.success(t("Primary node created. Run the one-line command on the second server."));
      await refresh();
    },
    onError: (error) =>
      toast.error(error instanceof ApiError ? error.message : t("Could not create primary node")),
  });

  const updatePrimary = useMutation({
    mutationFn: ({
      id,
      patch,
    }: {
      id: string;
      patch: { tunnel_enabled?: boolean; tunnel_replicas?: number };
    }) =>
      api<PrimaryNode>(`/api/v1/cluster/primaries/${id}`, {
        method: "PATCH",
        body: JSON.stringify(patch),
      }),
    onSuccess: async () => {
      toast.success(t("Primary node updated"));
      await refresh();
    },
    onError: (error) =>
      toast.error(error instanceof ApiError ? error.message : t("Could not update primary node")),
  });

  const rotateToken = useMutation({
    mutationFn: (node: PrimaryNode) =>
      api<PrimaryJoinToken>(`/api/v1/cluster/primaries/${node.id}/join-token`, {
        method: "POST",
        body: JSON.stringify({
          database_mode: databaseMode,
          database_url: databaseMode === "direct" && databaseUrl.trim() ? databaseUrl.trim() : undefined,
          bridge_url: databaseMode === "bridge" && bridgeUrl.trim() ? bridgeUrl.trim() : undefined,
          close_ports: closePorts,
        }),
      }),
    onSuccess: (token, node) => {
      setJoinInfo({
        nodeName: node.name,
        command: token.join_command,
        expiresAt: token.expires_at,
      });
      toast.success(t("One-time primary deploy command issued"));
    },
    onError: (error) =>
      toast.error(error instanceof ApiError ? error.message : t("Could not issue primary join token")),
  });

  const removePrimary = useMutation({
    mutationFn: (id: string) => api(`/api/v1/cluster/primaries/${id}`, { method: "DELETE" }),
    onSuccess: async () => {
      toast.success(t("Primary node removed"));
      await refresh();
    },
    onError: (error) =>
      toast.error(error instanceof ApiError ? error.message : t("Could not remove primary node")),
  });

  const updateClusterSettings = useMutation({
    mutationFn: (patch: { auto_database_ha?: boolean; auto_database_ha_failover?: boolean }) =>
      api<ClusterSettings>("/api/v1/cluster/settings", {
        method: "PATCH",
        body: JSON.stringify(patch),
      }),
    onSuccess: async (updated) => {
      toast.success(
        updated.auto_converted_count > 0
          ? t("Cluster database HA settings saved. Converted {count} database(s) to parallel HA.", {
              count: updated.auto_converted_count,
            })
          : t("Cluster database HA settings saved"),
      );
      await refresh();
    },
    onError: (error) =>
      toast.error(
        error instanceof ApiError ? error.message : t("Could not update cluster database HA settings"),
      ),
  });

  const data = cluster.data;

  function onSubmit(event: FormEvent) {
    event.preventDefault();
    createPrimary.mutate();
  }

  return (
    <Card
      title={t("Dual-primary cluster (Shared Cloudflare Tunnel)")}
      description={t(
        "Run multiple primary nodes in parallel using the same Cloudflare Tunnel token so Cloudflare shares traffic and fails over automatically between them. Deploy the second primary node with one command.",
      )}
      actions={
        data ? (
          <Badge
            value={
              data.primaries.filter((n) => n.status === "online").length > 1
                ? "active-active"
                : "single-primary"
            }
            tone={
              data.primaries.filter((n) => n.status === "online").length > 1
                ? "success"
                : "neutral"
            }
          />
        ) : null
      }
    >
      <div className="space-y-5">
        {cluster.isError ? (
          <Alert tone="error">{t("Could not load primary cluster status.")}</Alert>
        ) : null}

        {data && !data.tunnel_id ? (
          <Alert tone="warning" title={t("Cloudflare Tunnel not created yet")}>
            {t(
              "Create a Cloudflare Tunnel in Security -> Cloudflare first to share incoming traffic across both primary nodes with the same tunnel token.",
            )}
          </Alert>
        ) : null}

        {data ? (
          <div className="space-y-3">
            <p className="text-sm text-muted">
              {t("{online} of {total} primary nodes online · {connections} Cloudflare tunnel connections", {
                online: data.primaries.filter((n) => n.status === "online").length,
                total: data.primaries.length,
                connections: data.total_connections ?? 0,
              })}
              {data.primaries.length > 1 ? (
                <Link to="/system" className="ml-2 font-medium text-accent hover:underline">
                  {t("Manage primary updates")}
                </Link>
              ) : null}
            </p>
            <ul className="divide-y divide-line rounded-md border border-line">
              {data.primaries.map((node) => (
                <li key={node.id} className="flex flex-wrap items-center justify-between gap-3 p-3">
                  <div className="min-w-0 space-y-1">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="font-medium">{node.name}</span>
                      <Badge value={node.status} />
                      {node.is_self ? <Badge value={t("This node")} tone="pine" /> : null}
                      {node.is_leader ? <Badge value={t("Leader")} tone="outline" /> : null}
                      {node.cluster_version ? (
                        <span className="font-mono text-xs text-muted">v{node.cluster_version}</span>
                      ) : null}
                    </div>
                    <p className="text-xs text-muted">
                      {[
                        node.hostname,
                        node.public_ip,
                        node.tunnel_enabled
                          ? t("Tunnel: {running}/{wanted} replicas", {
                              running: node.tunnel_replicas_running,
                              wanted: node.tunnel_replicas,
                            })
                          : t("Tunnel paused on this node"),
                        node.last_heartbeat_at
                          ? t("seen {time}", { time: formatTime(node.last_heartbeat_at) })
                          : null,
                      ]
                        .filter(Boolean)
                        .join(" · ")}
                    </p>
                  </div>
                  <div className="flex flex-wrap items-center gap-2">
                    <label className="flex items-center gap-1.5 text-xs text-muted">
                      <input
                        type="checkbox"
                        checked={node.tunnel_enabled}
                        disabled={updatePrimary.isPending}
                        onChange={(event) =>
                          updatePrimary.mutate({
                            id: node.id,
                            patch: { tunnel_enabled: event.target.checked },
                          })
                        }
                      />
                      {t("Share tunnel")}
                    </label>
                    <Select
                      aria-label={t("Tunnel replicas for {node}", { node: node.name })}
                      value={String(node.tunnel_replicas)}
                      disabled={updatePrimary.isPending}
                      onChange={(event) =>
                        updatePrimary.mutate({
                          id: node.id,
                          patch: { tunnel_replicas: Number(event.target.value) },
                        })
                      }
                    >
                      {[0, 1, 2, 3, 4, 5].map((count) => (
                        <option key={count} value={count}>
                          {count}
                        </option>
                      ))}
                    </Select>
                    {node.kind === "primary" ? (
                      <>
                        <Button
                          quiet
                          disabled={rotateToken.isPending}
                          onClick={() => rotateToken.mutate(node)}
                        >
                          {t("Deploy command")}
                        </Button>
                        {!node.is_self ? (
                          <Button
                            quiet
                            disabled={removePrimary.isPending}
                            onClick={() => {
                              if (
                                window.confirm(
                                  t("Remove primary node {name}? Its cluster token will be revoked immediately.", {
                                    name: node.name,
                                  }),
                                )
                              ) {
                                removePrimary.mutate(node.id);
                              }
                            }}
                          >
                            {t("Remove")}
                          </Button>
                        ) : null}
                      </>
                    ) : null}
                  </div>
                </li>
              ))}
            </ul>
          </div>
        ) : null}

        {data ? (
          <div className="space-y-3 border-t border-line pt-4">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <h4 className="text-sm font-medium">{t("Automatic parallel database HA")}</h4>
              <Badge
                value={data.auto_database_ha ? t("Auto-HA on") : t("Auto-HA off")}
                tone={data.auto_database_ha ? "success" : "neutral"}
              />
            </div>
            <p className="text-xs text-muted">
              {t(
                "When a new primary node comes online, eligible PostgreSQL, MySQL, MariaDB, and Redis databases automatically run parallel streaming standbys across primary nodes.",
              )}
            </p>
            <div className="flex flex-wrap items-center gap-5 text-sm">
              <label className="flex items-center gap-2">
                <input
                  type="checkbox"
                  checked={data.auto_database_ha}
                  disabled={updateClusterSettings.isPending}
                  onChange={(event) =>
                    updateClusterSettings.mutate({ auto_database_ha: event.target.checked })
                  }
                />
                {t("Auto-convert databases to parallel HA when a new node joins")}
              </label>
              <label className="flex items-center gap-2">
                <input
                  type="checkbox"
                  checked={data.auto_database_ha_failover}
                  disabled={updateClusterSettings.isPending}
                  onChange={(event) =>
                    updateClusterSettings.mutate({ auto_database_ha_failover: event.target.checked })
                  }
                />
                {t("Auto-promote healthy standby if primary node goes offline")}
              </label>
            </div>
            {data.ha_databases.length > 0 ? (
              <ul className="divide-y divide-line rounded-md border border-line text-sm">
                {data.ha_databases.map((db) => (
                  <li key={db.service_id} className="flex flex-wrap items-center justify-between gap-2 p-2.5">
                    <div className="space-y-0.5">
                      <span className="font-medium">{db.service_name}</span>{" "}
                      <span className="font-mono text-xs text-muted">{db.engine}</span>{" "}
                      <Badge value={db.ha_mode} tone="outline" />
                      <p className="text-xs text-muted">
                        {t("Primary: {primary} · {ready}/{total} nodes ready", {
                          primary: db.primary_server_name ?? "-",
                          ready: db.nodes_ready,
                          total: db.nodes_total,
                        })}
                      </p>
                      {db.ha_transition_state === "rolled_back" && db.ha_last_error ? (
                        <p className="text-xs text-danger">
                          {t("Rolled back to single DB: {reason}", { reason: db.ha_last_error })}
                        </p>
                      ) : null}
                    </div>
                    <Badge
                      value={
                        db.ha_transition_state === "rolled_back"
                          ? t("Rolled back")
                          : db.ha_transition_state === "active" || db.nodes_ready >= 2
                            ? t("HA active")
                            : t("Converting…")
                      }
                      tone={
                        db.ha_transition_state === "rolled_back"
                          ? "danger"
                          : db.ha_transition_state === "active" || db.nodes_ready >= 2
                            ? "success"
                            : "warning"
                      }
                    />
                  </li>
                ))}
              </ul>
            ) : null}
          </div>
        ) : null}

        <form className="space-y-3 border-t border-line pt-4" onSubmit={onSubmit}>
          <h4 className="text-sm font-medium">{t("Add parallel primary node")}</h4>
          <div className="grid gap-3 md:grid-cols-3">
            <Field label={t("Primary node name")}>
              <NameInput
                required
                placeholder="primary-2"
                value={name}
                onChange={(event) => setName(event.target.value)}
              />
            </Field>
            <Field
              label={t("Database connection")}
              hint={
                databaseMode === "bridge"
                  ? t("Zero-config: tunnels PostgreSQL over HTTPS/WSS even with closed ports.")
                  : t("Direct shared PostgreSQL URL for full failover if Primary 1 goes down.")
              }
            >
              <Select
                value={databaseMode}
                onChange={(event) => setDatabaseMode(event.target.value as "bridge" | "direct")}
              >
                <option value="bridge">{t("Built-in tunnel bridge (zero-config)")}</option>
                <option value="direct">{t("Shared PostgreSQL URL (HA failover)")}</option>
              </Select>
            </Field>
            <Field
              label={t("Tunnel replicas on new node")}
              hint={t("Runs cloudflared with the exact same tunnel token to share traffic.")}
            >
              <Select
                value={tunnelReplicas}
                onChange={(event) => setTunnelReplicas(event.target.value)}
              >
                {[1, 2, 3, 4, 5].map((count) => (
                  <option key={count} value={count}>
                    {count}
                  </option>
                ))}
              </Select>
            </Field>
          </div>
          <div className="grid gap-3 md:grid-cols-3">
            <Field label={t("Public IP (optional)")}>
              <TextInput value={publicIp} onChange={(event) => setPublicIp(event.target.value)} />
            </Field>
            <Field
              label={t("Peer origin URL (optional)")}
              hint={t("Private/VPN URL such as http://10.0.0.2:8081 to forward non-replicated apps.")}
            >
              <TextInput
                placeholder="http://10.0.0.2:8081"
                value={peerUrl}
                onChange={(event) => setPeerUrl(event.target.value)}
              />
            </Field>
            {databaseMode === "direct" ? (
              <Field
                label={t("Shared PostgreSQL URL (optional)")}
                hint={t("Leave blank to reuse this panel's current DATABASE_URL.")}
              >
                <TextInput
                  type="password"
                  autoComplete="off"
                  placeholder="postgres://user:pass@db-host:5432/dymini"
                  value={databaseUrl}
                  onChange={(event) => setDatabaseUrl(event.target.value)}
                />
              </Field>
            ) : (
              <Field
                label={t("Direct bridge URL (optional)")}
                hint={t("Optional direct address of Primary 1 to avoid Cloudflare round-robin.")}
              >
                <TextInput
                  placeholder="https://primary1.internal"
                  value={bridgeUrl}
                  onChange={(event) => setBridgeUrl(event.target.value)}
                />
              </Field>
            )}
          </div>
          <div className="flex flex-wrap items-center gap-5 text-sm">
            <label className="flex items-center gap-2">
              <input
                type="checkbox"
                checked={tunnelEnabled}
                onChange={(event) => setTunnelEnabled(event.target.checked)}
              />
              {t("Run shared Cloudflare Tunnel on this primary node")}
            </label>
            <label className="flex items-center gap-2">
              <input
                type="checkbox"
                checked={closePorts}
                onChange={(event) => setClosePorts(event.target.checked)}
              />
              {t("Close public ports (80, 443, 3000) on this node")}
            </label>
          </div>
          <div>
            <Button type="submit" disabled={createPrimary.isPending}>
              {t("Generate 1-command deploy")}
            </Button>
          </div>
        </form>

        {joinInfo ? (
          <div className="space-y-2 rounded-md border border-line bg-sunken/40 p-4">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <p className="text-sm font-medium">
                {t("Run this single command as root on {node}", { node: joinInfo.nodeName })}
              </p>
              <Button quiet onClick={() => setJoinInfo(null)}>
                {t("Done")}
              </Button>
            </div>
            <p className="text-xs text-muted">
              {t("This one-time command transfers the master key, database config, and shared Cloudflare Tunnel token over HTTPS. Expires {time}.", {
                time: formatTime(joinInfo.expiresAt),
              })}
            </p>
            <CodeBlock>{joinInfo.command}</CodeBlock>
          </div>
        ) : null}
      </div>
    </Card>
  );
}

export function ServiceReplicationCard({ serviceId }: { serviceId: string }) {
  const t = useT();
  const queryClient = useQueryClient();
  const replication = useQuery({
    queryKey: ["service-replication", serviceId],
    queryFn: () => api<ServiceReplication>(`/api/v1/services/${serviceId}/replication`),
    refetchInterval: 5000,
  });

  const toggle = useMutation({
    mutationFn: (cluster_replicated: boolean) =>
      api<ServiceReplication>(`/api/v1/services/${serviceId}/replication`, {
        method: "PATCH",
        body: JSON.stringify({ cluster_replicated }),
      }),
    onSuccess: async (updated) => {
      queryClient.setQueryData(["service-replication", serviceId], updated);
      toast.success(
        updated.cluster_replicated
          ? t("Active-active replication enabled across all primary nodes")
          : t("Active-active replication disabled"),
      );
      await queryClient.invalidateQueries({ queryKey: CLUSTER_KEY });
    },
    onError: (error) =>
      toast.error(error instanceof ApiError ? error.message : t("Could not update replication")),
  });

  const data = replication.data;
  if (!data) return null;

  return (
    <Card
      title={t("Active-active primary replication")}
      description={t(
        "Run this application container in parallel on every primary node so shared Cloudflare Tunnel traffic is served locally on both nodes.",
      )}
      actions={
        <Badge
          value={data.cluster_replicated ? "active-active" : "single-node"}
          tone={data.cluster_replicated ? "success" : "neutral"}
        />
      }
    >
      <div className="space-y-3">
        {data.reason ? (
          <p className="text-sm text-muted">{data.reason}</p>
        ) : (
          <label className="flex items-center gap-2 text-sm">
            <input
              type="checkbox"
              checked={data.cluster_replicated}
              disabled={toggle.isPending}
              onChange={(event) => toggle.mutate(event.target.checked)}
            />
            {t("Run this service in parallel on all primary nodes")}
          </label>
        )}
        {data.nodes.length > 0 ? (
          <ul className="divide-y divide-line rounded-md border border-line text-sm">
            {data.nodes.map((node) => (
              <li key={node.server_id} className="flex flex-wrap items-center justify-between gap-2 p-2.5">
                <div>
                  <span className="font-medium">{node.server_name}</span>{" "}
                  <span className="text-xs text-muted">({node.server_status})</span>
                  {node.container_name ? (
                    <p className="font-mono text-xs text-muted">
                      {node.container_name} · {node.image_ref ?? ""}
                    </p>
                  ) : null}
                  {node.last_error ? (
                    <p className="text-xs text-danger">{node.last_error}</p>
                  ) : null}
                </div>
                <Badge value={node.state} />
              </li>
            ))}
          </ul>
        ) : null}
      </div>
    </Card>
  );
}

export function DatabaseHaCard({ serviceId }: { serviceId: string }) {
  const t = useT();
  const queryClient = useQueryClient();
  const ha = useQuery({
    queryKey: ["database-ha", serviceId],
    queryFn: () => api<DatabaseHa>(`/api/v1/services/${serviceId}/database-ha`),
    refetchInterval: 5000,
  });

  const toggle = useMutation({
    mutationFn: (ha_enabled: boolean) =>
      api<DatabaseHa>(`/api/v1/services/${serviceId}/database-ha`, {
        method: "PATCH",
        body: JSON.stringify({ ha_enabled }),
      }),
    onSuccess: async (updated) => {
      queryClient.setQueryData(["database-ha", serviceId], updated);
      toast.success(
        updated.ha_enabled
          ? t("Parallel database HA enabled across primary nodes")
          : t("Parallel database HA disabled"),
      );
      await queryClient.invalidateQueries({ queryKey: CLUSTER_KEY });
    },
    onError: (error) =>
      toast.error(error instanceof ApiError ? error.message : t("Could not update database HA")),
  });

  const promote = useMutation({
    mutationFn: (target_server_id: string) =>
      api<DatabaseHa>(`/api/v1/services/${serviceId}/database-ha/promote`, {
        method: "POST",
        body: JSON.stringify({ target_server_id }),
      }),
    onSuccess: async (updated) => {
      queryClient.setQueryData(["database-ha", serviceId], updated);
      toast.success(t("Standby node promoted to active primary"));
      await queryClient.invalidateQueries({ queryKey: CLUSTER_KEY });
    },
    onError: (error) =>
      toast.error(error instanceof ApiError ? error.message : t("Could not promote standby node")),
  });

  const data = ha.data;
  if (!data) return null;

  return (
    <Card
      title={t("Parallel database HA")}
      description={t(
        "Run streaming standby replicas in parallel on peer primary nodes over the authenticated cluster tunnel. Automatically enabled when a new primary node joins.",
      )}
      actions={
        <Badge
          value={
            data.ha_transition_state === "rolled_back"
              ? t("Rolled back to single DB")
              : data.ha_enabled
                ? data.ha_transition_state === "converting"
                  ? t("Converting to HA…")
                  : data.ha_mode === "auto"
                    ? t("HA (auto)")
                    : t("HA (manual)")
                : t("Standalone")
          }
          tone={
            data.ha_transition_state === "rolled_back"
              ? "danger"
              : data.ha_enabled
                ? data.ha_transition_state === "converting"
                  ? "warning"
                  : "success"
                : "neutral"
          }
        />
      }
    >
      <div className="space-y-3">
        {data.ha_transition_state === "rolled_back" && data.ha_last_error ? (
          <Alert
            tone="warning"
            title={t("HA conversion failed — automatically rolled back to single database")}
          >
            <div className="space-y-2">
              <p>
                {t(
                  "Your primary database stayed online without interruption. Fix the issue below, then retry HA conversion.",
                )}
              </p>
              <p className="font-mono text-xs">{data.ha_last_error}</p>
              {data.ha_rolled_back_at ? (
                <p className="text-xs text-muted">
                  {t("Rolled back at {time}", { time: formatTime(data.ha_rolled_back_at) })}
                </p>
              ) : null}
              {data.eligible ? (
                <div>
                  <Button
                    quiet
                    disabled={toggle.isPending}
                    onClick={() => toggle.mutate(true)}
                  >
                    {t("Retry HA conversion")}
                  </Button>
                </div>
              ) : null}
            </div>
          </Alert>
        ) : null}
        {data.reason ? (
          <p className="text-sm text-muted">{data.reason}</p>
        ) : (
          <label className="flex items-center gap-2 text-sm">
            <input
              type="checkbox"
              checked={data.ha_enabled}
              disabled={toggle.isPending}
              onChange={(event) => toggle.mutate(event.target.checked)}
            />
            {t("Run parallel HA standby replicas on all primary nodes")}
          </label>
        )}
        {data.read_replica_host ? (
          <p className="text-xs text-muted">
            {t("Peer read-replica hostname:")}{" "}
            <span className="font-mono text-ink">{data.read_replica_host}</span>
          </p>
        ) : null}
        {data.nodes.length > 0 ? (
          <ul className="divide-y divide-line rounded-md border border-line text-sm">
            {data.nodes.map((node) => (
              <li key={node.server_id} className="flex flex-wrap items-center justify-between gap-2 p-2.5">
                <div className="space-y-0.5">
                  <div className="flex flex-wrap items-center gap-2">
                    <span className="font-medium">{node.server_name}</span>
                    <Badge value={node.role} tone={node.role === "primary" ? "pine" : "outline"} />
                    <span className="text-xs text-muted">({node.server_status})</span>
                  </div>
                  {node.container_name ? (
                    <p className="font-mono text-xs text-muted">
                      {[
                        node.container_name,
                        node.wal_lsn ? `pos ${node.wal_lsn}` : null,
                        node.role === "standby" && node.replication_lag_seconds != null
                          ? `lag ${node.replication_lag_seconds.toFixed(1)}s`
                          : null,
                      ]
                        .filter(Boolean)
                        .join(" · ")}
                    </p>
                  ) : null}
                  {node.last_error ? (
                    <p className="text-xs text-danger">{node.last_error}</p>
                  ) : null}
                </div>
                <div className="flex items-center gap-2">
                  <Badge value={node.state} />
                  {data.ha_enabled &&
                  node.role === "standby" &&
                  node.server_status === "online" &&
                  node.state === "streaming" ? (
                    <Button
                      quiet
                      disabled={promote.isPending}
                      onClick={() => {
                        if (
                          window.confirm(
                            t("Promote standby on {node} to become the active primary for this database?", {
                              node: node.server_name,
                            }),
                          )
                        ) {
                          promote.mutate(node.server_id);
                        }
                      }}
                    >
                      {t("Promote to primary")}
                    </Button>
                  ) : null}
                </div>
              </li>
            ))}
          </ul>
        ) : null}
      </div>
    </Card>
  );
}
