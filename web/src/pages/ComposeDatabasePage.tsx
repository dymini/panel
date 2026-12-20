import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState, type FormEvent } from "react";
import { Link, useNavigate, useParams, useSearchParams } from "react-router-dom";
import { toast } from "sonner";
import { api } from "../api";
import { useAuth } from "../auth";
import {
  composeComponentsKey,
  useComposeComponents,
  type ComposeComponent,
} from "../components/compose-databases";
import { DatabaseConsole, type DatabaseView } from "../components/database-console";
import {
  Alert, Button, Card, DefinitionList, Dialog, Empty, Field, PageHeader, Segmented, Select, Skeleton, TextInput,
} from "../components/ui";
import { errorMessage } from "../format";
import { useT } from "../i18n";
import type { Schemas } from "../types";

const ENGINE_PORTS: Record<string, number> = { postgres: 5432, mysql: 3306, mariadb: 3306, mongo: 27017, redis: 6379 };

export function ComposeDatabasePage() {
  const { id = "" } = useParams();
  const [params, setParams] = useSearchParams();
  const component = params.get("component") ?? "";
  const { user } = useAuth();
  const t = useT();
  const inventory = useComposeComponents(id);
  const stack = useQuery({
    queryKey: ["service", id],
    queryFn: () => api<Schemas["ServiceView"]>(`/api/v1/services/${id}`),
  });
  const selected = inventory.data?.find((item) => item.name === component);
  const database = selected?.database;
  const [editing, setEditing] = useState(false);
  const [disconnecting, setDisconnecting] = useState(false);
  const [extracting, setExtracting] = useState(false);
  const canConfigure = user?.role === "admin";
  const present = selected?.present;
  const views: [DatabaseView, string][] = [
    ["db_health", t("Health")],
    ["db_data", t("Data")],
    ["db_query", t("Console")],
    ["db_insights", t("Insights")],
    ["db_sessions", t("Sessions")],
    ["db_access", t("Agent access")],
  ];
  const view = views.find(([key]) => key === params.get("tab"))?.[0] ?? "db_health";
  const availableViews = database?.engine === "mongo" ? views.filter(([key]) => key === "db_health") : views;
  const stackName = stack.data?.name ?? t("Compose stack");
  return (
    <div className="grid gap-5">
      <Link className="w-fit text-sm font-medium text-pine hover:underline" to={`/services/${id}`}>
        {t("Back to {name}", { name: stackName })}
      </Link>
      <PageHeader
        title={component}
        description={database?.engine === "mongo" ? t("Database connection") : database ? t("Read-only database console") : selected?.image}
        actions={
          database && canConfigure && (
            <>
              {present && (
                <Button variant="secondary" onClick={() => setExtracting(true)}>
                  {t("Extract as a service")}
                </Button>
              )}
              <Button variant="secondary" disabled={present === false} onClick={() => setEditing(true)}>
                {t("Edit connection")}
              </Button>
              <Button variant="secondary" onClick={() => setDisconnecting(true)}>
                {t("Disconnect database")}
              </Button>
            </>
          )
        }
      />
      {inventory.isPending ? (
        <Skeleton className="h-36 w-full" />
      ) : inventory.isError ? (
        <Alert tone="error">{errorMessage(inventory.error, t("Could not load Compose services"))}</Alert>
      ) : !selected ? (
        <Empty title={t("Compose service not found")} />
      ) : selected.detached_service_id ? (
        <Card title={t("Database moved to its own service")}>
          <Link className="text-sm font-medium text-pine hover:underline" to={`/services/${selected.detached_service_id}?tab=${view}`}>
            {t("Open Database")}
          </Link>
        </Card>
      ) : database ? (
        <>
          {present === false && <Alert tone="warning">{t("This service is missing from the Compose file.")}</Alert>}
          {availableViews.length > 1 && <div className="max-w-full overflow-x-auto">
            <Segmented
              label={t("Database")}
              value={view}
              onChange={(value) => setParams((current) => {
                const next = new URLSearchParams(current);
                next.set("tab", value);
                return next;
              })}
              options={availableViews}
            />
          </div>}
          <DatabaseConsole
            key={database.id}
            service={{ id: database.id, spec: { engine: database.engine, database: database.database }, readOnly: true }}
            view={availableViews.length === 1 ? "db_health" : view}
          />
        </>
      ) : canConfigure ? (
        <Card title={t("Connect database")}>
          <ConnectionForm key={component} stackId={id} component={selected} />
        </Card>
      ) : (
        <Empty title={t("An administrator can connect this database")} />
      )}
      {editing && selected && database && (
        <Dialog open onClose={() => setEditing(false)} title={t("Edit connection")}>
          <ConnectionForm stackId={id} component={selected} onSaved={() => setEditing(false)} />
        </Dialog>
      )}
      {disconnecting && selected && database && (
        <DisconnectDialog stackId={id} component={selected} onClose={() => setDisconnecting(false)} />
      )}
      {extracting && selected && database && (
        <ExtractionDialog stackId={id} component={selected} onClose={() => setExtracting(false)} />
      )}
    </div>
  );
}

