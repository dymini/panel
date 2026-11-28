//! Parsing what the database clients print.
//!
//! - `psql --csv` with NULL printed as [`PSQL_NULL`], so an empty string and
//!   NULL stay distinct.
//! - `mysql --xml` / `mariadb --xml`, which marks NULL with `xsi:nil`.
//! - `redis-cli --json`, which prints error replies as `error:"…"`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// What psql prints for NULL. Control characters never appear in CSV output
/// otherwise, so this cannot collide with a real value.
pub const PSQL_NULL: &str = "\u{1}N\u{1}";

/// Rows returned by a statement. Every value is text or `null`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    /// More rows existed than were returned.
    pub truncated: bool,
}

impl QueryResult {
    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// Value of `column` in `row`, if both exist and it is not NULL.
    pub fn get(&self, row: usize, column: &str) -> Option<&str> {
        let index = self.columns.iter().position(|name| name == column)?;
        self.rows.get(row)?.get(index)?.as_deref()
    }

    /// Rows as `column -> value` maps.
    pub fn records(&self) -> Vec<BTreeMap<&str, Option<&str>>> {
        self.rows
            .iter()
            .map(|row| {
                self.columns
                    .iter()
                    .map(String::as_str)
                    .zip(row.iter().map(Option::as_deref))
                    .collect()
            })
            .collect()
    }

    /// First two columns as a `key -> value` map (key/value style queries).
    pub fn pairs(&self) -> BTreeMap<String, String> {
        self.rows
            .iter()
            .filter_map(|row| match (row.first(), row.get(1)) {
                (Some(Some(key)), Some(Some(value))) => Some((key.clone(), value.clone())),
                _ => None,
            })
            .collect()
    }

    fn cap(mut self, max_rows: usize) -> Self {
        if self.rows.len() > max_rows {
            self.rows.truncate(max_rows);
            self.truncated = true;
        }
        self
    }
}

/// RFC 4180 records. Quoted fields may contain separators, quotes, and newlines.
pub fn parse_csv(text: &str) -> Vec<Vec<String>> {
    let mut records = Vec::new();
    let mut record = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut started = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    field.push('"');
                    chars.next();
                } else {
                    quoted = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' => {
                quoted = true;
                started = true;
            }
            ',' => {
                record.push(std::mem::take(&mut field));
                started = true;
            }
            '\r' if chars.peek() == Some(&'\n') => {}
            '\n' => {
                record.push(std::mem::take(&mut field));
                records.push(std::mem::take(&mut record));
                started = false;
            }
            _ => {
                field.push(c);
                started = true;
            }
        }
    }
    if started || !field.is_empty() || !record.is_empty() {
        record.push(field);
        records.push(record);
    }
    records
}

/// A `psql --csv` table (header line plus rows).
pub fn psql_table(text: &str, max_rows: usize) -> QueryResult {
    let mut records = parse_csv(text).into_iter();
    let columns = records.next().unwrap_or_default();
    let rows = records
        .map(|record| {
            record
                .into_iter()
                .map(|value| (value != PSQL_NULL).then_some(value))
                .collect()
        })
        .collect();
    QueryResult {
        columns,
        rows,
        truncated: false,
    }
    .cap(max_rows)
}

/// `true` for psql command tags such as `INSERT 0 2`, `CREATE INDEX`, `DO`.
pub fn is_command_tag(line: &str) -> bool {
    let mut seen_word = false;
    let mut seen_number = false;
    for part in line.split(' ') {
        if !part.is_empty() && part.bytes().all(|b| b.is_ascii_uppercase()) && !seen_number {
            seen_word = true;
        } else if !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()) && seen_word {
            seen_number = true;
        } else {
            return false;
        }
    }
    seen_word
}

/// The marker echoed between statements of one psql run.
pub fn psql_marker(nonce: &str, index: usize) -> String {
    format!("@@dymini:{nonce}:{index}")
}

/// Cut psql output into the parts before each marker. Output after the last
/// marker (from a statement that failed) is dropped.
pub fn split_marked(output: &str, nonce: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut expected = 0;
    for line in output.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\n', '\r']);
        if bare == psql_marker(nonce, expected) {
            parts.push(std::mem::take(&mut current));
            expected += 1;
        } else {
            current.push_str(line);
        }
    }
    parts
}

/// Result of one statement in a write script.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatementOutput {
    /// Command tag (`UPDATE 3`) or, for MySQL, `affected rows: N`.
    pub tag: Option<String>,
    pub result: Option<QueryResult>,
}

/// Parse a psql segment. Write statements end with a command tag, sometimes
/// after `RETURNING` rows; reads are a table.
pub fn psql_segment(segment: &str, is_read: bool, max_rows: usize) -> StatementOutput {
    let trimmed = segment.trim_end_matches(['\n', '\r']);
    if trimmed.is_empty() {
        return StatementOutput::default();
    }
    if is_read {
        return StatementOutput {
            tag: None,
            result: Some(psql_table(trimmed, max_rows)),
        };
    }
    let (body, last) = match trimmed.rfind('\n') {
        Some(at) => (&trimmed[..at], &trimmed[at + 1..]),
        None => ("", trimmed),
    };
    if is_command_tag(last) {
        StatementOutput {
            tag: Some(last.to_owned()),
            result: (!body.is_empty()).then(|| psql_table(body, max_rows)),
        }
    } else {
        StatementOutput {
            tag: None,
            result: Some(psql_table(trimmed, max_rows)),
        }
    }
}

