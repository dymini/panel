import { useQuery } from "@tanstack/react-query";
import { Stack, useLocalSearchParams } from "expo-router";
import { StyleSheet, Text, View } from "react-native";
import { CodeText } from "../../../components/db";
import { Card, ErrorBox, Loading, MetricLedger, Screen, SectionTitle } from "../../../components/ui";
import { useAuth } from "../../../lib/auth";
import { dbBase, formatTtl, type DbKeyDetail } from "../../../lib/db";
import { colors, monoFont, spacing } from "../../../lib/theme";
import { bytes } from "../../../lib/types";

export default function DatabaseKey() {
  const { id, key } = useLocalSearchParams<{ id: string; key: string }>();
  const { api } = useAuth();
  const detail = useQuery({
    queryKey: ["db-key", id, key],
    queryFn: () => api<DbKeyDetail>(`${dbBase(id)}/key?key=${encodeURIComponent(key)}&limit=200`),
  });
  const data = detail.data;
  const value = data?.value as unknown;
  return (
    <Screen refreshing={detail.isRefetching} onRefresh={() => detail.refetch()}>
      <Stack.Screen options={{ title: key }} />
      <ErrorBox error={detail.error} />
      {detail.isLoading ? <Loading /> : null}
      {data ? (
        <>
          <MetricLedger
            items={[
              { label: "Kiểu", value: data.type },
              { label: "TTL", value: data.ttl_ms < 0 ? "∞" : formatTtl(data.ttl_ms) },
              { label: "Bộ nhớ", value: bytes(data.memory_bytes), caption: data.length != null ? `${data.length} phần tử` : undefined },
            ]}
          />
          <SectionTitle>Giá trị{data.truncated ? " (phần đầu)" : ""}</SectionTitle>
          {typeof value === "string" ? (
            <CodeText>{value}</CodeText>
          ) : Array.isArray(value) && (data.type === "hash" || data.type === "zset") ? (
            <Card>
              {(value as [string, string][]).map(([field, item], index) => (
                <View key={index} style={styles.pair}>
                  <Text style={styles.field} selectable>
                    {field}
                  </Text>
                  <Text style={styles.item} selectable>
                    {item}
                  </Text>
                </View>
              ))}
            </Card>
          ) : (
            <CodeText>{JSON.stringify(value, null, 2)}</CodeText>
          )}
        </>
      ) : null}
    </Screen>
  );
}

const styles = StyleSheet.create({
  pair: { flexDirection: "row", gap: spacing.md, paddingVertical: 4, borderBottomWidth: StyleSheet.hairlineWidth, borderBottomColor: colors.cardBorder },
  field: { color: colors.textDim, fontFamily: monoFont, fontSize: 12, flex: 1 },
  item: { color: colors.text, fontFamily: monoFont, fontSize: 12, flex: 2 },
});