function ExtractionDialog({
  stackId, component, onClose,
}: {
  stackId: string;
  component: ComposeComponent;
  onClose: () => void;
}) {
  const t = useT();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const path = `${connectionPath(stackId, component.name)}/extraction`;
  const [name, setName] = useState(component.name.toLowerCase().replace(/[^a-z0-9-]+/g, "-").slice(0, 63));
  const [enableHaOverride, setEnableHaOverride] = useState<boolean | null>(null);
  const preview = useQuery({
    queryKey: ["compose-database-extraction", stackId, component.name],
    queryFn: () => api<Schemas["ComposeDatabaseExtraction"]>(path),
    retry: false,
    staleTime: 0,
  });
  const effectiveEnableHa = preview.data?.ha_eligible
    ? (enableHaOverride ?? preview.data.auto_ha_will_enable)
    : false;
  const extraction = useMutation({
    mutationFn: (containerId: string) => api<Schemas["ServiceView"]>(path, {
      method: "POST",
      body: JSON.stringify({
        name,
        expected_container_id: containerId,
        ...(preview.data?.ha_eligible ? { enable_ha: effectiveEnableHa } : {}),
      }),
    }),
    onSuccess: (service) => {
      for (const queryKey of [
        composeComponentsKey(stackId),
        ["service", stackId],
        ["stack", stackId],
        ["services"],
        ["database-inventory"],
        ["db-settings", service.id],
        ["database-ha", service.id],
        ["cluster", "primaries"],
      ]) {
        void queryClient.invalidateQueries({ queryKey });
      }
      toast.success(
        effectiveEnableHa
          ? t("Database converted to a managed service with parallel HA enabled")
          : t("Database moved to its own service"),
      );
      navigate(effectiveEnableHa ? `/services/${service.id}?tab=general` : `/services/${service.id}?tab=db_health`);
    },
  });
  return (
    <Dialog open onClose={() => { if (!extraction.isPending) onClose(); }} title={t("Extract as a service")}>
      <p className="mb-4 text-sm text-muted">
        {t("The existing database keeps running on the same storage and networks. Future stack actions only manage the remaining Compose services.")}
      </p>
      {preview.isPending && <Skeleton className="h-24 w-full" />}
      {preview.error && <Alert tone="error">{errorMessage(preview.error, t("Could not verify the extraction plan"))}</Alert>}
      {preview.data && (
        <form className="grid gap-4" onSubmit={(event) => {
          event.preventDefault();
          if (preview.data) extraction.mutate(preview.data.container_id);
        }}>
          <DefinitionList items={[
            { label: t("Container"), value: preview.data.container_name, mono: true },
            { label: t("Storage"), value: preview.data.storage_name, mono: true },
            { label: t("Networks"), value: preview.data.network_names.join(", ") || "—", mono: true },
            {
              label: t("Parallel HA"),
              value: preview.data.ha_eligible
                ? (preview.data.auto_ha_will_enable
                    ? t("Ready — will enable parallel HA across primary nodes")
                    : t("Ready after conversion"))
                : (preview.data.ha_reason ?? t("Not eligible")),
            },
          ]} />
          <Field label={t("Service name")}>
            <TextInput required value={name} maxLength={63} onChange={(event) => setName(event.target.value)} />
          </Field>
          {preview.data.ha_eligible && (
            <label className="flex items-start gap-2 text-sm">
              <input
                type="checkbox"
                className="mt-1"
                checked={effectiveEnableHa}
                disabled={extraction.isPending}
                onChange={(event) => setEnableHaOverride(event.target.checked)}
              />
              <span>
                {t("Enable parallel HA standby replication on peer primary nodes right after conversion")}
              </span>
            </label>
          )}
          {extraction.error && <Alert tone="error">{errorMessage(extraction.error, t("Could not extract the database"))}</Alert>}
          <div className="flex flex-wrap gap-2">
            <Button type="submit" disabled={preview.isFetching || extraction.isPending}>
              {effectiveEnableHa ? t("Convert to managed HA service") : t("Extract as a service")}
            </Button>
            <Button variant="secondary" type="button" disabled={extraction.isPending} onClick={onClose}>{t("Cancel")}</Button>
          </div>
        </form>
      )}
    </Dialog>
  );
}