/// Result sets printed by `mysql --xml`, in order. Empty result sets have no
/// columns because the client does not print them.
pub fn mysql_xml(text: &str, max_rows: usize) -> Vec<QueryResult> {
    let mut sets = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("<resultset") {
        rest = &rest[start..];
        let Some(open_end) = rest.find('>') else {
            break;
        };
        let self_closing = rest[..open_end].ends_with('/');
        rest = &rest[open_end + 1..];
        let (body, after) = if self_closing {
            ("", rest)
        } else {
            match rest.find("</resultset>") {
                Some(end) => (&rest[..end], &rest[end + "</resultset>".len()..]),
                None => (rest, ""),
            }
        };
        sets.push(parse_resultset(body).cap(max_rows));
        rest = after;
    }
    sets
}

fn parse_resultset(body: &str) -> QueryResult {
    let mut result = QueryResult::default();
    let mut rest = body;
    while let Some(start) = rest.find("<row>") {
        rest = &rest[start + "<row>".len()..];
        let end = rest.find("</row>").unwrap_or(rest.len());
        let row_body = &rest[..end];
        rest = &rest[(end + "</row>".len()).min(rest.len())..];
        let mut names = Vec::new();
        let mut values = Vec::new();
        let mut fields = row_body;
        while let Some(at) = fields.find("<field name=\"") {
            fields = &fields[at + "<field name=\"".len()..];
            let Some(name_end) = fields.find('"') else {
                break;
            };
            names.push(xml_unescape(&fields[..name_end]));
            fields = &fields[name_end + 1..];
            let Some(tag_end) = fields.find('>') else {
                break;
            };
            let attributes = &fields[..tag_end];
            if attributes.trim_end().ends_with('/') {
                values.push(None);
                fields = &fields[tag_end + 1..];
                continue;
            }
            fields = &fields[tag_end + 1..];
            let close = fields.find("</field>").unwrap_or(fields.len());
            values.push(Some(xml_unescape(&fields[..close])));
            fields = &fields[(close + "</field>".len()).min(fields.len())..];
        }
        if result.columns.is_empty() {
            result.columns = names;
        }
        result.rows.push(values);
    }
    result
}

