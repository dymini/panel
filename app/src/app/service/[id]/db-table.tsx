import { useQuery } from "@tanstack/react-query";
import { Stack, useLocalSearchParams } from "expo-router";
import { useState } from "react";
import { StyleSheet, Text, View } from "react-native";
import { ResultView } from "../../../components/db";
import { Badge, Button, Card, CardTitle, ErrorBox, Loading, Row, Screen, SectionTitle } from "../../../components/ui";
import { useAuth } from "../../../lib/auth";
import { dbBase, type DbQueryResponse, type DbTableDetail } from "../../../lib/db";
import { colors, monoFont, spacing } from "../../../lib/theme";
import { bytes } from "../../../lib/types";

const PAGE = 25;

export default function DatabaseTable() {
  const { id, schema, name } = useLocalSearchParams<{ id: string; schema: string; name: string }>();
  const { api } = useAuth();
  const [offset, setOffset] = useState(0);
  const params = `schema=${encodeURIComponent(schema)}&name=${encodeURIComponent(name)}`;
  const detail = useQuery({
    queryKey: ["db-table", id, schema, name],
    queryFn: () => api<DbTableDetail>(`${dbBase(id)}/table?${params}`),
  });
  const rows = useQuery({
    queryKey: ["db-rows", id, schema, name, offset],
    queryFn: () => api<DbQueryResponse>(`${dbBase(id)}/rows?${params}&limit=${PAGE}&offset=${offset}`),
  });
  return (
    <Screen refreshing={rows.isRefetching} onRefresh={() => rows.refetch()}>
      <Stack.Screen options={{ title: name }} />
      <ErrorBox error={detail.error ?? rows.error} />
      {detail.isLoading ? <Loading /> : null}
      {detail.data ? (
        <>
          <SectionTitle>Cột</SectionTitle>
          <Card>
            {detail.data.columns.map((column) => (
              <View key={column.name} style={styles.column}>
                <Text style={styles.columnName}>{column.name}</Text>
                <Text style={styles.columnType} numberOfLines={1}>
                  {column.data_type}
                  {column.nullable ? "" : " · NOT NULL"}
                </Text>
              </View>
            ))}
          </Card>
          {detail.data.indexes.length ? (
            <>
              <SectionTitle>Chỉ mục</SectionTitle>
              <Card>
                {detail.data.indexes.map((index) => (
                  <View key={index.name} style={styles.index}>
                    <View style={styles.indexHead}>
                      <Text style={styles.columnName}>{index.name}</Text>
                      {index.is_primary ? <Badge label="khóa chính" tone="ok" /> : index.is_unique ? <Badge label="duy nhất" /> : null}
                      {!index.is_valid ? <Badge label="hỏng" tone="danger" /> : null}
                    </View>
                    <Text style={styles.definition}>{index.definition}</Text>
                    {index.size_bytes != null || index.scans != null ? (
                      <Row label="Dung lượng · lượt dùng" value={`${index.size_bytes != null ? bytes(index.size_bytes) : "—"} · ${index.scans ?? "—"}`} dim />
                    ) : null}
                  </View>
                ))}
              </Card>
            </>
          ) : null}
        </>
      ) : null}
      <SectionTitle>Dữ liệu</SectionTitle>
      <Card>
        <CardTitle>
          Dòng {offset + 1}–{offset + (rows.data?.result.rows.length ?? 0)}
        </CardTitle>
        {rows.data ? <ResultView result={rows.data.result} /> : <Loading />}
        <View style={styles.pager}>
          <Button title="Trước" small tone="ghost" disabled={offset === 0} onPress={() => setOffset(Math.max(0, offset - PAGE))} />
          <Button title="Sau" small tone="ghost" disabled={!rows.data?.result.truncated} onPress={() => setOffset(offset + PAGE)} />
        </View>
      </Card>
    </Screen>
  );
}

const styles = StyleSheet.create({
  column: { flexDirection: "row", justifyContent: "space-between", gap: spacing.md, paddingVertical: 4 },
  columnName: { color: colors.text, fontFamily: monoFont, fontSize: 13 },
  columnType: { color: colors.textDim, fontFamily: monoFont, fontSize: 12, flexShrink: 1, textAlign: "right" },
  index: { gap: 4, paddingVertical: 4 },
  indexHead: { flexDirection: "row", alignItems: "center", gap: spacing.sm, flexWrap: "wrap" },
  definition: { color: colors.textDim, fontFamily: monoFont, fontSize: 11 },
  pager: { flexDirection: "row", gap: spacing.sm },
});
