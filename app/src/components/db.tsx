import { useState } from "react";
import { Pressable, ScrollView, StyleSheet, Text, View } from "react-native";
import type { QueryResult } from "../lib/db";
import { colors, hairline, monoFont, radius, spacing, tapHaptic } from "../lib/theme";

const SHOWN = 100;

/**
 * Query rows for a phone screen: a horizontally scrolling table for a few
 * columns, or one card per row when the table is wide.
 */
export function ResultView({ result }: { result: QueryResult }) {
  const [asCards, setAsCards] = useState(result.columns.length > 3);
  if (result.columns.length === 0) {
    return <Text style={styles.dim}>Không có dòng nào.</Text>;
  }
  const rows = result.rows.slice(0, SHOWN);
  return (
    <View style={{ gap: spacing.sm }}>
      <View style={styles.toolbar}>
        <Text style={styles.dim}>
          {result.rows.length} dòng{result.truncated ? " · còn nữa" : ""}
        </Text>
        <Pressable
          onPress={() => {
            tapHaptic("select");
            setAsCards(!asCards);
          }}
        >
          <Text style={styles.toggle}>{asCards ? "Xem dạng bảng" : "Xem dạng thẻ"}</Text>
        </Pressable>
      </View>
      {asCards ? (
        rows.map((row, rowIndex) => (
          <View key={rowIndex} style={styles.record}>
            {result.columns.map((column, index) => (
              <View key={`${column}-${index}`} style={styles.field}>
                <Text style={styles.column} numberOfLines={1}>
                  {column}
                </Text>
                <Text style={[styles.value, row[index] == null && styles.null]} selectable>
                  {row[index] ?? "NULL"}
                </Text>
              </View>
            ))}
          </View>
        ))
      ) : (
        <ScrollView horizontal showsHorizontalScrollIndicator={false}>
          <View>
            <View style={[styles.tr, styles.thead]}>
              {result.columns.map((column, index) => (
                <Text key={`${column}-${index}`} style={[styles.cell, styles.th]} numberOfLines={1}>
                  {column}
                </Text>
              ))}
            </View>
            {rows.map((row, rowIndex) => (
              <View key={rowIndex} style={styles.tr}>
                {row.map((value, index) => (
                  <Text key={index} style={[styles.cell, value == null && styles.null]} numberOfLines={3} selectable>
                    {value ?? "NULL"}
                  </Text>
                ))}
              </View>
            ))}
          </View>
        </ScrollView>
      )}
      {result.rows.length > SHOWN ? <Text style={styles.dim}>Chỉ hiển thị {SHOWN} dòng đầu.</Text> : null}
    </View>
  );
}

export function CodeText({ children }: { children: string }) {
  return (
    <View style={styles.code}>
      <Text style={styles.codeText} selectable>
        {children}
      </Text>
    </View>
  );
}

const styles = StyleSheet.create({
  toolbar: { flexDirection: "row", justifyContent: "space-between", alignItems: "center", gap: spacing.md, paddingRight: 2 },
  dim: { color: colors.textDim, fontSize: 13 },
  toggle: { color: colors.accent, fontSize: 13, fontWeight: "600", flexShrink: 0 },
  record: {
    borderRadius: radius.md,
    borderWidth: hairline,
    borderColor: colors.cardBorderStrong,
    backgroundColor: colors.bgElevated,
    padding: spacing.md,
    gap: 6,
  },
  field: { gap: 1 },
  column: { color: colors.textFaint, fontSize: 11, fontWeight: "600", textTransform: "uppercase", letterSpacing: 0.4 },
  value: { color: colors.text, fontSize: 13, fontFamily: monoFont },
  null: { color: colors.textFaint, fontStyle: "italic" },
  tr: { flexDirection: "row", borderBottomWidth: hairline, borderBottomColor: colors.cardBorder },
  thead: { backgroundColor: colors.bgElevated },
  cell: { width: 140, paddingVertical: 8, paddingHorizontal: 8, color: colors.text, fontSize: 12, fontFamily: monoFont },
  th: { color: colors.textDim, fontWeight: "600" },
  code: { backgroundColor: colors.bgElevated, borderRadius: radius.sm, borderWidth: hairline, borderColor: colors.cardBorderStrong, padding: spacing.md },
  codeText: { color: colors.textSoft, fontFamily: monoFont, fontSize: 12, lineHeight: 18 },
});