function connectionPath(stackId: string, name: string) {
  return `/api/v1/services/${stackId}/stack/databases/${encodeURIComponent(name)}`;
}

function ConnectionForm({
  stackId, component, onSaved,
}: {
  stackId: string;
  component: ComposeComponent;
  onSaved?: () => void;
}) {
  const t = useT();
  const queryClient = useQueryClient();
  const saved = component.database;
  const [engine, setEngine] = useState(saved?.engine ?? component.suggested_engine ?? "postgres");
  const defaultUser = engine === "postgres" ? component.suggested_username ?? "postgres" : engine === "redis" ? "" : "root";
  const defaultDatabase = engine === "postgres" ? component.suggested_database ?? defaultUser : engine === "mongo" ? "admin" : "mysql";
  const [name, setName] = useState(saved?.database ?? "");
  const [username, setUsername] = useState(saved?.username ?? "");
  const [port, setPort] = useState(saved ? String(saved.port) : "");
  const [useRuntimeCredentials, setUseRuntimeCredentials] = useState(!saved);
  const [password, setPassword] = useState("");
  const [clearPassword, setClearPassword] = useState(false);
  const defaultPort = ENGINE_PORTS[engine] ?? 5432;
  const save = useMutation({
    mutationFn: () => {
      const body: Schemas["SaveComposeDatabase"] = {
        engine,
        database: engine !== "redis" ? name || (useRuntimeCredentials ? undefined : defaultDatabase) : undefined,
        username: username || (useRuntimeCredentials ? undefined : defaultUser),
        port: port ? Number(port) : defaultPort,
        password: useRuntimeCredentials ? undefined : clearPassword ? "" : password || undefined,
        use_runtime_credentials: useRuntimeCredentials || undefined,
      };
      return api<Schemas["ComposeDatabaseView"]>(connectionPath(stackId, component.name), {
        method: "PUT",
        body: JSON.stringify(body),
      });
    },
    onSuccess: async (database) => {
      setPassword("");
      setClearPassword(false);
      await Promise.all([
        queryClient.invalidateQueries({ queryKey: composeComponentsKey(stackId) }),
        ...["db-databases", "db-overview", "db-tables", "db-table", "db-rows", "db-insights", "db-sessions", "db-keys", "db-key"]
          .map((key) => queryClient.invalidateQueries({ queryKey: [key, database.id] })),
      ]);
      toast.success(saved ? t("Connection saved") : t("Compose database connected"));
      onSaved?.();
    },
  });
  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    save.mutate();
  }
  return (
    <form className="grid max-w-xl gap-4" onSubmit={submit}>
      <Field label={t("Engine")}>
        <Select
          aria-label={t("Engine")}
          value={engine}
          disabled={Boolean(saved)}
          onChange={(event) => {
            setEngine(event.target.value);
            setUsername("");
            setPort("");
          }}
        >
          <option value="postgres">PostgreSQL</option>
          <option value="mysql">MySQL</option>
          <option value="mariadb">MariaDB</option>
          <option value="mongo">MongoDB</option>
          <option value="redis">Redis</option>
        </Select>
      </Field>
      {engine !== "redis" && (
        <Field label={t("Database")}>
          <TextInput placeholder={useRuntimeCredentials ? t("From container environment") : defaultDatabase} value={name} onChange={(event) => setName(event.target.value)} />
        </Field>
      )}
      <Field label={t("Username")} hint={engine === "redis" && !useRuntimeCredentials ? t("Leave empty for the default Redis user.") : undefined}>
        <TextInput placeholder={useRuntimeCredentials ? t("From container environment") : defaultUser || undefined} value={username} onChange={(event) => setUsername(event.target.value)} />
      </Field>
      <Field label={t("Port inside the container")}>
        <TextInput type="number" min={1} max={65535} placeholder={String(defaultPort)} value={port} onChange={(event) => setPort(event.target.value)} />
      </Field>
      <label className="flex items-center gap-2 text-sm text-ink">
        <input type="checkbox" checked={useRuntimeCredentials} onChange={(event) => setUseRuntimeCredentials(event.target.checked)} />
        {t("Use credentials from the running container")}
      </label>
      {!useRuntimeCredentials && (
        <Field label={t("Password")} hint={saved ? t("Leave empty to keep the saved password.") : undefined}>
          <TextInput type="password" autoComplete="new-password" disabled={clearPassword} value={password} onChange={(event) => setPassword(event.target.value)} />
        </Field>
      )}
      {saved && !useRuntimeCredentials && (
        <label className="flex items-center gap-2 text-sm text-ink">
          <input type="checkbox" checked={clearPassword} onChange={(event) => setClearPassword(event.target.checked)} />
          {t("Clear saved password")}
        </label>
      )}
      {save.error && <Alert tone="error">{errorMessage(save.error, t("Could not connect database"))}</Alert>}
      <div><Button type="submit" disabled={save.isPending}>{saved ? t("Save") : t("Connect database")}</Button></div>
    </form>
  );
}

function DisconnectDialog({
  stackId, component, onClose,
}: {
  stackId: string;
  component: ComposeComponent;
  onClose: () => void;
}) {
  const t = useT();
  const queryClient = useQueryClient();
  const disconnect = useMutation({
    mutationFn: () => api<void>(connectionPath(stackId, component.name), { method: "DELETE" }),
    onSuccess: async () => {
      await queryClient.invalidateQueries({ queryKey: composeComponentsKey(stackId) });
      toast.success(t("Compose database disconnected"));
      onClose();
    },
  });
  return (
    <Dialog open onClose={onClose} title={t("Disconnect database")}>
      <p className="mb-4 text-sm text-muted">
        {t("This removes the panel connection. The Compose database keeps running with its data. Reconnecting starts a new chart history.")}
      </p>
      {disconnect.error && <Alert tone="error">{errorMessage(disconnect.error, t("Could not disconnect database"))}</Alert>}
      <Button variant="danger" disabled={disconnect.isPending} onClick={() => disconnect.mutate()}>
        {t("Disconnect database")}
      </Button>
    </Dialog>
  );
}
