import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Stack, useLocalSearchParams } from "expo-router";
import { useState } from "react";
import { StyleSheet, Text } from "react-native";
import { Button, Card, CardTitle, ErrorBox, Input, Loading, Row, Screen, SegmentedControl } from "../../../components/ui";
import { useAuth } from "../../../lib/auth";
import { dbBase, type DbConsoleSettings } from "../../../lib/db";
import { colors } from "../../../lib/theme";
import { timeAgo } from "../../../lib/types";

type Access = "off" | "read" | "read_write";

const OPTIONS: readonly { value: Access; label: string }[] = [
  { value: "off", label: "Tắt" },
  { value: "read", label: "Chỉ đọc" },
  { value: "read_write", label: "Đọc và ghi" },
];

const HELP: Record<Access, string> = {
  off: "Agent và ứng dụng này chỉ xem được chỉ số sức khỏe. Bảng, dòng, truy vấn, khóa và phiên bị từ chối.",
  read: "Duyệt dữ liệu, chạy truy vấn chỉ đọc và xem phân tích. Mọi thay đổi bị từ chối.",
  read_write: "Được thay đổi dữ liệu và cấu trúc, chạy bảo trì và hủy phiên. Câu lệnh phá hủy vẫn cần xác nhận.",
};

export default function DatabaseAccess() {
  const { id } = useLocalSearchParams<{ id: string }>();
  const { api } = useAuth();
  const queryClient = useQueryClient();
  const settings = useQuery({
    queryKey: ["db-settings", id],
    queryFn: () => api<DbConsoleSettings>(`${dbBase(id)}/settings`),
  });
  const [access, setAccess] = useState<Access | null>(null);
  const [rows, setRows] = useState<string | null>(null);
  const [timeout, setTimeoutValue] = useState<string | null>(null);
  const current = settings.data;
  const save = useMutation({
    mutationFn: () =>
      api<DbConsoleSettings>(`${dbBase(id)}/settings`, {
        method: "PUT",
        body: JSON.stringify({
          agent_access: access ?? current?.agent_access,
          max_rows: Number(rows ?? current?.max_rows),
          timeout_secs: Number(timeout ?? current?.timeout_secs),
        }),
      }),
    onSuccess: (data) => {
      queryClient.setQueryData(["db-settings", id], data);
      setAccess(null);
      setRows(null);
      setTimeoutValue(null);
    },
  });
  if (!current) {
    return (
      <Screen>
        <ErrorBox error={settings.error} />
        {settings.isLoading ? <Loading /> : null}
      </Screen>
    );
  }
  const level = access ?? (current.agent_access as Access);
  return (
    <Screen>
      <Stack.Screen options={{ title: "Quyền của agent" }} />
      <Card>
        <CardTitle>Agent và ứng dụng iOS được làm gì</CardTitle>
        <Text style={styles.text}>
          Áp dụng cho AI agent qua MCP và cho ứng dụng này, ngoài phạm vi quyền đã duyệt. Người đăng nhập trên web tuân theo vai trò của họ.
        </Text>
        <SegmentedControl<Access> value={level} onChange={setAccess} options={OPTIONS} />
        <Text style={styles.text}>{HELP[level]}</Text>
        <Text style={styles.note}>Từ ứng dụng chỉ có thể hạ quyền; muốn nâng quyền hãy đổi trên web.</Text>
      </Card>
      <Card>
        <CardTitle>Giới hạn truy vấn</CardTitle>
        <Text style={styles.label}>Số dòng mỗi truy vấn (1–5000)</Text>
        <Input value={rows ?? String(current.max_rows)} onChangeText={setRows} keyboardType="numeric" />
        <Text style={styles.label}>Thời gian chờ câu lệnh, giây (1–300)</Text>
        <Input value={timeout ?? String(current.timeout_secs)} onChangeText={setTimeoutValue} keyboardType="numeric" />
        <Row label="Thay đổi lần cuối" value={current.updated_at ? timeAgo(current.updated_at) : "mặc định"} dim />
      </Card>
      <ErrorBox error={save.error} />
      <Button title="Lưu" loading={save.isPending} onPress={() => save.mutate()} />
    </Screen>
  );
}

const styles = StyleSheet.create({
  text: { color: colors.textSoft, fontSize: 13, lineHeight: 19 },
  note: { color: colors.textFaint, fontSize: 12 },
  label: { color: colors.textDim, fontSize: 12, marginTop: 4 },
});
