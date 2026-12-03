import { useQuery } from "@tanstack/react-query";
import { useState } from "react";
import { Link } from "react-router-dom";
import { api } from "../api";
import { composeDatabasePath } from "../components/compose-databases";
import { formatValue } from "../components/metrics";
import { MetricCell, MetricStrip } from "../components/ops-ui";
import { Alert, Badge, Button, Card, DataTable, Empty, PageHeader, SearchBox, Select, Skeleton, Td, Th } from "../components/ui";
import { errorMessage, formatTime } from "../format";
import { useT } from "../i18n";
import type { Schemas } from "../types";

type Database = Schemas["DatabaseInventoryEntry"];

function databasePath(database: Database) {
  return database.stack_id
    ? composeDatabasePath(database.stack_id, database.name)
    : `/services/${database.id}?tab=db_health`;
}

export function DatabaseInventoryPage() {
  const t = useT();
  const [search, setSearch] = useState("");
  const [engine, setEngine] = useState("");
  const list = useQuery({
    queryKey: ["database-inventory"],
    queryFn: () => api<Database[]>("/api/v1/databases"),
    refetchInterval: 30_000,
  });
  const databases = list.data ?? [];
  const engines = [...new Set(databases.map((row) => row.engine).filter(Boolean))].sort();
  const term = search.trim().toLocaleLowerCase();
  const visible = databases.filter((row) =>
    (!engine || row.engine === engine)
    && [row.name, row.project, row.environment, row.stack, row.server].some(
      (value) => value?.toLocaleLowerCase().includes(term),
    )
  );
  const sampled = databases.filter((database) => database.sampled_at);
  return (
    <div className="grid min-w-0 gap-5">
      <PageHeader
        title={t("Databases")}
        description={t("Open any database and compare its latest health samples.")}
        actions={<Button variant="secondary" icon="refresh" disabled={list.isFetching} onClick={() => void list.refetch()}>{t("Refresh")}</Button>}
      />
      {list.error && <Alert tone="error">{errorMessage(list.error, t("Could not load databases"))}</Alert>}
      {list.data && (
        <MetricStrip columns={3}>
          <MetricCell label={t("Databases")} value={databases.length} />
          <MetricCell label={t("Running")} value={databases.filter((database) => database.status === "running").length} />
          <MetricCell label={t("Recent samples")} value={sampled.length} />
        </MetricStrip>
      )}
      <Card title={t("Database inventory")}>
        <div className="mb-4 flex flex-wrap gap-2">
          <div className="min-w-48 flex-1 sm:flex-none">
            <SearchBox value={search} onChange={setSearch} label={t("Search databases")} placeholder={t("Search databases")} />
          </div>
          <Select value={engine} onChange={(event) => setEngine(event.target.value)} aria-label={t("Engine")}>
            <option value="">{t("All engines")}</option>
            {engines.map((name) => <option key={name} value={name}>{name}</option>)}
          </Select>
        </div>
        {list.isPending ? (
          <Skeleton className="h-36" />
        ) : visible.length ? (
          <DataTable minWidth={820} head={
            <>
              <Th>{t("Database")}</Th>
              <Th>{t("Status")}</Th>
              <Th>{t("Connections")}</Th>
              <Th>{t("Operations per second")}</Th>
              <Th>{t("Size or memory")}</Th>
              <Th>{t("Cache hit ratio")}</Th>
              <Th>{t("Last sample")}</Th>
            </>
          }>
            {visible.map((row) => (
              <tr key={row.id}>
                <Td>
                  <Link to={databasePath(row)} className="font-medium text-pine hover:underline">{row.name}</Link>
                  <p className="mt-1 text-xs text-muted">{[row.project, row.environment, row.stack, row.server].filter(Boolean).join(" / ")}</p>
                  <div className="mt-1.5 flex flex-wrap gap-1.5">
                    <Badge value={row.engine} tone="outline" />
                    {row.source === "compose" && <Badge value={t("Compose stack")} tone="outline" />}
                    {row.source === "extracted" && <Badge value={t("Extracted from Compose")} tone="outline" />}
                  </div>
                </Td>
                <Td><Badge value={row.status} /></Td>
                <Td>{formatValue(row.connections, "count")}</Td>
                <Td>{formatValue(row.operations_per_second, "rate")}</Td>
                <Td>{formatValue(row.size_bytes ?? row.memory_bytes, "bytes")}</Td>
                <Td>{formatValue(row.cache_hit_ratio, "ratio")}</Td>
                <Td>{formatTime(row.sampled_at)}</Td>
              </tr>
            ))}
          </DataTable>
        ) : !list.isError && (
          <Empty icon="database">
            {databases.length ? t("No databases match your filters.") : t("Create a database or connect one from a Compose stack.")}
          </Empty>
        )}
      </Card>
    </div>
  );
}
