import { useQuery } from "@tanstack/react-query";
import { router, Stack, useLocalSearchParams } from "expo-router";
import { useMemo, useState } from "react";
import { StyleSheet, Text, View } from "react-native";
import { MetricChartCard, type ChartRange, type ChartSpec } from "../../../components/charts";
import {
  Badge,
  Card,
  CardTitle,
  ErrorBox,
  GroupedRow,
  InsetGroup,
  Loading,
  MetricLedger,
  Row,
  Screen,
  SectionTitle,
  SegmentedControl,
} from "../../../components/ui";
import { useAuth } from "../../../lib/auth";
import {
  ACCESS_LABELS,
  dbBase,
  engineOf,
  severityTone,
  SEVERITY_LABELS,
  statLabel,
  statValue,
  type DbInsights,
  type DbOverview,
  type DbStat,
} from "../../../lib/db";
import { colors, spacing } from "../../../lib/theme";
import { timeAgo, type ServiceView } from "../../../lib/types";

const RANGES: readonly { value: ChartRange; label: string }[] = [
  { value: "1h", label: "1 giờ" },
  { value: "6h", label: "6 giờ" },
  { value: "24h", label: "24 giờ" },
  { value: "7d", label: "7 ngày" },
];

const CHARTS: ChartSpec[] = [
  {
    title: "Kết nối",
    metrics: ["db_connections", "db_active_connections"],
    labels: { db_connections: "đang mở", db_active_connections: "đang chạy" },
    unit: "count",
  },
  { title: "Thao tác mỗi giây", metrics: ["db_ops_per_sec"], unit: "rate" },
  {
    title: "Đọc / ghi mỗi giây",
    metrics: ["db_reads_per_sec", "db_writes_per_sec"],
    labels: { db_reads_per_sec: "đọc", db_writes_per_sec: "ghi" },
    unit: "rate",
  },
  { title: "Tỷ lệ trúng cache", metrics: ["db_cache_hit_ratio"], unit: "ratio" },
  { title: "Dung lượng", metrics: ["db_size_bytes"], unit: "bytes" },
  { title: "Bộ nhớ", metrics: ["db_memory_bytes"], unit: "bytes" },
  { title: "Số khóa", metrics: ["db_keys"], unit: "count" },
  {
    title: "Truy vấn lâu nhất & khóa chờ",
    metrics: ["db_longest_query_secs", "db_waiting_locks"],
    labels: { db_longest_query_secs: "giây", db_waiting_locks: "khóa chờ" },
    unit: "plain",
  },
];

const HEADLINE = ["connections", "cache_hit_ratio", "size_bytes", "used_memory", "ops_per_sec", "keys"];

