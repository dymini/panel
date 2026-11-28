import { useQuery } from "@tanstack/react-query";
import { useMemo, useState } from "react";
import { StyleSheet, Text, View, type LayoutChangeEvent } from "react-native";
import Svg, { Circle, Defs, G, Line, LinearGradient, Path, Stop } from "react-native-svg";
import { useAuth } from "../lib/auth";
import type { MetricsView } from "../lib/db";
import { colors, monoFont, spacing } from "../lib/theme";
import { bytes } from "../lib/types";
import { Card, Loading } from "./ui";

export type ChartUnit = "count" | "rate" | "ratio" | "bytes" | "plain";
export type ChartRange = "1h" | "6h" | "24h" | "7d";

export const SERIES_COLORS = [colors.accent, colors.warn, colors.busy, colors.danger];

export function formatChart(value: number | undefined, unit: ChartUnit): string {
  if (value == null || !Number.isFinite(value)) return "—";
  switch (unit) {
    case "ratio":
      return `${(value * 100).toFixed(1)}%`;
    case "rate":
      return `${value >= 100 ? Math.round(value).toLocaleString() : value.toFixed(1)}/s`;
    case "bytes":
      return bytes(value);
    case "count":
      return Math.round(value).toLocaleString();
    default:
      return value.toFixed(2);
  }
}

interface Series {
  metric: string;
  label: string;
  points: { t: number; v: number }[];
}

/** Smooth area chart drawn with SVG; one or more series share the y axis. */
export function AreaChart({ series, unit, height = 140 }: { series: Series[]; unit: ChartUnit; height?: number }) {
  const [width, setWidth] = useState(0);
  const all = series.flatMap((s) => s.points);
  const minT = Math.min(...all.map((p) => p.t));
  const maxT = Math.max(...all.map((p) => p.t));
  const maxV = unit === "ratio" ? 1 : Math.max(...all.map((p) => p.v), 0) * 1.12 || 1;
  const pad = 4;
  const top = 16;
  const bottom = 14;
  const x = (t: number) => (maxT === minT ? width / 2 : pad + ((t - minT) / (maxT - minT)) * (width - pad * 2));
  const y = (v: number) => top + (1 - v / maxV) * (height - top - bottom);

  function path(points: { t: number; v: number }[]) {
    if (points.length === 0) return "";
    let d = `M ${x(points[0].t).toFixed(1)} ${y(points[0].v).toFixed(1)}`;
    for (let index = 1; index < points.length; index += 1) {
      const previous = points[index - 1];
      const current = points[index];
      const midX = (x(previous.t) + x(current.t)) / 2;
      d += ` C ${midX.toFixed(1)} ${y(previous.v).toFixed(1)}, ${midX.toFixed(1)} ${y(current.v).toFixed(1)}, ${x(current.t).toFixed(1)} ${y(current.v).toFixed(1)}`;
    }
    return d;
  }

  return (
    <View onLayout={(event: LayoutChangeEvent) => setWidth(event.nativeEvent.layout.width)} style={{ height }}>
      {width > 0 && all.length > 0 ? (
        <Svg width={width} height={height}>
          <Defs>
            {series.map((s, index) => (
              <LinearGradient key={s.metric} id={`fill-${index}`} x1="0" y1="0" x2="0" y2="1">
                <Stop offset="0" stopColor={SERIES_COLORS[index % SERIES_COLORS.length]} stopOpacity={0.28} />
                <Stop offset="1" stopColor={SERIES_COLORS[index % SERIES_COLORS.length]} stopOpacity={0.02} />
              </LinearGradient>
            ))}
          </Defs>
          {[0.25, 0.5, 0.75].map((fraction) => (
            <Line
              key={fraction}
              x1={0}
              x2={width}
              y1={top + fraction * (height - top - bottom)}
              y2={top + fraction * (height - top - bottom)}
              stroke={colors.cardBorder}
              strokeDasharray="3 4"
              strokeWidth={1}
            />
          ))}
          {series.map((s, index) => {
            const line = path(s.points);
            const last = s.points[s.points.length - 1];
            const color = SERIES_COLORS[index % SERIES_COLORS.length];
            if (!last) return null;
            const area = `${line} L ${x(last.t).toFixed(1)} ${height - bottom} L ${x(s.points[0].t).toFixed(1)} ${height - bottom} Z`;
            return (
              <G key={s.metric}>
                <Path d={area} fill={`url(#fill-${index})`} />
                <Path d={line} stroke={color} strokeWidth={1.8} fill="none" />
                <Circle cx={x(last.t)} cy={y(last.v)} r={3} fill={color} />
              </G>
            );
          })}
        </Svg>
      ) : null}
      <Text style={[styles.axis, { top: 0 }]}>{formatChart(maxV, unit)}</Text>
      <Text style={[styles.axis, { bottom: 0 }]}>{formatChart(0, unit)}</Text>
    </View>
  );
}

