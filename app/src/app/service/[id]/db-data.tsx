import { useInfiniteQuery, useQuery } from "@tanstack/react-query";
import { router, Stack, useLocalSearchParams } from "expo-router";
import { useState } from "react";
import { StyleSheet, Text } from "react-native";
import { Button, Empty, ErrorBox, GroupedRow, Input, InsetGroup, Loading, Screen, SectionTitle } from "../../../components/ui";
import { useAuth } from "../../../lib/auth";
import { dbBase, engineOf, formatTtl, type DbKeyPage, type DbTable } from "../../../lib/db";
import { colors } from "../../../lib/theme";
import { bytes, type ServiceView } from "../../../lib/types";

export default function DatabaseData() {
  const { id } = useLocalSearchParams<{ id: string }>();
  const { api } = useAuth();
  const service = useQuery({
    queryKey: ["service", id],
    queryFn: () => api<ServiceView>(`/api/v1/services/${id}`),
  });
  if (service.isLoading) {
    return (
      <Screen scroll={false}>
        <Loading />
      </Screen>
    );
  }
  return engineOf(service.data) === "redis" ? <Keys id={id} /> : <Tables id={id} />;
}

function Tables({ id }: { id: string }) {
  const { api } = useAuth();
  const [filter, setFilter] = useState("");
  const tables = useQuery({
    queryKey: ["db-tables", id],
    queryFn: () => api<DbTable[]>(`${dbBase(id)}/tables`),
  });
  const shown = (tables.data ?? []).filter((t) => `${t.schema}.${t.name}`.toLowerCase().includes(filter.trim().toLowerCase()));
  return (
    <Screen refreshing={tables.isRefetching} onRefresh={() => tables.refetch()}>
      <Stack.Screen options={{ title: "Bảng & dữ liệu" }} />
      <Input value={filter} onChangeText={setFilter} placeholder="Lọc bảng" />
      <ErrorBox error={tables.error} />
      {tables.isLoading ? (
        <Loading />
      ) : shown.length === 0 ? (
        <Empty text="Chưa có bảng nào." />
      ) : (
        <InsetGroup>
          {shown.map((table) => (
            <GroupedRow
              key={`${table.schema}.${table.name}`}
              icon={table.kind.includes("view") ? "eye-outline" : "grid-outline"}
              title={table.name}
              subtitle={`${table.schema} · ~${table.rows_estimate?.toLocaleString() ?? "—"} dòng · ${bytes(table.total_bytes)}`}
              onPress={() => router.push({ pathname: "/service/[id]/db-table", params: { id, schema: table.schema, name: table.name } })}
            />
          ))}
        </InsetGroup>
      )}
    </Screen>
  );
}

function Keys({ id }: { id: string }) {
  const { api } = useAuth();
  const [pattern, setPattern] = useState("*");
  const [applied, setApplied] = useState("*");
  const keys = useInfiniteQuery({
    queryKey: ["db-keys", id, applied],
    initialPageParam: "0",
    queryFn: ({ pageParam }) =>
      api<DbKeyPage>(`${dbBase(id)}/keys?pattern=${encodeURIComponent(applied || "*")}&cursor=${pageParam}&count=300`),
    getNextPageParam: (page) => (page.cursor === "0" ? undefined : page.cursor),
  });
  const items = keys.data?.pages.flatMap((page) => page.keys) ?? [];
  return (
    <Screen refreshing={keys.isRefetching} onRefresh={() => keys.refetch()}>
      <Stack.Screen options={{ title: "Khóa Redis" }} />
      <Input value={pattern} onChangeText={setPattern} placeholder="Mẫu, ví dụ user:*" />
      <Button title="Quét" small onPress={() => setApplied(pattern)} />
      <Text style={styles.hint}>Quét bằng SCAN nên không chặn Redis, kể cả khi có nhiều khóa.</Text>
      <ErrorBox error={keys.error} />
      {keys.isLoading ? (
        <Loading />
      ) : items.length === 0 ? (
        <Empty text="Không có khóa phù hợp." />
      ) : (
        <>
          <SectionTitle>{items.length} khóa</SectionTitle>
          <InsetGroup>
            {items.map((key) => (
              <GroupedRow
                key={key.key}
                icon="key-outline"
                title={key.key}
                subtitle={`${key.type} · TTL ${formatTtl(key.ttl_ms)} · ${bytes(key.memory_bytes)}`}
                onPress={() => router.push({ pathname: "/service/[id]/db-key", params: { id, key: key.key } })}
              />
            ))}
          </InsetGroup>
        </>
      )}
      {keys.hasNextPage ? <Button title="Quét tiếp" small tone="ghost" loading={keys.isFetchingNextPage} onPress={() => keys.fetchNextPage()} /> : null}
    </Screen>
  );
}

const styles = StyleSheet.create({
  hint: { color: colors.textDim, fontSize: 12 },
});
