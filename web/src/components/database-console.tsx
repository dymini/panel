import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useMemo, useState, type ReactNode } from "react";
import { useSearchParams } from "react-router-dom";
import { toast } from "sonner";
import { api, ApiError } from "../api";
import { useAuth } from "../auth";
import { errorMessage, formatBytes, formatRelative } from "../format";
import { msg, useT } from "../i18n";
import type { Schemas } from "../types";
import { formatValue, MetricsGrid, type ChartSpec } from "./metrics";
import {
  Alert,
  Badge,
  Button,
  Card,
  CodeBlock,
  DataTable,
  Dialog,
  Disclosure,
  Empty,
  Field,
  SearchBox,
  Segmented,
  Select,
  Skeleton,
  Td,
  TextArea,
  TextInput,
  Th,
} from "./ui";

type Service = Pick<Schemas["ServiceView"], "id" | "spec"> & {
  status?: string;
  readOnly?: boolean;
  selectedDatabase?: string;
};
type QueryResult = Schemas["QueryResult"];
type Stat = Schemas["DbStat"];
type Finding = Schemas["DbFinding"];

export type DatabaseView = "db_health" | "db_query" | "db_data" | "db_insights" | "db_sessions" | "db_access";

const DRAFT_KEY = (id: string) => `dymini_panel_db_draft_${id}`;
const HISTORY_KEY = (id: string) => `dymini_panel_db_history_${id}`;

function engineOf(service: Service): string {
  return String((service.spec as { engine?: string } | null)?.engine ?? "");
}

function base(service: Service) {
  return `/api/v1/services/${service.id}/db`;
}

function defaultDatabaseOf(service: Service): string | undefined {
  return (service.spec as { database?: string } | null)?.database;
}

function sqlDatabaseKey(service: Service) {
  return service.selectedDatabase ?? defaultDatabaseOf(service);
}

function sqlPath(service: Service, operation: string, params = new URLSearchParams()) {
  if (service.selectedDatabase) params.set("database", service.selectedDatabase);
  const query = params.toString();
  return `${base(service)}/${operation}${query ? `?${query}` : ""}`;
}

function sqlStorageId(service: Service) {
  return service.selectedDatabase ? JSON.stringify([service.id, service.selectedDatabase]) : service.id;
}

function post<T>(path: string, body: unknown) {
  return api<T>(path, { method: "POST", body: JSON.stringify(body) });
}

function useCanWrite() {
  const { user } = useAuth();
  return user?.role === "admin";
}

export function DatabaseConsole({ service, view }: { service: Service; view: DatabaseView }) {
  const t = useT();
  const engine = engineOf(service);
  if (engine === "mongo") {
    return (
      <Card>
        <Empty icon="database" title={t("Console not available for MongoDB")}>
          {t("The database console supports Postgres, MySQL, MariaDB and Redis. Use the terminal for MongoDB.")}
        </Empty>
      </Card>
    );
  }
  if (service.status && service.status !== "running" && view !== "db_access") {
    return (
      <Alert tone="warning" title={t("The database is not running")}>
        {t("Start it from the General section to use the console.")}
      </Alert>
    );
  }
  if (engine === "postgres" && view !== "db_access" && view !== "db_sessions") {
    return <PostgresConsole service={service} view={view} />;
  }
  return <ConsoleView service={service} view={view} />;
}

function PostgresConsole({ service, view }: { service: Service; view: DatabaseView }) {
  const t = useT();
  const [params, setParams] = useSearchParams();
  const selectedDatabase = params.get("database") || undefined;
  const listing = useQuery({
    queryKey: ["db-databases", service.id],
    queryFn: () => api<Schemas["DbDatabaseList"]>(`${base(service)}/databases`),
  });
  const defaultDatabase = defaultDatabaseOf(service) ?? listing.data?.default_database;
  const alternatives = listing.data?.databases.filter(({ name }) => name !== defaultDatabase) ?? [];
  return (
    <div className="grid gap-4">
      <div className="max-w-md">
        <Field label={t("Database")}>
          <Select
            aria-label={t("Database")}
            value={selectedDatabase ?? ""}
            onChange={(event) => {
              const database = event.target.value;
              setParams((current) => {
                const next = new URLSearchParams(current);
                if (database) next.set("database", database);
                else next.delete("database");
                return next;
              }, { replace: true });
            }}
          >
            <option value="">{defaultDatabase ? t("{name} (default)", { name: defaultDatabase }) : t("Default database")}</option>
            {selectedDatabase && !alternatives.some(({ name }) => name === selectedDatabase) && (
              <option value={selectedDatabase}>{selectedDatabase}</option>
            )}
            {alternatives.map(({ name }) => <option key={name} value={name}>{name}</option>)}
          </Select>
        </Field>
        {listing.isError && <p className="mt-1 text-xs text-muted">{errorMessage(listing.error, t("Could not list PostgreSQL databases"))}</p>}
      </div>
      <ConsoleView
        key={JSON.stringify([service.id, selectedDatabase, defaultDatabase])}
        service={{ ...service, selectedDatabase }}
        view={view}
      />
    </div>
  );
}

function ConsoleView({ service, view }: { service: Service; view: DatabaseView }) {
  const engine = engineOf(service);
  switch (view) {
    case "db_health":
      return <Health service={service} />;
    case "db_query":
      return engine === "redis" ? <RedisConsole service={service} /> : <SqlConsole service={service} />;
    case "db_data":
      return engine === "redis" ? <KeyBrowser service={service} /> : <TableBrowser service={service} />;
    case "db_insights":
      return <Insights service={service} />;
    case "db_sessions":
      return <Sessions service={service} />;
    case "db_access":
      return <AccessSettings service={service} />;
  }
}

// ---------------------------------------------------------------- health

function statValue(stat: Stat): string {
  switch (stat.unit) {
    case "bytes":
      return formatBytes(stat.value);
    case "ratio":
      return formatValue(stat.value, "ratio");
    case "percent":
      return formatValue(stat.value, "percent");
    case "seconds":
      return formatSeconds(stat.value);
    default:
      return Math.round(stat.value).toLocaleString();
  }
}

function formatSeconds(value: number): string {
  if (value < 60) return `${Math.round(value)}s`;
  if (value < 3600) return `${Math.floor(value / 60)}m ${Math.round(value % 60)}s`;
  if (value < 86400) return `${Math.floor(value / 3600)}h ${Math.floor((value % 3600) / 60)}m`;
  return `${Math.floor(value / 86400)}d ${Math.floor((value % 86400) / 3600)}h`;
}