export interface ChartSpec {
  title: string;
  metrics: string[];
  labels?: Record<string, string>;
  unit: ChartUnit;
}

/** A card with the latest value, the peak, and an area chart from `/api/v1/metrics`. */
export function MetricChartCard({ serviceId, spec, range }: { serviceId: string; spec: ChartSpec; range: ChartRange }) {
  const { api } = useAuth();
  const query = useQuery({
    queryKey: ["db-metrics", serviceId, spec.metrics, range],
    queryFn: () =>
      api<MetricsView>(`/api/v1/metrics?service_id=${serviceId}&metrics=${spec.metrics.join(",")}&range=${range}`),
    refetchInterval: 30_000,
  });
  const series: Series[] = useMemo(
    () =>
      (query.data?.series ?? []).map((s) => ({
        metric: s.metric,
        label: spec.labels?.[s.metric] ?? s.metric,
        points: s.points.map((p) => ({ t: new Date(p.t).getTime(), v: p.avg })).filter((p) => Number.isFinite(p.v)),
      })),
    [query.data, spec.labels],
  );
  const primary = series[0]?.points ?? [];
  const latest = primary[primary.length - 1]?.v;
  const peak = primary.length ? Math.max(...primary.map((p) => p.v)) : undefined;
  const hasData = series.some((s) => s.points.length > 0);
  return (
    <Card>
      <View style={styles.head}>
        <Text style={styles.title} numberOfLines={1}>
          {spec.title}
        </Text>
        <View style={styles.values}>
          {peak != null ? <Text style={styles.peak}>đỉnh {formatChart(peak, spec.unit)}</Text> : null}
          <Text style={styles.latest}>{formatChart(latest, spec.unit)}</Text>
        </View>
      </View>
      {query.isLoading ? (
        <Loading />
      ) : hasData ? (
        <AreaChart series={series.filter((s) => s.points.length > 0)} unit={spec.unit} />
      ) : (
        <Text style={styles.empty}>Chưa có số liệu trong khoảng này. Số liệu được ghi mỗi 30 giây.</Text>
      )}
      {series.length > 1 ? (
        <View style={styles.legend}>
          {series.map((s, index) => (
            <View key={s.metric} style={styles.legendItem}>
              <View style={[styles.legendDot, { backgroundColor: SERIES_COLORS[index % SERIES_COLORS.length] }]} />
              <Text style={styles.legendText}>{s.label}</Text>
            </View>
          ))}
        </View>
      ) : null}
    </Card>
  );
}

const styles = StyleSheet.create({
  head: { flexDirection: "row", alignItems: "baseline", justifyContent: "space-between", gap: spacing.sm },
  title: { color: colors.text, fontSize: 15, fontWeight: "600", flex: 1 },
  values: { flexDirection: "row", alignItems: "baseline", gap: spacing.sm },
  peak: { color: colors.textFaint, fontSize: 11, fontFamily: monoFont },
  latest: { color: colors.text, fontSize: 18, fontWeight: "700", fontVariant: ["tabular-nums"] },
  axis: { position: "absolute", right: 0, color: colors.textFaint, fontSize: 10, fontFamily: monoFont },
  empty: { color: colors.textDim, fontSize: 13, paddingVertical: spacing.lg },
  legend: { flexDirection: "row", flexWrap: "wrap", gap: spacing.md },
  legendItem: { flexDirection: "row", alignItems: "center", gap: 6 },
  legendDot: { width: 8, height: 8, borderRadius: 4 },
  legendText: { color: colors.textDim, fontSize: 12 },
});