fn xml_unescape(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let Some(end) = rest.find(';') else {
            break;
        };
        let entity = &rest[1..end];
        let decoded = match entity {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|dec| dec.parse().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// `ERROR 1146 (42S02) at line 1: Table 'app.t' doesn't exist` → the message
/// with its code, without the line of our generated script.
pub fn mysql_error(stderr: &str) -> String {
    let line = stderr
        .lines()
        .find(|line| line.starts_with("ERROR"))
        .unwrap_or_else(|| stderr.trim());
    match (line.find(" at line "), line.find(": ")) {
        (Some(at), Some(colon)) if at < colon => {
            format!("{}{}", &line[..at], &line[colon..])
        }
        _ => line.to_owned(),
    }
}

/// psql's error text without the `psql:` prefix of `-c` runs.
pub fn psql_error(stderr: &str) -> String {
    let text = stderr.trim();
    let start = text.find("ERROR:").or_else(|| text.find("FATAL:"));
    let text = start.map_or(text, |at| &text[at..]);
    text.lines()
        .filter(|line| !line.starts_with("NOTICE:"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A `redis-cli --json` reply. `Err` holds a Redis error reply.
pub fn redis_reply(output: &str) -> Result<serde_json::Value, String> {
    let text = output.trim_end_matches(['\n', '\r']);
    if let Some(error) = text.strip_prefix("error:") {
        let message = serde_json::from_str::<String>(error).unwrap_or_else(|_| error.to_owned());
        return Err(message);
    }
    if text.starts_with("(error)") {
        return Err(text.trim_start_matches("(error)").trim().to_owned());
    }
    Ok(serde_json::from_str(text).unwrap_or_else(|_| serde_json::Value::String(text.to_owned())))
}

/// `INFO` output as `field -> value`.
pub fn redis_info(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

/// `keys=6,expires=0,avg_ttl=0` → map.
pub fn redis_info_fields(value: &str) -> BTreeMap<String, String> {
    value
        .split(',')
        .filter_map(|part| part.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_keeps_quotes_newlines_and_nulls() {
        let text = format!(
            "id,name,note\n1,\"a,b\",x\n2,,{PSQL_NULL}\n3,\"multi\nline \"\"q\"\"\", lead\n"
        );
        let table = psql_table(&text, 10);
        assert_eq!(table.columns, ["id", "name", "note"]);
        assert_eq!(table.rows.len(), 3);
        assert_eq!(
            table.rows[1],
            vec![Some("2".into()), Some(String::new()), None]
        );
        assert_eq!(table.rows[2][1].as_deref(), Some("multi\nline \"q\""));
        assert_eq!(table.rows[2][2].as_deref(), Some(" lead"));
        let capped = psql_table(&text, 2);
        assert!(capped.truncated);
        assert_eq!(capped.rows.len(), 2);
    }

    #[test]
    fn header_only_table_has_no_rows() {
        let table = psql_table("x\n", 10);
        assert_eq!(table.columns, ["x"]);
        assert!(table.rows.is_empty());
    }

    #[test]
    fn segments_follow_markers() {
        let nonce = "abc";
        let output = format!(
            "BEGIN\n{}\nid\n10\n11\nINSERT 0 2\n{}\nx\n{}\nDELETE 2\n{}\nCOMMIT\n",
            psql_marker(nonce, 0),
            psql_marker(nonce, 1),
            psql_marker(nonce, 2),
            psql_marker(nonce, 3)
        );
        let parts = split_marked(&output, nonce);
        assert_eq!(parts.len(), 4);
        let insert = psql_segment(&parts[1], false, 10);
        assert_eq!(insert.tag.as_deref(), Some("INSERT 0 2"));
        assert_eq!(insert.result.unwrap().rows.len(), 2);
        let select = psql_segment(&parts[2], true, 10);
        assert_eq!(select.result.unwrap().columns, ["x"]);
        let delete = psql_segment(&parts[3], false, 10);
        assert_eq!(delete.tag.as_deref(), Some("DELETE 2"));
        assert!(delete.result.is_none());
    }

    #[test]
    fn command_tags() {
        for tag in [
            "INSERT 0 2",
            "CREATE INDEX",
            "DO",
            "ALTER TABLE",
            "SELECT 5",
        ] {
            assert!(is_command_tag(tag), "{tag}");
        }
        for line in ["id,name", "x", "QUERY PLAN extra 1 A", "", "Seq Scan"] {
            assert!(!is_command_tag(line), "{line}");
        }
    }

    #[test]
    fn mysql_xml_sets_nulls_and_entities() {
        let text = "<?xml version=\"1.0\"?>\n\n<resultset statement=\"SELECT * FROM t\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\">\n  <row>\n\t<field name=\"id\">1</field>\n\t<field name=\"name\">a&lt;b&gt;&amp;&quot;c</field>\n\t<field name=\"note\" xsi:nil=\"true\" />\n  </row>\n\n  <row>\n\t<field name=\"id\">2</field>\n\t<field name=\"name\"></field>\n\t<field name=\"note\">multi\nline</field>\n  </row>\n</resultset>\n<?xml version=\"1.0\"?>\n\n<resultset statement=\"SELECT 1 FROM t WHERE false \" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"></resultset>\n";
        let sets = mysql_xml(text, 10);
        assert_eq!(sets.len(), 2);
        assert_eq!(sets[0].columns, ["id", "name", "note"]);
        assert_eq!(sets[0].rows[0][1].as_deref(), Some("a<b>&\"c"));
        assert_eq!(sets[0].rows[0][2], None);
        assert_eq!(sets[0].rows[1][1].as_deref(), Some(""));
        assert_eq!(sets[0].rows[1][2].as_deref(), Some("multi\nline"));
        assert!(sets[1].rows.is_empty());
        assert!(mysql_xml(text, 1)[0].truncated);
    }

    #[test]
    fn mysql_errors_drop_the_script_line() {
        assert_eq!(
            mysql_error("ERROR 1146 (42S02) at line 1: Table 'app.nope' doesn't exist\n"),
            "ERROR 1146 (42S02): Table 'app.nope' doesn't exist"
        );
    }

    #[test]
    fn psql_errors_drop_prefixes_and_notices() {
        assert_eq!(
            psql_error("NOTICE:  x\npsql:<stdin>:1: ERROR:  relation \"nope\" does not exist\nLINE 1: SELECT"),
            "ERROR:  relation \"nope\" does not exist\nLINE 1: SELECT"
        );
    }

    #[test]
    fn redis_replies() {
        assert_eq!(redis_reply("{\"a\":\"1\"}\n").unwrap()["a"], "1");
        assert_eq!(redis_reply("null\n").unwrap(), serde_json::Value::Null);
        assert_eq!(
            redis_reply("error:\"ERR unknown command\"\n").unwrap_err(),
            "ERR unknown command"
        );
        assert_eq!(
            redis_reply("# Keyspace\r\ndb0:keys=1\r\n").unwrap(),
            serde_json::Value::String("# Keyspace\r\ndb0:keys=1".into())
        );
        let info = redis_info(
            "# Server\r\nredis_version:7.4.1\r\n\r\n# Keyspace\r\ndb0:keys=6,expires=1\r\n",
        );
        assert_eq!(info["redis_version"], "7.4.1");
        assert_eq!(redis_info_fields(&info["db0"])["expires"], "1");
    }
}