const HEADLINE = ["connections", "cache_hit_ratio", "size_bytes", "used_memory", "ops_per_sec", "keys", "uptime_secs"];

const DB_CHARTS: ChartSpec[] = [
  {
    title: msg("Connections"),
    metrics: ["db_connections", "db_active_connections"],
    labels: { db_connections: msg("open"), db_active_connections: msg("active") },
    unit: "count",
  },
  { title: msg("Operations per second"), metrics: ["db_ops_per_sec"], unit: "rate" },
  {
    title: msg("Reads and writes per second"),
    metrics: ["db_reads_per_sec", "db_writes_per_sec"],
    labels: { db_reads_per_sec: msg("reads"), db_writes_per_sec: msg("writes") },
    unit: "rate",
  },
  { title: msg("Cache hit ratio"), metrics: ["db_cache_hit_ratio"], unit: "ratio" },
  { title: msg("Database size"), metrics: ["db_size_bytes"], unit: "bytes" },
  { title: msg("Memory used"), metrics: ["db_memory_bytes"], unit: "bytes" },
  { title: msg("Keys"), metrics: ["db_keys"], unit: "count" },
  {
    title: msg("Longest query and lock waits"),
    metrics: ["db_longest_query_secs", "db_waiting_locks"],
    labels: { db_longest_query_secs: msg("longest query (s)"), db_waiting_locks: msg("waiting locks") },
    unit: "plain",
  },
  { title: msg("Blocked clients"), metrics: ["db_blocked_clients"], unit: "count" },
];

function Health({ service }: { service: Service }) {
  const t = useT();
  const overview = useQuery({
    queryKey: ["db-overview", service.id, sqlDatabaseKey(service)],
    queryFn: () => api<Schemas["DbOverview"]>(sqlPath(service, "overview")),
    refetchInterval: 15_000,
  });
  const data = overview.data;
  const headline = useMemo(
    () => HEADLINE.map((key) => data?.stats.find((stat) => stat.key === key)).filter((s): s is Stat => Boolean(s)),
    [data],
  );
  const charts = useMemo(
    () =>
      DB_CHARTS.map((chart) => ({
        ...chart,
        metrics: chart.metrics.filter((metric) => data?.chart_metrics.includes(metric)),
      })).filter((chart) => chart.metrics.length > 0),
    [data],
  );
  if (overview.error && !data) {
    return (
      <Alert tone="error" title={t("Could not read the database")}>
        {errorMessage(overview.error, t("The panel did not answer."))}
      </Alert>
    );
  }
  return (
    <>
      <div className="grid grid-cols-2 gap-3 sm:grid-cols-3 xl:grid-cols-4">
        {(data ? headline : HEADLINE.slice(0, 4).map(() => null)).map((stat, index) => (
          <div key={stat?.key ?? index} className="min-w-0 rounded-card border border-line bg-surface p-4 shadow-card">
            <p className="truncate text-[13px] font-medium text-muted">{stat ? t(stat.label) : " "}</p>
            {stat ? (
              <p className="mt-2 truncate text-2xl leading-none font-semibold tracking-[-0.02em] text-ink tabular-nums">
                {statValue(stat)}
              </p>
            ) : (
              <Skeleton className="mt-2 h-7 w-20" />
            )}
          </div>
        ))}
      </div>
      {charts.length ? <MetricsGrid charts={charts} target={{ service_id: service.id }} /> : null}
      <Card
        title={t("All numbers")}
        description={
          data
            ? t("{engine} {version}, checked {when}. Counters are totals since the server started.", {
                engine: data.engine,
                version: data.server_version ?? data.version,
                when: formatRelative(data.checked_at),
              })
            : t("Loading…")
        }
      >
        {data ? (
          <dl className="grid gap-x-8 gap-y-3 sm:grid-cols-2 lg:grid-cols-3">
            {data.stats.map((stat) => (
              <div key={stat.key} className="flex min-w-0 items-baseline justify-between gap-3 border-b border-line pb-2">
                <dt className="truncate text-sm text-muted">{t(stat.label)}</dt>
                <dd className="font-mono text-[13px] text-ink tabular-nums">{statValue(stat)}</dd>
              </div>
            ))}
          </dl>
        ) : (
          <Skeleton className="h-32 w-full" />
        )}
      </Card>
    </>
  );
}

// ---------------------------------------------------------------- results

