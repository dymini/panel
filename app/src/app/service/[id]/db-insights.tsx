import { useQuery } from "@tanstack/react-query";
import { router, Stack, useLocalSearchParams } from "expo-router";
import { StyleSheet, Text, View } from "react-native";
import { CodeText, ResultView } from "../../../components/db";
import { Badge, Button, Card, CardTitle, Empty, ErrorBox, Loading, MetricLedger, Screen, SectionTitle } from "../../../components/ui";
import { useAuth } from "../../../lib/auth";
import { CATEGORY_LABELS, dbBase, severityTone, SEVERITY_LABELS, type DbInsights } from "../../../lib/db";
import { colors, monoFont, spacing } from "../../../lib/theme";
import { timeAgo } from "../../../lib/types";

export default function DatabaseInsights() {
  const { id } = useLocalSearchParams<{ id: string }>();
  const { api } = useAuth();
  const insights = useQuery({
    queryKey: ["db-insights", id],
    queryFn: () => api<DbInsights>(`${dbBase(id)}/insights`),
  });
  const data = insights.data;
  const count = (severity: string) => data?.findings.filter((f) => f.severity === severity).length ?? 0;
  return (
    <Screen refreshing={insights.isRefetching} onRefresh={() => insights.refetch()}>
      <Stack.Screen options={{ title: "Phân tích" }} />
      <ErrorBox error={insights.error} />
      {insights.isLoading ? <Loading /> : null}
      {data ? (
        <>
          <MetricLedger
            items={[
              { label: "Nghiêm trọng", value: String(count("critical")), tone: count("critical") ? "danger" : "ok" },
              { label: "Cảnh báo", value: String(count("warning")), tone: count("warning") ? "warn" : "ok" },
              { label: "Ghi chú", value: String(count("info")), caption: `kiểm tra ${timeAgo(data.checked_at)}` },
            ]}
          />
          {data.findings.length === 0 ? <Empty text="Không phát hiện vấn đề nào." /> : null}
          {data.findings.map((finding, index) => (
            <Card key={`${finding.check}-${index}`}>
              <View style={styles.head}>
                <Badge label={SEVERITY_LABELS[finding.severity] ?? finding.severity} tone={severityTone(finding.severity)} />
                <Text style={styles.category}>{CATEGORY_LABELS[finding.category] ?? finding.category}</Text>
              </View>
              <Text style={styles.title}>{finding.title}</Text>
              <Text style={styles.detail}>{finding.detail}</Text>
              {finding.object ? <Text style={styles.object}>{finding.object}</Text> : null}
              {finding.suggestion ? (
                <>
                  <CodeText>{finding.suggestion}</CodeText>
                  <Button
                    title="Mở trong trình truy vấn"
                    small
                    tone="ghost"
                    onPress={() => router.push({ pathname: "/service/[id]/db-query", params: { id, sql: finding.suggestion ?? "" } })}
                  />
                </>
              ) : null}
            </Card>
          ))}
          {data.slow_queries && data.slow_queries.rows.length ? (
            <>
              <SectionTitle>Câu lệnh chậm nhất</SectionTitle>
              <Card>
                <ResultView result={data.slow_queries} />
              </Card>
            </>
          ) : null}
          {data.skipped.length ? (
            <Card>
              <CardTitle>Không chạy được</CardTitle>
              {data.skipped.map((item) => (
                <Text key={item} style={styles.object}>
                  {item}
                </Text>
              ))}
            </Card>
          ) : null}
        </>
      ) : null}
    </Screen>
  );
}

const styles = StyleSheet.create({
  head: { flexDirection: "row", alignItems: "center", justifyContent: "space-between", gap: spacing.sm },
  category: { color: colors.textFaint, fontSize: 12 },
  title: { color: colors.text, fontSize: 15, fontWeight: "600" },
  detail: { color: colors.textSoft, fontSize: 13, lineHeight: 19 },
  object: { color: colors.textDim, fontFamily: monoFont, fontSize: 11 },
});
