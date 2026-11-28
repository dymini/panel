import { useMutation, useQuery } from "@tanstack/react-query";
import { Stack, useLocalSearchParams } from "expo-router";
import { useState } from "react";
import { Alert, StyleSheet, Text, View } from "react-native";
import { CodeText, ResultView } from "../../../components/db";
import { Badge, Button, Card, CardTitle, ErrorBox, Input, Screen, SegmentedControl } from "../../../components/ui";
import { ApiError, useAuth } from "../../../lib/auth";
import {
  dbBase,
  engineOf,
  type DbExecuteResponse,
  type DbQueryResponse,
  type DbRedisResponse,
} from "../../../lib/db";
import { colors, spacing } from "../../../lib/theme";
import type { ServiceView } from "../../../lib/types";

type Outcome =
  | { kind: "query"; data: DbQueryResponse }
  | { kind: "execute"; data: DbExecuteResponse }
  | { kind: "redis"; data: DbRedisResponse };

const DBS = ["0", "1", "2", "3"] as const;

export default function DatabaseQuery() {
  const { id, sql: preset } = useLocalSearchParams<{ id: string; sql?: string }>();
  const { api } = useAuth();
  const service = useQuery({
    queryKey: ["service", id],
    queryFn: () => api<ServiceView>(`/api/v1/services/${id}`),
  });
  const isRedis = engineOf(service.data) === "redis";
  const [text, setText] = useState(preset ?? "");
  const [db, setDb] = useState<(typeof DBS)[number]>("0");
  const [outcome, setOutcome] = useState<Outcome | null>(null);

  const post = <T,>(path: string, body: unknown) => api<T>(`${dbBase(id)}${path}`, { method: "POST", body: JSON.stringify(body) });

  const run = useMutation({
    mutationFn: async ({ mode, confirm }: { mode: "read" | "explain" | "write"; confirm?: boolean }): Promise<Outcome> => {
      if (isRedis) {
        const data = await post<DbRedisResponse>(mode === "write" ? "/redis/execute" : "/redis/query", {
          command: text,
          db: Number(db),
          confirm_destructive: confirm ?? false,
        });
        return { kind: "redis", data };
      }
      if (mode === "write") {
        return { kind: "execute", data: await post<DbExecuteResponse>("/execute", { sql: text, confirm_destructive: confirm ?? false }) };
      }
      if (mode === "explain") {
        return { kind: "query", data: await post<DbQueryResponse>("/explain", { sql: text }) };
      }
      return { kind: "query", data: await post<DbQueryResponse>("/query", { sql: text }) };
    },
    onSuccess: setOutcome,
    onError: (error, variables) => {
      if (error instanceof ApiError && error.code === "confirmation_required") {
        Alert.alert("Thay đổi phá hủy", error.message, [
          { text: "Hủy", style: "cancel" },
          { text: "Vẫn chạy", style: "destructive", onPress: () => run.mutate({ ...variables, confirm: true }) },
        ]);
      }
    },
  });

  function apply() {
    Alert.alert("Áp dụng thay đổi", isRedis ? "Chạy lệnh ghi này trên Redis?" : "Chạy các câu lệnh này? Khi có thể, chúng chạy trong một giao dịch.", [
      { text: "Hủy", style: "cancel" },
      { text: "Chạy", style: "destructive", onPress: () => run.mutate({ mode: "write" }) },
    ]);
  }

  const shownError = run.error instanceof ApiError && run.error.code === "confirmation_required" ? null : run.error;

  return (
    <Screen>
      <Stack.Screen options={{ title: isRedis ? "Lệnh Redis" : "Truy vấn SQL" }} />
      <Card>
        <CardTitle>{isRedis ? "Lệnh" : "SQL"}</CardTitle>
        <Input
          value={text}
          onChangeText={setText}
          placeholder={isRedis ? "HGETALL user:1" : "SELECT * FROM orders ORDER BY id DESC LIMIT 20"}
          multiline={!isRedis}
        />
        {isRedis ? (
          <SegmentedControl value={db} onChange={setDb} options={DBS.map((value) => ({ value, label: `db${value}` }))} />
        ) : null}
        <Text style={styles.hint}>
          {isRedis
            ? "“Chạy đọc” chỉ chấp nhận lệnh đọc (GET, HGETALL, SCAN…). Lệnh ghi cần quyền ghi."
            : "“Chạy đọc” dùng phiên chỉ đọc. “Áp dụng” cần quyền ghi; câu lệnh phá hủy sẽ hỏi xác nhận."}
        </Text>
        <View style={styles.actions}>
          <Button title="Chạy đọc" small loading={run.isPending && run.variables?.mode === "read"} disabled={!text.trim()} onPress={() => run.mutate({ mode: "read" })} />
          {!isRedis ? (
            <Button title="Giải thích" small tone="ghost" loading={run.isPending && run.variables?.mode === "explain"} disabled={!text.trim()} onPress={() => run.mutate({ mode: "explain" })} />
          ) : null}
          <Button title="Áp dụng" small tone="danger" loading={run.isPending && run.variables?.mode === "write"} disabled={!text.trim()} onPress={apply} />
        </View>
      </Card>

      <ErrorBox error={shownError} />

      {outcome?.kind === "query" ? (
        <Card>
          <CardTitle>Kết quả · {outcome.data.elapsed_ms} ms</CardTitle>
          <ResultView result={outcome.data.result} />
        </Card>
      ) : null}
      {outcome?.kind === "redis" ? (
        <Card>
          <CardTitle>
            {outcome.data.command} · {outcome.data.elapsed_ms} ms
          </CardTitle>
          <CodeText>{typeof outcome.data.reply === "string" ? outcome.data.reply : JSON.stringify(outcome.data.reply, null, 2)}</CodeText>
        </Card>
      ) : null}
      {outcome?.kind === "execute" ? (
        <Card>
          <CardTitle>Đã áp dụng · {outcome.data.elapsed_ms} ms</CardTitle>
          <Text style={styles.hint}>{outcome.data.transactional ? "Trong một giao dịch." : "Không dùng giao dịch."}</Text>
          {outcome.data.statements.map((statement) => (
            <View key={statement.index} style={styles.statement}>
              <View style={styles.statementHead}>
                <Badge label={statement.kind === "write" ? "ghi" : "đọc"} tone={statement.kind === "write" ? "warn" : "dim"} />
                {statement.tag ? <Text style={styles.tag}>{statement.tag}</Text> : null}
              </View>
              <Text style={styles.statementText} numberOfLines={3}>
                {statement.statement}
              </Text>
              {statement.result ? <ResultView result={statement.result} /> : null}
            </View>
          ))}
        </Card>
      ) : null}
    </Screen>
  );
}

const styles = StyleSheet.create({
  hint: { color: colors.textDim, fontSize: 12, lineHeight: 17 },
  actions: { flexDirection: "row", gap: spacing.sm, flexWrap: "wrap" },
  statement: { gap: 6, paddingTop: spacing.sm, borderTopWidth: StyleSheet.hairlineWidth, borderTopColor: colors.cardBorder },
  statementHead: { flexDirection: "row", alignItems: "center", gap: spacing.sm },
  tag: { color: colors.accent, fontSize: 12, fontWeight: "600" },
  statementText: { color: colors.textSoft, fontSize: 12 },
});