function ResultTable({ result, empty }: { result: QueryResult; empty?: string }) {
  const t = useT();
  if (result.columns.length === 0) {
    return <p className="px-5 py-4 text-sm text-muted sm:px-6">{empty ?? t("No rows.")}</p>;
  }
  return (
    <>
      <div className="max-h-[min(36rem,65dvh)] overflow-auto">
        <table className="w-full text-left text-[13px]">
          <thead className="sticky top-0 z-10 border-y border-line bg-paper">
            <tr>
              {result.columns.map((column, index) => (
                <Th key={`${column}-${index}`}>{column}</Th>
              ))}
            </tr>
          </thead>
          <tbody className="divide-y divide-line">
            {result.rows.map((row, rowIndex) => (
              <tr key={rowIndex} className="hover:bg-paper/60">
                {row.map((value, index) => (
                  <Td key={index} className="max-w-[28rem] py-2 align-top font-mono text-xs">
                    {value === null ? (
                      <span className="text-faint italic">NULL</span>
                    ) : (
                      <span className="block max-h-40 overflow-auto break-words whitespace-pre-wrap">{value}</span>
                    )}
                  </Td>
                ))}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      <p className="border-t border-line px-5 py-2.5 text-xs text-muted sm:px-6">
        {result.truncated
          ? t("{count} rows shown; more rows exist. Narrow the query or raise the row limit.", { count: result.rows.length })
          : t("{count} rows", { count: result.rows.length })}
      </p>
    </>
  );
}

/** Ask before running statements the server flagged as destructive. */
function ConfirmDestructive({
  message,
  pending,
  onConfirm,
  onClose,
}: {
  message: string;
  pending: boolean;
  onConfirm: () => void;
  onClose: () => void;
}) {
  const t = useT();
  return (
    <Dialog open onClose={onClose} title={t("Run a destructive change?")} description={message}>
      <div className="flex justify-end gap-2">
        <Button quiet onClick={onClose}>
          {t("Cancel")}
        </Button>
        <Button variant="danger-solid" disabled={pending} onClick={onConfirm}>
          {t("Run anyway")}
        </Button>
      </div>
    </Dialog>
  );
}

// ------------------------------------------------------------------- SQL

function loadHistory(id: string): string[] {
  try {
    const parsed = JSON.parse(localStorage.getItem(HISTORY_KEY(id)) ?? "[]") as unknown;
    return Array.isArray(parsed) ? parsed.filter((item): item is string => typeof item === "string") : [];
  } catch {
    return [];
  }
}

function remember(id: string, text: string) {
  const next = [text, ...loadHistory(id).filter((item) => item !== text)].slice(0, 20);
  try {
    localStorage.setItem(HISTORY_KEY(id), JSON.stringify(next));
  } catch {
    // History is a convenience; ignore blocked storage.
  }
  return next;
}

type SqlOutcome =
  | { kind: "query"; data: Schemas["DbQueryResponse"] }
  | { kind: "execute"; data: Schemas["DbExecuteResponse"] };

function SqlConsole({ service }: { service: Service }) {
  const t = useT();
  const canWrite = useCanWrite() && !service.readOnly;
  const queryClient = useQueryClient();
  const storageId = sqlStorageId(service);
  const [sql, setSql] = useState(() => sessionStorage.getItem(DRAFT_KEY(storageId)) ?? "SELECT 1;");
  const [history, setHistory] = useState(() => loadHistory(storageId));
  const [outcome, setOutcome] = useState<SqlOutcome | null>(null);
  const [confirm, setConfirm] = useState<string | null>(null);

  useEffect(() => {
    sessionStorage.setItem(DRAFT_KEY(storageId), sql);
  }, [storageId, sql]);

  const read = useMutation({
    mutationFn: (mode: "query" | "explain" | "analyze") =>
      mode === "query"
        ? post<Schemas["DbQueryResponse"]>(sqlPath(service, "query"), { sql })
        : post<Schemas["DbQueryResponse"]>(sqlPath(service, "explain"), { sql, analyze: mode === "analyze" }),
    onSuccess: (data) => {
      setOutcome({ kind: "query", data });
      setHistory(remember(storageId, sql));
    },
    onError: (error) => toast.error(errorMessage(error, t("Query failed"))),
  });

  const write = useMutation({
    mutationFn: (confirmDestructive: boolean) =>
      post<Schemas["DbExecuteResponse"]>(sqlPath(service, "execute"), { sql, confirm_destructive: confirmDestructive }),
    onSuccess: async (data) => {
      setConfirm(null);
      setOutcome({ kind: "execute", data });
      setHistory(remember(storageId, sql));
      toast.success(t("Changes applied"));
      await Promise.all([
        queryClient.invalidateQueries({ queryKey: ["db-tables", service.id] }),
        queryClient.invalidateQueries({ queryKey: ["db-databases", service.id] }),
      ]);
    },
    onError: (error) => {
      if (error instanceof ApiError && error.code === "confirmation_required") {
        setConfirm(error.message);
        return;
      }
      setConfirm(null);
      toast.error(errorMessage(error, t("The change failed")));
    },
  });
  const busy = read.isPending || write.isPending;

  return (
    <>
      <Card
        title={t("SQL console")}
        description={service.readOnly ? undefined : t(
          "Run reads in a read-only session, or apply changes as one transaction when possible. Destructive statements ask for confirmation.",
        )}
      >
        <div className="grid gap-3">
          <TextArea
            aria-label={t("SQL")}
            value={sql}
            spellCheck={false}
            rows={8}
            className="min-h-44 leading-relaxed"
            onChange={(event) => setSql(event.target.value)}
            onKeyDown={(event) => {
              if ((event.metaKey || event.ctrlKey) && event.key === "Enter") {
                event.preventDefault();
                if (!busy && sql.trim()) read.mutate("query");
              }
            }}
          />
          <div className="flex flex-wrap items-center gap-2">
            <Button icon="play" disabled={busy || !sql.trim()} onClick={() => read.mutate("query")}>
              {t("Run read")}
            </Button>
            <Button quiet icon="search" disabled={busy || !sql.trim()} onClick={() => read.mutate("explain")}>
              {t("Explain")}
            </Button>
            <Button quiet icon="gauge" disabled={busy || !sql.trim()} onClick={() => read.mutate("analyze")}>
              {t("Explain analyze")}
            </Button>
            {canWrite ? (
              <Button variant="danger" icon="zap" disabled={busy || !sql.trim()} onClick={() => write.mutate(false)}>
                {t("Apply changes")}
              </Button>
            ) : null}
            <span className="text-xs text-muted">{t("Ctrl/⌘ + Enter runs a read.")}</span>
            {history.length ? (
              <Select
                aria-label={t("Recent statements")}
                className="ml-auto w-64! max-w-full"
                value=""
                onChange={(event) => event.target.value && setSql(event.target.value)}
              >
                <option value="">{t("Recent statements")}</option>
                {history.map((item) => (
                  <option key={item} value={item}>
                    {item.replace(/\s+/g, " ").slice(0, 80)}
                  </option>
                ))}
              </Select>
            ) : null}
          </div>
        </div>
      </Card>
      {confirm ? (
        <ConfirmDestructive message={confirm} pending={write.isPending} onClose={() => setConfirm(null)} onConfirm={() => write.mutate(true)} />
      ) : null}
      {busy ? <Skeleton className="h-40 w-full rounded-card" /> : null}
      {!busy && outcome?.kind === "query" ? (
        <Card
          flush
          title={t("Result")}
          description={t("{ms} ms · {statement}", { ms: outcome.data.elapsed_ms, statement: outcome.data.statement })}
        >
          <ResultTable result={outcome.data.result} />
        </Card>
      ) : null}
      {!busy && outcome?.kind === "execute" ? (
        <Card
          title={t("Applied")}
          description={
            outcome.data.transactional
              ? t("{count} statements in one transaction, {ms} ms.", { count: outcome.data.statements.length, ms: outcome.data.elapsed_ms })
              : t("{count} statements without a transaction, {ms} ms.", { count: outcome.data.statements.length, ms: outcome.data.elapsed_ms })
          }
        >
          <div className="grid gap-3">
            {outcome.data.statements.map((statement) => (
              <div key={statement.index} className="overflow-hidden rounded-alert border border-line">
                <div className="flex flex-wrap items-center gap-2 bg-paper px-3 py-2">
                  <Badge value={statement.kind} tone={statement.kind === "write" ? "warning" : "neutral"} />
                  <code className="min-w-0 flex-1 truncate font-mono text-xs text-ink-soft">{statement.statement}</code>
                  {statement.tag ? <span className="font-mono text-xs text-pine">{statement.tag}</span> : null}
                </div>
                {statement.result ? <ResultTable result={statement.result} /> : null}
              </div>
            ))}
          </div>
        </Card>
      ) : null}
    </>
  );
}

// ----------------------------------------------------------------- Redis

function RedisConsole({ service }: { service: Service }) {
  const t = useT();
  const canWrite = useCanWrite() && !service.readOnly;
  const [command, setCommand] = useState(() => sessionStorage.getItem(DRAFT_KEY(service.id)) ?? "INFO keyspace");
  const [db, setDb] = useState("0");
  const [history, setHistory] = useState(() => loadHistory(service.id));
  const [reply, setReply] = useState<Schemas["DbRedisResponse"] | null>(null);
  const [confirm, setConfirm] = useState<string | null>(null);

  useEffect(() => {
    sessionStorage.setItem(DRAFT_KEY(service.id), command);
  }, [service.id, command]);

  const run = useMutation({
    mutationFn: ({ write, confirmDestructive }: { write: boolean; confirmDestructive?: boolean }) =>
      post<Schemas["DbRedisResponse"]>(`${base(service)}/redis/${write ? "execute" : "query"}`, {
        command,
        db: Number(db),
        confirm_destructive: confirmDestructive ?? false,
      }),
    onSuccess: (data) => {
      setConfirm(null);
      setReply(data);
      setHistory(remember(service.id, command));
    },
    onError: (error) => {
      if (error instanceof ApiError && error.code === "confirmation_required") {
        setConfirm(error.message);
        return;
      }
      toast.error(errorMessage(error, t("Command failed")));
    },
  });

  return (
    <>
      <Card
        title={t("Redis console")}
        description={service.readOnly ? undefined : t("Type a command as in redis-cli. Reads and writes are separate so a read can never change data.")}
      >
        <form
          className="grid gap-3"
          onSubmit={(event) => {
            event.preventDefault();
            if (command.trim()) run.mutate({ write: false });
          }}
        >
          <div className="flex flex-wrap gap-2">
            <TextInput
              aria-label={t("Command")}
              value={command}
              spellCheck={false}
              autoComplete="off"
              className="min-w-64 flex-1 w-auto! font-mono"
              onChange={(event) => setCommand(event.target.value)}
            />
            <Select aria-label={t("Database number")} value={db} className="w-24!" onChange={(event) => setDb(event.target.value)}>
              {Array.from({ length: 16 }, (_, index) => (
                <option key={index} value={String(index)}>
                  db{index}
                </option>
              ))}
            </Select>
          </div>
          <div className="flex flex-wrap items-center gap-2">
            <Button type="submit" icon="play" disabled={run.isPending || !command.trim()}>
              {t("Run read")}
            </Button>
            {canWrite ? (
              <Button type="button" variant="danger" icon="zap" disabled={run.isPending || !command.trim()} onClick={() => run.mutate({ write: true })}>
                {t("Run write")}
              </Button>
            ) : null}
            {history.length ? (
              <Select aria-label={t("Recent commands")} className="ml-auto w-64! max-w-full" value="" onChange={(event) => event.target.value && setCommand(event.target.value)}>
                <option value="">{t("Recent commands")}</option>
                {history.map((item) => (
                  <option key={item} value={item}>
                    {item.slice(0, 80)}
                  </option>
                ))}
              </Select>
            ) : null}
          </div>
        </form>
      </Card>
      {confirm ? (
        <ConfirmDestructive
          message={confirm}
          pending={run.isPending}
          onClose={() => setConfirm(null)}
          onConfirm={() => run.mutate({ write: true, confirmDestructive: true })}
        />
      ) : null}
      {reply ? (
        <Card title={t("Reply")} description={t("{command} · {ms} ms", { command: reply.command, ms: reply.elapsed_ms })}>
          <CodeBlock copy>{typeof reply.reply === "string" ? reply.reply : JSON.stringify(reply.reply, null, 2)}</CodeBlock>
        </Card>
      ) : null}
    </>
  );
}

// ---------------------------------------------------------------- tables

function TableBrowser({ service }: { service: Service }) {
  const t = useT();
  const [search, setSearch] = useState("");
  const [selected, setSelected] = useState<{ schema: string; name: string } | null>(null);
  const tables = useQuery({
    queryKey: ["db-tables", service.id, sqlDatabaseKey(service)],
    queryFn: () => api<Schemas["DbTable"][]>(sqlPath(service, "tables")),
  });
  const shown = (tables.data ?? []).filter((table) =>
    `${table.schema}.${table.name}`.toLowerCase().includes(search.trim().toLowerCase()),
  );
  return (
    <>
      <Card
        flush
        title={t("Tables")}
        description={t("Row counts are estimates from the database's statistics.")}
        actions={<SearchBox value={search} onChange={setSearch} placeholder={t("Filter tables")} label={t("Filter tables")} className="w-56" />}
      >
        {tables.isLoading ? (
          <Skeleton className="m-5 h-24" />
        ) : tables.error ? (
          <div className="p-5">
            <Alert tone="error">{errorMessage(tables.error, t("Could not list tables"))}</Alert>
          </div>
        ) : shown.length === 0 ? (
          <Empty icon="database" title={t("No tables yet")}>
            {t("Create one from the console with CREATE TABLE.")}
          </Empty>
        ) : (
          <DataTable
            head={
              <>
                <Th>{t("Table")}</Th>
                <Th>{t("Kind")}</Th>
                <Th className="text-right">{t("Rows")}</Th>
                <Th className="text-right">{t("Size")}</Th>
                <Th className="text-right">{t("Indexes")}</Th>
              </>
            }
          >
            {shown.map((table) => {
              const active = selected?.schema === table.schema && selected.name === table.name;
              return (
                <tr
                  key={`${table.schema}.${table.name}`}
                  className={`cursor-pointer ${active ? "bg-pine-soft/40" : "hover:bg-paper/60"}`}
                  onClick={() => setSelected({ schema: table.schema, name: table.name })}
                >
                  <Td className="font-mono text-[13px]">
                    <span className="text-faint">{table.schema}.</span>
                    {table.name}
                  </Td>
                  <Td>
                    <Badge value={table.kind} tone="outline" />
                  </Td>
                  <Td className="text-right tabular-nums">{table.rows_estimate?.toLocaleString() ?? "—"}</Td>
                  <Td className="text-right tabular-nums">{formatBytes(table.total_bytes)}</Td>
                  <Td className="text-right tabular-nums">{formatBytes(table.index_bytes)}</Td>
                </tr>
              );
            })}
          </DataTable>
        )}
      </Card>
      {selected ? <TableDetail key={`${selected.schema}.${selected.name}`} service={service} schema={selected.schema} name={selected.name} /> : null}
    </>
  );
}

function TableDetail({ service, schema, name }: { service: Service; schema: string; name: string }) {
  const t = useT();
  const [offset, setOffset] = useState(0);
  const [order, setOrder] = useState<{ column: string; desc: boolean } | null>(null);
  const pageSize = 50;
  const params = new URLSearchParams({ schema, name });
  const detail = useQuery({
    queryKey: ["db-table", service.id, sqlDatabaseKey(service), schema, name],
    queryFn: () => api<Schemas["DbTableDetail"]>(sqlPath(service, "table", params)),
  });
  const rowParams = new URLSearchParams({ schema, name, limit: String(pageSize), offset: String(offset) });
  if (order) {
    rowParams.set("order_by", order.column);
    rowParams.set("order", order.desc ? "desc" : "asc");
  }
  const rows = useQuery({
    queryKey: ["db-rows", service.id, sqlDatabaseKey(service), schema, name, offset, order],
    queryFn: () => api<Schemas["DbQueryResponse"]>(sqlPath(service, "rows", rowParams)),
  });
  return (
    <>
      <Card flush title={t("Columns of {table}", { table: `${schema}.${name}` })}>
        {detail.data ? (
          <DataTable
            head={
              <>
                <Th>{t("Column")}</Th>
                <Th>{t("Type")}</Th>
                <Th>{t("Nullable")}</Th>
                <Th>{t("Default")}</Th>
              </>
            }
          >
            {detail.data.columns.map((column) => (
              <tr key={column.name}>
                <Td className="font-mono text-[13px]">{column.name}</Td>
                <Td className="font-mono text-xs text-ink-soft">{column.data_type}</Td>
                <Td>{column.nullable ? t("yes") : t("no")}</Td>
                <Td className="max-w-64 truncate font-mono text-xs text-muted">{column.default_value ?? "—"}</Td>
              </tr>
            ))}
          </DataTable>
        ) : detail.error ? (
          <div className="p-5">
            <Alert tone="error">{errorMessage(detail.error, t("Could not describe the table"))}</Alert>
          </div>
        ) : (
          <Skeleton className="m-5 h-24" />
        )}
      </Card>
      {detail.data?.indexes.length ? (
        <Card flush title={t("Indexes")}>
          <DataTable
            head={
              <>
                <Th>{t("Index")}</Th>
                <Th>{t("Definition")}</Th>
                <Th className="text-right">{t("Size")}</Th>
                <Th className="text-right">{t("Scans")}</Th>
              </>
            }
          >
            {detail.data.indexes.map((index) => (
              <tr key={index.name}>
                <Td className="font-mono text-[13px]">
                  {index.name} {index.is_primary ? <Badge value="primary" tone="success" dot={false} /> : index.is_unique ? <Badge value="unique" tone="outline" /> : null}
                  {!index.is_valid ? <Badge value="invalid" tone="danger" /> : null}
                </Td>
                <Td className="max-w-md font-mono text-xs break-words text-ink-soft">{index.definition}</Td>
                <Td className="text-right tabular-nums">{index.size_bytes != null ? formatBytes(index.size_bytes) : "—"}</Td>
                <Td className="text-right tabular-nums">{index.scans?.toLocaleString() ?? "—"}</Td>
              </tr>
            ))}
          </DataTable>
        </Card>
      ) : null}
      <Card
        flush
        title={t("Rows")}
        actions={
          <div className="flex flex-wrap items-center gap-2">
            {detail.data ? (
              <Select
                aria-label={t("Sort by")}
                value={order ? `${order.column}:${order.desc ? "desc" : "asc"}` : ""}
                onChange={(event) => {
                  const [column, direction] = event.target.value.split(":");
                  setOffset(0);
                  setOrder(column ? { column, desc: direction === "desc" } : null);
                }}
                className="h-8! w-48!"
              >
                <option value="">{t("Unsorted")}</option>
                {detail.data.columns.flatMap((column) => [
                  <option key={`${column.name}:asc`} value={`${column.name}:asc`}>
                    {column.name} ↑
                  </option>,
                  <option key={`${column.name}:desc`} value={`${column.name}:desc`}>
                    {column.name} ↓
                  </option>,
                ])}
              </Select>
            ) : null}
            <Button quiet size="sm" disabled={offset === 0} onClick={() => setOffset(Math.max(0, offset - pageSize))}>
              {t("Previous")}
            </Button>
            <Button quiet size="sm" disabled={!rows.data?.result.truncated} onClick={() => setOffset(offset + pageSize)}>
              {t("Next")}
            </Button>
          </div>
        }
      >
        {rows.data ? (
          <ResultTable result={rows.data.result} />
        ) : rows.error ? (
          <div className="p-5">
            <Alert tone="error">{errorMessage(rows.error, t("Could not read rows"))}</Alert>
          </div>
        ) : (
          <Skeleton className="m-5 h-32" />
        )}
      </Card>
    </>
  );
}

// ------------------------------------------------------------------ keys

const KEY_TYPES = ["", "string", "hash", "list", "set", "zset", "stream"] as const;

function formatTtl(ms: number): string {
  if (ms < 0) return "—";
  return formatSeconds(ms / 1000);
}

function KeyBrowser({ service }: { service: Service }) {
  const t = useT();
  const [pattern, setPattern] = useState("*");
  const [type, setType] = useState<string>("");
  const [db, setDb] = useState("0");
  const [keys, setKeys] = useState<Schemas["DbKey"][]>([]);
  const [cursor, setCursor] = useState<string | null>(null);
  const [selected, setSelected] = useState<string | null>(null);

  const scan = useMutation({
    mutationFn: (from: string) => {
      const params = new URLSearchParams({ pattern: pattern || "*", cursor: from, count: "500", db });
      if (type) params.set("type", type);
      return api<Schemas["DbKeyPage"]>(`${base(service)}/keys?${params.toString()}`);
    },
    onSuccess: (page, from) => {
      setKeys((previous) => (from === "0" ? page.keys : [...previous, ...page.keys]));
      setCursor(page.cursor === "0" ? null : page.cursor);
    },
    onError: (error) => toast.error(errorMessage(error, t("Could not scan keys"))),
  });
  const { mutate: startScan } = scan;
  useEffect(() => {
    startScan("0");
  }, [startScan, db]);

  return (
    <>
      <Card
        flush
        title={t("Keys")}
        description={t("Scanned with SCAN, so large databases are read in steps without blocking Redis.")}
        actions={
          <form
            className="flex flex-wrap items-center gap-2"
            onSubmit={(event) => {
              event.preventDefault();
              setSelected(null);
              scan.mutate("0");
            }}
          >
            <TextInput aria-label={t("Pattern")} value={pattern} onChange={(event) => setPattern(event.target.value)} className="h-8! w-44! font-mono" />
            <Select aria-label={t("Type")} value={type} onChange={(event) => setType(event.target.value)} className="h-8! w-32!">
              {KEY_TYPES.map((value) => (
                <option key={value} value={value}>
                  {value || t("All types")}
                </option>
              ))}
            </Select>
            <Select aria-label={t("Database number")} value={db} onChange={(event) => setDb(event.target.value)} className="h-8! w-24!">
              {Array.from({ length: 16 }, (_, index) => (
                <option key={index} value={String(index)}>
                  db{index}
                </option>
              ))}
            </Select>
            <Button type="submit" size="sm" icon="search" disabled={scan.isPending}>
              {t("Scan")}
            </Button>
          </form>
        }
      >
        {keys.length === 0 ? (
          scan.isPending ? (
            <Skeleton className="m-5 h-24" />
          ) : (
            <Empty icon="database" title={t("No keys match")}>
              {t("Try another pattern, type or database number.")}
            </Empty>
          )
        ) : (
          <DataTable
            head={
              <>
                <Th>{t("Key")}</Th>
                <Th>{t("Type")}</Th>
                <Th className="text-right">{t("TTL")}</Th>
                <Th className="text-right">{t("Memory")}</Th>
              </>
            }
          >
            {keys.map((key) => (
              <tr key={key.key} className={`cursor-pointer ${selected === key.key ? "bg-pine-soft/40" : "hover:bg-paper/60"}`} onClick={() => setSelected(key.key)}>
                <Td className="max-w-md truncate font-mono text-[13px]">{key.key}</Td>
                <Td>
                  <Badge value={key.type} tone="outline" />
                </Td>
                <Td className="text-right tabular-nums">{formatTtl(key.ttl_ms)}</Td>
                <Td className="text-right tabular-nums">{formatBytes(key.memory_bytes)}</Td>
              </tr>
            ))}
          </DataTable>
        )}
        {cursor ? (
          <div className="border-t border-line px-5 py-3 sm:px-6">
            <Button quiet size="sm" disabled={scan.isPending} onClick={() => scan.mutate(cursor)}>
              {t("Scan further")}
            </Button>
          </div>
        ) : null}
      </Card>
      {selected ? <KeyDetail key={`${db}:${selected}`} service={service} name={selected} db={db} /> : null}
    </>
  );
}

function KeyValue({ detail }: { detail: Schemas["DbKeyDetail"] }) {
  const t = useT();
  const value = detail.value as unknown;
  if (typeof value === "string") {
    return <CodeBlock copy>{value}</CodeBlock>;
  }
  if (!Array.isArray(value)) {
    return <Empty>{t("This type cannot be shown.")}</Empty>;
  }
  if (detail.type === "hash" || detail.type === "zset") {
    return (
      <div className="overflow-hidden rounded-alert border border-line">
        <DataTable head={<><Th>{detail.type === "hash" ? t("Field") : t("Member")}</Th><Th>{detail.type === "hash" ? t("Value") : t("Score")}</Th></>}>
          {(value as [string, string][]).map(([field, item], index) => (
            <tr key={index}>
              <Td className="font-mono text-xs">{field}</Td>
              <Td className="font-mono text-xs break-all">{item}</Td>
            </tr>
          ))}
        </DataTable>
      </div>
    );
  }
  return <CodeBlock copy>{JSON.stringify(value, null, 2)}</CodeBlock>;
}

function KeyDetail({ service, name, db }: { service: Service; name: string; db: string }) {
  const t = useT();
  const params = new URLSearchParams({ key: name, db, limit: "200" });
  const detail = useQuery({
    queryKey: ["db-key", service.id, db, name],
    queryFn: () => api<Schemas["DbKeyDetail"]>(`${base(service)}/key?${params.toString()}`),
  });
  return (
    <Card
      title={<span className="font-mono">{name}</span>}
      description={
        detail.data
          ? t("{type} · {length} items · TTL {ttl} · {memory}", {
              type: detail.data.type,
              length: detail.data.length ?? "—",
              ttl: formatTtl(detail.data.ttl_ms),
              memory: formatBytes(detail.data.memory_bytes),
            })
          : undefined
      }
    >
      {detail.data ? (
        <div className="grid gap-2">
          <KeyValue detail={detail.data} />
          {detail.data.truncated ? <p className="text-xs text-muted">{t("Only the first part is shown.")}</p> : null}
        </div>
      ) : detail.error ? (
        <Alert tone="error">{errorMessage(detail.error, t("Could not read the key"))}</Alert>
      ) : (
        <Skeleton className="h-20 w-full" />
      )}
    </Card>
  );
}

// -------------------------------------------------------------- insights

const SEVERITY_TONE: Record<string, string> = { critical: "danger", warning: "warning", info: "neutral" };

function Insights({ service }: { service: Service }) {
  const t = useT();
  const [, setParams] = useSearchParams();
  const insights = useQuery({
    queryKey: ["db-insights", service.id, sqlDatabaseKey(service)],
    queryFn: () => api<Schemas["DbInsights"]>(sqlPath(service, "insights")),
    refetchInterval: 60_000,
  });
  const data = insights.data;
  const counts = useMemo(() => {
    const out: Record<string, number> = { critical: 0, warning: 0, info: 0 };
    for (const finding of data?.findings ?? []) out[finding.severity] = (out[finding.severity] ?? 0) + 1;
    return out;
  }, [data]);

  function openInConsole(text: string) {
    sessionStorage.setItem(DRAFT_KEY(sqlStorageId(service)), text);
    setParams((current) => {
      const next = new URLSearchParams(current);
      next.set("tab", "db_query");
      return next;
    }, { replace: true });
  }

  return (
    <>
      <Card
        title={t("Insights")}
        description={
          data
            ? t("Checked {when}. Suggestions are not run automatically: review them, then open them in the console.", { when: formatRelative(data.checked_at) })
            : t("Checking the database…")
        }
        actions={
          <Button quiet size="sm" icon="refresh" disabled={insights.isFetching} onClick={() => insights.refetch()}>
            {t("Check again")}
          </Button>
        }
      >
        {data ? (
          <div className="flex flex-wrap gap-2">
            <Badge value={t("{count} critical", { count: counts.critical ?? 0 })} tone={counts.critical ? "danger" : "outline"} />
            <Badge value={t("{count} warnings", { count: counts.warning ?? 0 })} tone={counts.warning ? "warning" : "outline"} />
            <Badge value={t("{count} notes", { count: counts.info ?? 0 })} tone="outline" />
          </div>
        ) : insights.error ? (
          <Alert tone="error">{errorMessage(insights.error, t("Could not check the database"))}</Alert>
        ) : (
          <Skeleton className="h-6 w-64" />
        )}
      </Card>
      {data && data.findings.length === 0 ? (
        <Card>
          <Empty icon="check" title={t("Nothing to fix")}>
            {t("No problems were found. Checks run again every minute while this page is open.")}
          </Empty>
        </Card>
      ) : null}
      {data?.findings.map((finding, index) => (
        <FindingCard key={`${finding.check}-${index}`} finding={finding} onOpen={openInConsole} />
      ))}
      {data?.slow_queries && data.slow_queries.rows.length ? (
        <Card flush title={t("Slowest statements")} description={t("Totals since statistics were last reset.")}>
          <ResultTable result={data.slow_queries} />
        </Card>
      ) : null}
      {data?.skipped.length ? (
        <Disclosure title={t("Checks that could not run ({count})", { count: data.skipped.length })}>
          <ul className="grid gap-1 text-[13px] text-muted">
            {data.skipped.map((item) => (
              <li key={item} className="font-mono text-xs">
                {item}
              </li>
            ))}
          </ul>
        </Disclosure>
      ) : null}
    </>
  );
}

function FindingCard({ finding, onOpen }: { finding: Finding; onOpen: (text: string) => void }) {
  const t = useT();
  return (
    <Card
      title={
        <span className="flex flex-wrap items-center gap-2">
          <Badge value={finding.severity} tone={SEVERITY_TONE[finding.severity] ?? "neutral"} />
          <span>{finding.title}</span>
        </span>
      }
      description={finding.detail}
    >
      <div className="grid gap-3">
        <p className="flex flex-wrap gap-x-4 gap-y-1 text-xs text-muted">
          <span>{t("Category: {category}", { category: t(finding.category) })}</span>
          {finding.object ? <span className="font-mono">{finding.object}</span> : null}
        </p>
        {finding.suggestion ? (
          <>
            <CodeBlock copy>{finding.suggestion}</CodeBlock>
            <div>
              <Button quiet size="sm" icon="terminal" onClick={() => onOpen(finding.suggestion ?? "")}>
                {t("Open in console")}
              </Button>
            </div>
          </>
        ) : null}
      </div>
    </Card>
  );
}

// -------------------------------------------------------------- sessions

function Sessions({ service }: { service: Service }) {
  const t = useT();
  const canWrite = useCanWrite() && !service.readOnly;
  const queryClient = useQueryClient();
  const sessions = useQuery({
    queryKey: ["db-sessions", service.id],
    queryFn: () => api<Schemas["DbSession"][]>(`${base(service)}/activity`),
    refetchInterval: 5_000,
  });
  const cancel = useMutation({
    mutationFn: ({ id, terminate }: { id: string; terminate: boolean }) =>
      post<Schemas["DbCancelResult"]>(`${base(service)}/activity/${encodeURIComponent(id)}/cancel`, { terminate }),
    onSuccess: async (result) => {
      if (result.ok) toast.success(result.terminated ? t("Session closed") : t("Statement cancelled"));
      else toast.message(t("The session had already finished."));
      await queryClient.invalidateQueries({ queryKey: ["db-sessions", service.id] });
    },
    onError: (error) => toast.error(errorMessage(error, t("Could not cancel"))),
  });
  return (
    <Card flush title={t("Sessions")} description={t("Connected clients, refreshed every 5 seconds.")}>
      {sessions.data ? (
        sessions.data.length === 0 ? (
          <Empty>{t("No other sessions are connected.")}</Empty>
        ) : (
          <DataTable
            minWidth={760}
            head={
              <>
                <Th>{t("Session")}</Th>
                <Th>{t("State")}</Th>
                <Th className="text-right">{t("Duration")}</Th>
                <Th>{t("Query")}</Th>
                {canWrite ? <Th /> : null}
              </>
            }
          >
            {sessions.data.map((session) => (
              <tr key={session.id}>
                <Td className="text-[13px]">
                  <span className="font-mono">{session.id}</span>
                  <span className="block text-xs text-muted">
                    {[session.user_name, session.database, session.client].filter(Boolean).join(" · ")}
                  </span>
                </Td>
                <Td>
                  {session.state ? <Badge value={session.state} tone={session.state === "active" ? "success" : "outline"} /> : "—"}
                  {session.blocked_by ? <span className="mt-1 block text-xs text-danger">{t("blocked by {pids}", { pids: session.blocked_by })}</span> : null}
                  {session.waiting_on ? <span className="mt-1 block text-xs text-muted">{session.waiting_on}</span> : null}
                </Td>
                <Td className="text-right tabular-nums">{session.duration_secs != null ? formatSeconds(session.duration_secs) : "—"}</Td>
                <Td className="max-w-md">
                  <code className="line-clamp-3 font-mono text-xs break-words text-ink-soft">{session.query ?? "—"}</code>
                </Td>
                {canWrite ? (
                  <Td className="text-right whitespace-nowrap">
                    <Button quiet size="sm" disabled={cancel.isPending} onClick={() => cancel.mutate({ id: session.id, terminate: false })}>
                      {t("Cancel")}
                    </Button>{" "}
                    <Button variant="danger" size="sm" disabled={cancel.isPending} onClick={() => cancel.mutate({ id: session.id, terminate: true })}>
                      {t("Close")}
                    </Button>
                  </Td>
                ) : null}
              </tr>
            ))}
          </DataTable>
        )
      ) : sessions.error ? (
        <div className="p-5">
          <Alert tone="error">{errorMessage(sessions.error, t("Could not list sessions"))}</Alert>
        </div>
      ) : (
        <Skeleton className="m-5 h-24" />
      )}
    </Card>
  );
}

// ---------------------------------------------------------------- access

const ACCESS_LEVELS = [
  ["off", msg("Off")],
  ["read", msg("Read")],
  ["read_write", msg("Read and write")],
] as const;

const ACCESS_HELP: Record<string, string> = {
  off: msg("Agents and the iOS app see health numbers only. Tables, rows, queries, keys and sessions are refused."),
  read: msg("Agents and the iOS app can browse, run read-only queries and read insights. Changes are refused."),
  read_write: msg("Agents and the iOS app can also change data and schema, run maintenance and cancel sessions. Destructive statements still need confirmation."),
};

function AccessSettings({ service }: { service: Service }) {
  const t = useT();
  const canWrite = useCanWrite();
  const queryClient = useQueryClient();
  const settings = useQuery({
    queryKey: ["db-settings", service.id],
    queryFn: () => api<Schemas["DbConsoleSettings"]>(`${base(service)}/settings`),
  });
  const [access, setAccess] = useState<string | null>(null);
  const [maxRows, setMaxRows] = useState<string | null>(null);
  const [timeout, setTimeoutValue] = useState<string | null>(null);
  const current = settings.data;
  const save = useMutation({
    mutationFn: () =>
      api<Schemas["DbConsoleSettings"]>(`${base(service)}/settings`, {
        method: "PUT",
        body: JSON.stringify({
          agent_access: access ?? current?.agent_access,
          max_rows: Number(maxRows ?? current?.max_rows),
          timeout_secs: Number(timeout ?? current?.timeout_secs),
        }),
      }),
    onSuccess: async (data) => {
      toast.success(t("Database console settings saved"));
      queryClient.setQueryData(["db-settings", service.id], data);
      setAccess(null);
      setMaxRows(null);
      setTimeoutValue(null);
    },
    onError: (error) => toast.error(errorMessage(error, t("Could not save"))),
  });
  if (!current) {
    return settings.error ? <Alert tone="error">{errorMessage(settings.error, t("Could not load settings"))}</Alert> : <Skeleton className="h-48 w-full rounded-card" />;
  }
  const level = access ?? current.agent_access;
  return (
    <Card
      title={t("Agent access")}
      description={engineOf(service) === "postgres"
        ? t("These settings apply to all PostgreSQL databases reachable through this connection. Agent permissions also depend on their approved scopes and the PostgreSQL login.")
        : t("What AI agents (over MCP) and the iOS app may do with this database's data, on top of the scopes they were approved with. People signed in to the panel follow their role.")}
      footer={
        current.updated_at ? <span>{t("Last changed {when}", { when: formatRelative(current.updated_at) })}</span> : <span>{t("Default settings")}</span>
      }
    >
      <form
        className="grid gap-5"
        onSubmit={(event) => {
          event.preventDefault();
          save.mutate();
        }}
      >
        <div className="grid gap-2">
          <Segmented
            label={t("Agent access")}
            value={level}
            onChange={(value) => setAccess(value)}
            options={ACCESS_LEVELS
              .filter(([value]) => !service.readOnly || value !== "read_write")
              .map(([value, label]) => [value, t(label)] as const)}
          />
          <p className="text-sm text-muted">{t(ACCESS_HELP[level] ?? "")}</p>
        </div>
        <div className="grid gap-4 sm:grid-cols-2">
          <Field label={t("Rows per query")} hint={t("Default and maximum, 1 to 5000.")}>
            <TextInput type="number" min={1} max={5000} value={maxRows ?? String(current.max_rows)} onChange={(event) => setMaxRows(event.target.value)} />
          </Field>
          <Field label={t("Statement timeout (seconds)")} hint={t("Default and maximum, 1 to 300.")}>
            <TextInput type="number" min={1} max={300} value={timeout ?? String(current.timeout_secs)} onChange={(event) => setTimeoutValue(event.target.value)} />
          </Field>
        </div>
        <Disclosure title={t("What agents can call")}>
          <ToolList readOnly={service.readOnly} postgres={engineOf(service) === "postgres"} />
        </Disclosure>
        {canWrite ? (
          <div>
            <Button type="submit" disabled={save.isPending}>
              {t("Save")}
            </Button>
          </div>
        ) : (
          <Alert tone="info">{t("Only administrators can change these settings.")}</Alert>
        )}
      </form>
    </Card>
  );
}

function ToolList({ readOnly, postgres }: { readOnly?: boolean; postgres: boolean }) {
  const t = useT();
  const rows: [string, string, ReactNode][] = [
    ["get_v1_services__id__db_overview", "databases:read", t("Health numbers and chart metric names")],
    ["get_v1_services__id__db_insights", "databases:read", t("Findings with a suggested fix")],
    ["get_v1_services__id__db_tables / _table / _rows", "databases:read", t("Browse schema and rows")],
    ["post_v1_services__id__db_query / _explain", "databases:read", t("One read-only statement, or its plan")],
    ["post_v1_services__id__db_redis_query", "databases:read", t("Read-only Redis commands")],
    ["get_v1_services__id__db_keys / _key", "databases:read", t("Scan and read Redis keys")],
    ["get_v1_services__id__db_activity", "databases:read", t("Sessions")],
  ];
  if (postgres) {
    rows.unshift(["get_v1_services__id__db_databases", "databases:read", t("List PostgreSQL databases on this instance")]);
  }
  if (!readOnly) {
    rows.push(
      ["post_v1_services__id__db_execute / _redis_execute", "databases:write", t("Changes; needs Read and write")],
      ["post_v1_services__id__db_activity__session__cancel", "databases:write", t("Sessions; cancelling needs Read and write")],
    );
  }
  return (
    <ul className="grid gap-2 text-[13px]">
      {rows.map(([tool, scope, text]) => (
        <li key={tool} className="grid gap-0.5">
          <code className="font-mono text-xs text-ink">{tool}</code>
          <span className="text-muted">
            {scope} · {text}
          </span>
        </li>
      ))}
    </ul>
  );
}
