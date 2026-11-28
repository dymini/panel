import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Stack, useLocalSearchParams } from "expo-router";
import { Alert, StyleSheet, Text, View } from "react-native";
import { Badge, Button, Card, Empty, ErrorBox, Loading, Screen } from "../../../components/ui";
import { useAuth } from "../../../lib/auth";
import { dbBase, formatSeconds, type DbSession } from "../../../lib/db";
import { colors, monoFont, spacing, statusTone } from "../../../lib/theme";

export default function DatabaseSessions() {
  const { id } = useLocalSearchParams<{ id: string }>();
  const { api } = useAuth();
  const queryClient = useQueryClient();
  const sessions = useQuery({
    queryKey: ["db-sessions", id],
    queryFn: () => api<DbSession[]>(`${dbBase(id)}/activity`),
    refetchInterval: 5000,
  });
  const cancel = useMutation({
    mutationFn: ({ session, terminate }: { session: string; terminate: boolean }) =>
      api(`${dbBase(id)}/activity/${encodeURIComponent(session)}/cancel`, { method: "POST", body: JSON.stringify({ terminate }) }),
    onSuccess: () => queryClient.invalidateQueries({ queryKey: ["db-sessions", id] }),
  });
  function confirm(session: DbSession, terminate: boolean) {
    Alert.alert(
      terminate ? "Đóng phiên" : "Hủy câu lệnh",
      terminate ? `Đóng hẳn phiên ${session.id}? Client sẽ mất kết nối.` : `Hủy câu lệnh đang chạy của phiên ${session.id}?`,
      [
        { text: "Không", style: "cancel" },
        { text: terminate ? "Đóng phiên" : "Hủy câu lệnh", style: "destructive", onPress: () => cancel.mutate({ session: session.id, terminate }) },
      ],
    );
  }
  return (
    <Screen refreshing={sessions.isRefetching} onRefresh={() => sessions.refetch()}>
      <Stack.Screen options={{ title: "Phiên kết nối" }} />
      <ErrorBox error={sessions.error ?? cancel.error} />
      {sessions.isLoading ? <Loading /> : null}
      {sessions.data && sessions.data.length === 0 ? <Empty text="Không có phiên nào khác." /> : null}
      {sessions.data?.map((session) => (
        <Card key={session.id}>
          <View style={styles.head}>
            <Text style={styles.id}>#{session.id}</Text>
            {session.state ? <Badge label={session.state} tone={statusTone(session.state)} /> : null}
            <Text style={styles.duration}>{session.duration_secs != null ? formatSeconds(session.duration_secs) : ""}</Text>
          </View>
          <Text style={styles.meta}>{[session.user_name, session.database, session.client].filter(Boolean).join(" · ")}</Text>
          {session.blocked_by ? <Text style={styles.blocked}>Bị chặn bởi {session.blocked_by}</Text> : null}
          {session.query ? (
            <Text style={styles.query} numberOfLines={4}>
              {session.query}
            </Text>
          ) : null}
          <View style={styles.actions}>
            <Button title="Hủy câu lệnh" small tone="ghost" onPress={() => confirm(session, false)} />
            <Button title="Đóng phiên" small tone="danger" onPress={() => confirm(session, true)} />
          </View>
        </Card>
      ))}
    </Screen>
  );
}

const styles = StyleSheet.create({
  head: { flexDirection: "row", alignItems: "center", gap: spacing.sm },
  id: { color: colors.text, fontFamily: monoFont, fontSize: 14, fontWeight: "600" },
  duration: { color: colors.textDim, fontSize: 13, marginLeft: "auto" },
  meta: { color: colors.textDim, fontSize: 12 },
  blocked: { color: colors.danger, fontSize: 12 },
  query: { color: colors.textSoft, fontFamily: monoFont, fontSize: 11 },
  actions: { flexDirection: "row", gap: spacing.sm },
});
