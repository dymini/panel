import type { Tone } from "./theme";
import { bytes, type Schemas } from "./types";

export type DbOverview = Schemas["DbOverview"];
export type DbStat = Schemas["DbStat"];
export type DbFinding = Schemas["DbFinding"];
export type DbInsights = Schemas["DbInsights"];
export type QueryResult = Schemas["QueryResult"];
export type DbQueryResponse = Schemas["DbQueryResponse"];
export type DbExecuteResponse = Schemas["DbExecuteResponse"];
export type DbRedisResponse = Schemas["DbRedisResponse"];
export type DbTable = Schemas["DbTable"];
export type DbTableDetail = Schemas["DbTableDetail"];
export type DbKeyPage = Schemas["DbKeyPage"];
export type DbKeyDetail = Schemas["DbKeyDetail"];
export type DbSession = Schemas["DbSession"];
export type DbConsoleSettings = Schemas["DbConsoleSettings"];
export type MetricsView = Schemas["MetricsView"];

export function dbBase(id: string) {
  return `/api/v1/services/${id}/db`;
}

export function engineOf(service: { spec?: unknown } | undefined): string {
  const spec = (service?.spec ?? null) as { engine?: string } | null;
  return String(spec?.engine ?? "");
}

export function formatSeconds(value: number): string {
  if (value < 60) return `${Math.round(value)}s`;
  if (value < 3600) return `${Math.floor(value / 60)}m ${Math.round(value % 60)}s`;
  if (value < 86400) return `${Math.floor(value / 3600)}h ${Math.floor((value % 3600) / 60)}m`;
  return `${Math.floor(value / 86400)}d ${Math.floor((value % 86400) / 3600)}h`;
}

export function statValue(stat: Pick<DbStat, "unit" | "value">): string {
  switch (stat.unit) {
    case "bytes":
      return bytes(stat.value);
    case "ratio":
      return `${(stat.value * 100).toFixed(1)}%`;
    case "percent":
      return `${stat.value.toFixed(1)}%`;
    case "seconds":
      return formatSeconds(stat.value);
    default:
      return Math.round(stat.value).toLocaleString();
  }
}

/** Vietnamese labels for the overview numbers the server reports in English. */
export const STAT_LABELS: Record<string, string> = {
  connections: "Kết nối",
  active_connections: "Đang chạy",
  max_connections: "Giới hạn kết nối",
  max_used_connections: "Kết nối cao nhất",
  size_bytes: "Dung lượng",
  uptime_secs: "Thời gian chạy",
  cache_hit_ratio: "Tỷ lệ trúng cache",
  commits: "Giao dịch đã commit",
  rollback_ratio: "Tỷ lệ rollback",
  rows_read: "Dòng đã đọc",
  rows_inserted: "Dòng đã thêm",
  rows_updated: "Dòng đã sửa",
  rows_deleted: "Dòng đã xóa",
  deadlocks: "Deadlock",
  temp_bytes: "Tệp tạm",
  idle_in_transaction: "Treo trong giao dịch",
  waiting_locks: "Khóa đang chờ",
  longest_query_secs: "Truy vấn lâu nhất",
  tables: "Số bảng",
  queries: "Truy vấn",
  selects: "SELECT",
  inserts: "INSERT",
  updates: "UPDATE",
  deletes: "DELETE",
  slow_queries: "Truy vấn chậm",
  aborted_connects: "Kết nối lỗi",
  bytes_received: "Dữ liệu nhận",
  bytes_sent: "Dữ liệu gửi",
  tmp_disk_ratio: "Bảng tạm trên đĩa",
  row_lock_waits: "Chờ khóa dòng",
  blocked_clients: "Client bị chặn",
  used_memory: "Bộ nhớ dùng",
  used_memory_peak: "Bộ nhớ đỉnh",
  maxmemory: "Giới hạn bộ nhớ",
  fragmentation_ratio: "Phân mảnh",
  ops_per_sec: "Thao tác/giây",
  commands: "Lệnh đã xử lý",
  evicted_keys: "Khóa bị loại",
  expired_keys: "Khóa hết hạn",
  keys: "Số khóa",
  keys_with_ttl: "Khóa có TTL",
  net_input_bytes: "Mạng vào",
  net_output_bytes: "Mạng ra",
  rejected_connections: "Kết nối bị từ chối",
};

export function statLabel(stat: DbStat): string {
  return STAT_LABELS[stat.key] ?? stat.label;
}

export function severityTone(severity: string): Tone {
  return severity === "critical" ? "danger" : severity === "warning" ? "warn" : "dim";
}

export const SEVERITY_LABELS: Record<string, string> = {
  critical: "Nghiêm trọng",
  warning: "Cảnh báo",
  info: "Ghi chú",
};

export const CATEGORY_LABELS: Record<string, string> = {
  performance: "Hiệu năng",
  indexes: "Chỉ mục",
  maintenance: "Bảo trì",
  capacity: "Dung lượng",
  reliability: "Độ tin cậy",
  schema: "Cấu trúc",
};

export const ACCESS_LABELS: Record<string, string> = {
  off: "Tắt",
  read: "Chỉ đọc",
  read_write: "Đọc và ghi",
};

export function formatTtl(ms: number): string {
  return ms < 0 ? "không hết hạn" : formatSeconds(ms / 1000);
}