export default function DatabaseHub() {
  const { id } = useLocalSearchParams<{ id: string }>();
  const { api } = useAuth();
  const [range, setRange] = useState<ChartRange>("1h");

  const service = useQuery({
    queryKey: ["service", id],
    queryFn: () => api<ServiceView>(`/api/v1/services/${id}`),
  });
  const overview = useQuery({
    queryKey: ["db-overview", id],
    queryFn: () => api<DbOverview>(`${dbBase(id)}/overview`),
    refetchInterval: 15_000,
    enabled: service.data?.status === "running",
  });
  const insights = useQuery({
    queryKey: ["db-insights", id],
    queryFn: () => api<DbInsights>(`${dbBase(id)}/insights`),
    enabled: service.data?.status === "running",
    retry: false,
  });

  const engine = engineOf(service.data);
  const isRedis = engine === "redis";
  const data = overview.data;
  const headline = useMemo(
    () =>
      HEADLINE.map((key) => data?.stats.find((stat) => stat.key === key))
        .filter((stat): stat is DbStat => Boolean(stat))
        .slice(0, 3),
    [data],
  );
  const charts = useMemo(
    () =>
      CHARTS.map((chart) => ({ ...chart, metrics: chart.metrics.filter((m) => data?.chart_metrics.includes(m)) })).filter(
        (chart) => chart.metrics.length > 0,
      ),
    [data],
  );
  const counts = useMemo(() => {
    const out = { critical: 0, warning: 0, info: 0 } as Record<string, number>;
    for (const finding of insights.data?.findings ?? []) out[finding.severity] = (out[finding.severity] ?? 0) + 1;
    return out;
  }, [insights.data]);

  if (service.isLoading) {
    return (
      <Screen scroll={false}>
        <Loading />
      </Screen>
    );
  }

  const running = service.data?.status === "running";

  return (
    <Screen
      refreshing={overview.isRefetching}
      onRefresh={() => {
        void overview.refetch();
        void insights.refetch();
      }}
    >
      <Stack.Screen options={{ title: service.data?.name ?? "Cơ sở dữ liệu" }} />
      <ErrorBox error={service.error ?? overview.error} />

      <Card>
        <View style={styles.headerRow}>
          <View style={{ flex: 1 }}>
            <Text style={styles.engine}>{data ? `${data.engine} ${(data.server_version ?? data.version).split(" ")[0]}` : engine}</Text>
            <Text style={styles.sub}>
              {data ? `Cập nhật ${timeAgo(data.checked_at)} · agent: ${ACCESS_LABELS[data.agent_access] ?? data.agent_access}` : " "}
            </Text>
          </View>
          <Badge label={service.data?.status ?? "—"} tone={running ? "ok" : "warn"} />
        </View>
      </Card>

      {!running ? (
        <Card>
          <Text style={styles.sub}>Cơ sở dữ liệu đang không chạy. Khởi động nó ở trang dịch vụ để xem số liệu.</Text>
        </Card>
      ) : null}

      {headline.length ? (
        <MetricLedger items={headline.map((stat) => ({ label: statLabel(stat), value: statValue(stat) }))} />
      ) : running && overview.isLoading ? (
        <Loading />
      ) : null}

      {insights.data ? (
        <Card>
          <View style={styles.headerRow}>
            <CardTitle>Phân tích</CardTitle>
            <View style={styles.badges}>
              {counts.critical ? <Badge label={`${counts.critical} nghiêm trọng`} tone="danger" /> : null}
              {counts.warning ? <Badge label={`${counts.warning} cảnh báo`} tone="warn" /> : null}
              {!counts.critical && !counts.warning ? <Badge label="Ổn định" tone="ok" /> : null}
            </View>
          </View>
          {insights.data.findings.slice(0, 3).map((finding, index) => (
            <Row
              key={`${finding.check}-${index}`}
              label={SEVERITY_LABELS[finding.severity] ?? finding.severity}
              value={<Text style={[styles.findingTitle, { color: severityTone(finding.severity) === "danger" ? colors.danger : colors.text }]} numberOfLines={2}>{finding.title}</Text>}
            />
          ))}
        </Card>
      ) : null}

      <SectionTitle>Công cụ</SectionTitle>
      <InsetGroup>
        <GroupedRow icon="terminal-outline" title={isRedis ? "Lệnh Redis" : "Truy vấn SQL"} subtitle="Chạy đọc an toàn, áp dụng thay đổi có xác nhận" onPress={() => router.push(`/service/${id}/db-query`)} />
        <GroupedRow icon="grid-outline" title={isRedis ? "Khóa" : "Bảng & dữ liệu"} subtitle={isRedis ? "Duyệt khóa bằng SCAN" : "Cột, chỉ mục và dòng dữ liệu"} onPress={() => router.push(`/service/${id}/db-data`)} />
        <GroupedRow
          icon="bulb-outline"
          title="Phân tích & gợi ý"
          subtitle="Chỉ mục, bảo trì, truy vấn chậm"
          tone={counts.critical ? "danger" : counts.warning ? "warn" : undefined}
          onPress={() => router.push(`/service/${id}/db-insights`)}
        />
        <GroupedRow icon="people-outline" title="Phiên kết nối" subtitle="Hủy câu lệnh hoặc đóng phiên" onPress={() => router.push(`/service/${id}/db-sessions`)} />
        <GroupedRow icon="shield-checkmark-outline" title="Quyền của agent" subtitle="Tắt, chỉ đọc hoặc đọc và ghi" onPress={() => router.push(`/service/${id}/db-access`)} />
      </InsetGroup>

      {charts.length ? (
        <>
          <SectionTitle>Biểu đồ</SectionTitle>
          <SegmentedControl<ChartRange> value={range} onChange={setRange} options={RANGES} />
          {charts.map((chart) => (
            <MetricChartCard key={chart.title} serviceId={id} spec={chart} range={range} />
          ))}
        </>
      ) : null}

      {data ? (
        <>
          <SectionTitle>Tất cả chỉ số</SectionTitle>
          <Card>
            {data.stats.map((stat) => (
              <Row key={stat.key} label={statLabel(stat)} value={statValue(stat)} mono />
            ))}
          </Card>
        </>
      ) : null}
    </Screen>
  );
}

const styles = StyleSheet.create({
  headerRow: { flexDirection: "row", alignItems: "center", justifyContent: "space-between", gap: spacing.sm },
  engine: { color: colors.text, fontSize: 17, fontWeight: "700" },
  sub: { color: colors.textDim, fontSize: 13, marginTop: 2 },
  badges: { flexDirection: "row", gap: spacing.xs },
  findingTitle: { fontSize: 13, flex: 1, textAlign: "right" },
});
