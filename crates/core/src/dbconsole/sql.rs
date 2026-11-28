//! SQL splitting and classification for the database console.
//!
//! The console never interpolates user SQL into a shell. Statements are
//! passed as argv to the database's own client (`psql -c`, `mysql -e`)
//! inside the container. That client still understands a few local commands
//! (`\!`, `system`, `source`, `pager`, …) that would run programs or touch
//! files, so this module rejects them before anything is sent, and it splits a
//! script into statements so each one can be checked and reported on its own.
//!
//! Read-only requests are enforced twice: here by statement kind, and by the
//! database itself (a read-only session or transaction).

use crate::Error;

/// Bytes accepted in one request.
pub const MAX_SQL_BYTES: usize = 100_000;
/// Statements accepted in one execute request.
pub const MAX_STATEMENTS: usize = 100;
const PREVIEW_CHARS: usize = 240;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlDialect {
    Postgres,
    Mysql,
}

/// Whether a statement only reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatementKind {
    Read,
    Write,
}

impl StatementKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Word {
    /// Upper-cased for bare words, verbatim for quoted identifiers.
    text: String,
    depth: u16,
    quoted: bool,
}

/// One statement of a script, ready to hand to the client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlStatement {
    /// What is sent: comments removed (optimizer hints and MySQL executable
    /// comments kept), line breaks outside literals folded to spaces, no
    /// trailing semicolon.
    pub text: String,
    /// Single-line form with every string literal replaced by `'?'`, safe for
    /// the audit log.
    pub preview: String,
    words: Vec<Word>,
}

/// Statements recognised by the `mysql`/`mariadb` client itself. Sent as the
/// first word of a statement they run programs, read or write files, or change
/// how the rest of the input is parsed.
const MYSQL_CLIENT_COMMANDS: &[&str] = &[
    "CHARSET",
    "CLEAR",
    "CONNECT",
    "DELIMITER",
    "EDIT",
    "EGO",
    "EXIT",
    "GO",
    "HELP",
    "NOPAGER",
    "NOTEE",
    "NOWARNING",
    "PAGER",
    "PRINT",
    "PROMPT",
    "QUERY_ATTRIBUTES",
    "QUIT",
    "REHASH",
    "RESETCONNECTION",
    "SOURCE",
    "SSL_SESSION_DATA_PRINT",
    "STATUS",
    "SYSTEM",
    "TEE",
    "USE",
    "WARNINGS",
];

/// Functions and catalogs that reach the container's files, the network, or
/// password hashes. Refused in every mode: the console manages data, not the
/// machine.
const PG_ALWAYS_DENIED: &[&str] = &[
    "pg_read_file",
    "pg_read_binary_file",
    "pg_ls_dir",
    "pg_stat_file",
    "pg_file_write",
    "pg_file_rename",
    "pg_file_unlink",
    "lo_import",
    "lo_export",
    "dblink",
    "dblink_connect",
    "dblink_connect_u",
    "dblink_exec",
    "dblink_send_query",
];

/// Functions with side effects that a read-only transaction does not stop.
const PG_READ_DENIED: &[&str] = &[
    "pg_authid",
    "pg_shadow",
    "pg_terminate_backend",
    "pg_cancel_backend",
    "pg_reload_conf",
    "pg_rotate_logfile",
    "pg_promote",
    "pg_switch_wal",
    "pg_create_restore_point",
    "pg_log_backend_memory_contexts",
    "pg_advisory_lock",
    "pg_advisory_xact_lock",
    "pg_advisory_lock_shared",
    "pg_try_advisory_lock",
    "set_config",
];

const PG_ALTER_SYSTEM_DENIED: &[&str] = &[
    "archive_command",
    "archive_library",
    "restore_command",
    "archive_cleanup_command",
    "recovery_end_command",
    "ssl_passphrase_command",
    "shared_preload_libraries",
    "local_preload_libraries",
    "session_preload_libraries",
    "dynamic_library_path",
];

fn invalid(message: impl Into<String>) -> Error {
    Error::Validation(message.into())
}

#[derive(Default)]
struct Builder {
    text: String,
    preview: String,
    words: Vec<Word>,
    pending_space: bool,
}

impl Builder {
    fn space(&mut self) {
        self.pending_space = true;
    }

    fn flush_space(&mut self) {
        if self.pending_space {
            if !self.text.is_empty() {
                self.text.push(' ');
                self.preview.push(' ');
            }
            self.pending_space = false;
        }
    }

    fn push_code(&mut self, value: &str) {
        self.flush_space();
        self.text.push_str(value);
        self.preview.push_str(value);
    }

    fn push_literal(&mut self, value: &str) {
        self.flush_space();
        self.text.push_str(value);
        self.preview.push_str("'?'");
    }

    fn push_word(&mut self, raw: &str, depth: u16, quoted: bool, verbatim: &str) {
        self.flush_space();
        self.text.push_str(verbatim);
        self.preview.push_str(verbatim);
        self.words.push(Word {
            text: if quoted {
                raw.to_owned()
            } else {
                raw.to_ascii_uppercase()
            },
            depth,
            quoted,
        });
    }

    fn last_word_is(&self, value: &str) -> bool {
        self.words
            .last()
            .is_some_and(|word| !word.quoted && word.text == value)
    }

    fn is_routine_definition(&self) -> bool {
        let mut words = self.words.iter().filter(|word| !word.quoted);
        if words.next().map(|word| word.text.as_str()) != Some("CREATE") {
            return false;
        }
        words.take(6).any(|word| {
            matches!(
                word.text.as_str(),
                "FUNCTION" | "PROCEDURE" | "TRIGGER" | "EVENT"
            )
        })
    }

    fn finish(self) -> Option<SqlStatement> {
        let text = self.text.trim().to_owned();
        if self.words.is_empty() || text.is_empty() {
            return None;
        }
        let mut preview: String = self.preview.trim().to_owned();
        if preview.chars().count() > PREVIEW_CHARS {
            preview = preview.chars().take(PREVIEW_CHARS).collect::<String>() + "…";
        }
        Some(SqlStatement {
            text,
            preview,
            words: self.words,
        })
    }
}

fn is_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

fn peek_word(chars: &[char], mut index: usize) -> String {
    while index < chars.len() && chars[index].is_whitespace() {
        index += 1;
    }
    let start = index;
    while index < chars.len() && is_ident_char(chars[index]) {
        index += 1;
    }
    chars[start..index]
        .iter()
        .collect::<String>()
        .to_ascii_uppercase()
}

/// `$tag$` starting at `index`, or `None` when `$` is not a dollar quote.
fn dollar_tag(chars: &[char], index: usize) -> Option<String> {
    let mut end = index + 1;
    while end < chars.len() && chars[end] != '$' {
        let c = chars[end];
        let ok = if end == index + 1 {
            is_ident_start(c)
        } else {
            c.is_alphanumeric() || c == '_'
        };
        if !ok {
            return None;
        }
        end += 1;
    }
    (end < chars.len()).then(|| chars[index..=end].iter().collect())
}

/// Split a script into statements and refuse client-side commands.
pub fn split_sql(sql: &str, dialect: SqlDialect) -> Result<Vec<SqlStatement>, Error> {
    if sql.len() > MAX_SQL_BYTES {
        return Err(invalid(format!(
            "SQL is {} bytes; send at most {MAX_SQL_BYTES} bytes per request.",
            sql.len()
        )));
    }
    if sql.contains('\0') {
        return Err(invalid("SQL cannot contain NUL characters."));
    }
    let chars: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut current = Builder::default();
    let mut depth: u16 = 0;
    let mut block: i32 = 0;
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        let next = chars.get(index + 1).copied();
        match c {
            '-' if next == Some('-')
                && (dialect == SqlDialect::Postgres
                    || chars.get(index + 2).is_none_or(|c| c.is_whitespace())) =>
            {
                while index < chars.len() && chars[index] != '\n' {
                    index += 1;
                }
                current.space();
                continue;
            }
            '#' if dialect == SqlDialect::Mysql => {
                while index < chars.len() && chars[index] != '\n' {
                    index += 1;
                }
                current.space();
                continue;
            }
            '/' if next == Some('*') => {
                let keep = matches!(chars.get(index + 2), Some('!') | Some('+'));
                let start = index;
                let mut nesting = 0;
                let mut end = None;
                let mut cursor = index;
                while cursor + 1 < chars.len() {
                    if chars[cursor] == '/' && chars[cursor + 1] == '*' {
                        nesting += 1;
                        cursor += 2;
                        if dialect == SqlDialect::Mysql && nesting > 1 {
                            nesting = 1;
                        }
                        continue;
                    }
                    if chars[cursor] == '*' && chars[cursor + 1] == '/' {
                        nesting -= 1;
                        cursor += 2;
                        if nesting == 0 {
                            end = Some(cursor);
                            break;
                        }
                        continue;
                    }
                    cursor += 1;
                }
                let Some(end) = end else {
                    return Err(invalid("A /* comment is not closed with */."));
                };
                if keep {
                    let body: String = chars[start..end].iter().collect();
                    if body.contains('\\') {
                        return Err(invalid(
                            "Backslashes are only allowed inside string literals.",
                        ));
                    }
                    current.push_code(&body.replace(['\n', '\r'], " "));
                } else {
                    current.space();
                }
                index = end;
                continue;
            }
            '\'' => {
                let backslash = dialect == SqlDialect::Mysql
                    || (index > 0
                        && matches!(chars[index - 1], 'E' | 'e')
                        && (index < 2 || !is_ident_char(chars[index - 2])));
                let end = quoted_end(&chars, index, '\'', backslash)
                    .ok_or_else(|| invalid("A string literal is not closed with '."))?;
                let literal: String = chars[index..end].iter().collect();
                current.push_literal(&literal);
                index = end;
                continue;
            }
            '"' => {
                let backslash = dialect == SqlDialect::Mysql;
                let end = quoted_end(&chars, index, '"', backslash)
                    .ok_or_else(|| invalid("A double-quoted name or string is not closed."))?;
                let literal: String = chars[index..end].iter().collect();
                if dialect == SqlDialect::Postgres {
                    let inner = literal[1..literal.len() - 1].replace("\"\"", "\"");
                    current.push_word(&inner, depth, true, &literal);
                } else {
                    current.push_literal(&literal);
                }
                index = end;
                continue;
            }
            '`' if dialect == SqlDialect::Mysql => {
                let end = quoted_end(&chars, index, '`', false)
                    .ok_or_else(|| invalid("A `quoted` name is not closed."))?;
                let literal: String = chars[index..end].iter().collect();
                let inner = literal[1..literal.len() - 1].replace("``", "`");
                current.push_word(&inner, depth, true, &literal);
                index = end;
                continue;
            }
            '$' if dialect == SqlDialect::Postgres => {
                if let Some(tag) = dollar_tag(&chars, index) {
                    let body_start = index + tag.chars().count();
                    let rest: String = chars[body_start..].iter().collect();
                    let Some(offset) = rest.find(&tag) else {
                        return Err(invalid(format!("A {tag} quoted string is not closed.")));
                    };
                    let end = body_start + rest[..offset].chars().count() + tag.chars().count();
                    let literal: String = chars[index..end].iter().collect();
                    current.push_literal(&literal);
                    index = end;
                    continue;
                }
                current.push_code("$");
            }
            '\\' => {
                return Err(invalid(
                    "Backslash commands (\\d, \\!, \\copy, …) are client features and are not allowed; backslashes are only accepted inside string literals.",
                ));
            }
            ';' if depth == 0 && block <= 0 => {
                if let Some(statement) = std::mem::take(&mut current).finish() {
                    out.push(statement);
                }
                block = 0;
            }
            '(' => {
                depth = depth.saturating_add(1);
                current.push_code("(");
            }
            ')' => {
                depth = depth.saturating_sub(1);
                current.push_code(")");
            }
            c if c.is_whitespace() => current.space(),
            c if is_ident_start(c) => {
                let start = index;
                while index < chars.len() && is_ident_char(chars[index]) {
                    index += 1;
                }
                let raw: String = chars[start..index].iter().collect();
                let upper = raw.to_ascii_uppercase();
                if current.is_routine_definition() || block > 0 {
                    match upper.as_str() {
                        "ATOMIC"
                            if dialect == SqlDialect::Postgres && current.last_word_is("BEGIN") =>
                        {
                            block += 1
                        }
                        "BEGIN" if dialect == SqlDialect::Mysql => block += 1,
                        "CASE" if block > 0 && !current.last_word_is("END") => block += 1,
                        "END" if block > 0 => {
                            let following = peek_word(&chars, index);
                            if !matches!(following.as_str(), "IF" | "LOOP" | "WHILE" | "REPEAT") {
                                block -= 1;
                            }
                        }
                        _ => {}
                    }
                }
                current.push_word(&raw, depth, false, &raw);
                continue;
            }
            other => {
                let mut buffer = [0u8; 4];
                current.push_code(other.encode_utf8(&mut buffer));
            }
        }
        index += 1;
    }
    if block > 0 {
        return Err(invalid(
            "A BEGIN … END block is not closed; check that every BEGIN has a matching END.",
        ));
    }
    if let Some(statement) = current.finish() {
        out.push(statement);
    }
    if out.is_empty() {
        return Err(invalid("The SQL contains no statement."));
    }
    if out.len() > MAX_STATEMENTS {
        return Err(invalid(format!(
            "The script has {} statements; send at most {MAX_STATEMENTS} per request.",
            out.len()
        )));
    }
    for statement in &out {
        statement.check_allowed(dialect)?;
    }
    Ok(out)
}

/// Index just past the closing quote.
fn quoted_end(chars: &[char], start: usize, quote: char, backslash: bool) -> Option<usize> {
    let mut index = start + 1;
    while index < chars.len() {
        let c = chars[index];
        if backslash && c == '\\' {
            index += 2;
            continue;
        }
        if c == quote {
            if chars.get(index + 1) == Some(&quote) {
                index += 2;
                continue;
            }
            return Some(index + 1);
        }
        index += 1;
    }
    None
}

impl SqlStatement {
    fn bare(&self) -> impl Iterator<Item = &Word> {
        self.words.iter().filter(|word| !word.quoted)
    }

    fn top(&self) -> impl Iterator<Item = &str> {
        self.bare()
            .filter(|word| word.depth == 0)
            .map(|word| word.text.as_str())
    }

    /// First keyword, upper-cased.
    pub fn first_word(&self) -> &str {
        self.bare().next().map_or("", |word| word.text.as_str())
    }

    fn has(&self, value: &str) -> bool {
        self.bare().any(|word| word.text == value)
    }

    fn has_top(&self, value: &str) -> bool {
        self.top().any(|word| word == value)
    }

    fn mentions(&self, names: &[&str]) -> Option<String> {
        self.words.iter().find_map(|word| {
            let lower = word.text.to_ascii_lowercase();
            names.contains(&lower.as_str()).then_some(lower)
        })
    }

    fn second_word(&self) -> &str {
        self.bare().nth(1).map_or("", |word| word.text.as_str())
    }

    fn check_allowed(&self, dialect: SqlDialect) -> Result<(), Error> {
        let first = self.first_word();
        match dialect {
            SqlDialect::Postgres => {
                if first == "COPY" {
                    return Err(invalid(
                        "COPY reads or writes files and programs on the database server and is not available here; use SELECT to read rows and INSERT to add them.",
                    ));
                }
                if let Some(name) = self.mentions(PG_ALWAYS_DENIED) {
                    return Err(invalid(format!(
                        "{name} touches the database container's files or network and is not available in the console."
                    )));
                }
                if first == "ALTER" && self.second_word() == "SYSTEM" {
                    if let Some(name) = self.mentions(PG_ALTER_SYSTEM_DENIED) {
                        return Err(invalid(format!(
                            "ALTER SYSTEM cannot change {name}: it would run programs or load libraries on the server."
                        )));
                    }
                }
            }
            SqlDialect::Mysql => {
                if MYSQL_CLIENT_COMMANDS.contains(&first) {
                    return Err(invalid(format!(
                        "{first} is a mysql client command and is not available; send SQL statements only (the default database is already selected)."
                    )));
                }
                if first == "LOAD" || (first == "INSTALL" || first == "UNINSTALL") {
                    return Err(invalid(format!(
                        "{first} reads files or loads code on the database server and is not available in the console."
                    )));
                }
                if self.has("OUTFILE") || self.has("DUMPFILE") || self.has("LOAD_FILE") {
                    return Err(invalid(
                        "INTO OUTFILE, INTO DUMPFILE and LOAD_FILE touch files on the database server and are not available.",
                    ));
                }
            }
        }
        Ok(())
    }

    /// Read or write, judged conservatively: anything not clearly a read is a write.
    pub fn kind(&self, dialect: SqlDialect) -> StatementKind {
        let writes_inside = ["INSERT", "UPDATE", "DELETE", "MERGE", "REPLACE"]
            .iter()
            .any(|word| self.has(word));
        let read = match self.first_word() {
            "SELECT" => !self.has_top("INTO"),
            "WITH" => !writes_inside && !self.has_top("INTO"),
            "VALUES" | "TABLE" | "SHOW" => true,
            "EXPLAIN" => {
                !(self.has("ANALYZE") || self.has("ANALYSE"))
                    || (!writes_inside && !self.has("CREATE") && !self.has("EXECUTE"))
            }
            "DESCRIBE" | "DESC" => dialect == SqlDialect::Mysql,
            _ => false,
        };
        if read {
            StatementKind::Read
        } else {
            StatementKind::Write
        }
    }

    /// Why this read must be refused even inside a read-only session.
    pub fn read_denied(&self, dialect: SqlDialect) -> Option<String> {
        if dialect == SqlDialect::Postgres {
            if let Some(name) = self.mentions(PG_READ_DENIED) {
                return Some(format!(
                    "{name} has side effects or exposes password hashes; it needs write access (POST …/db/execute)."
                ));
            }
        }
        None
    }

    /// Postgres reads that can be wrapped in a cursor to cap the rows fetched.
    pub fn cursor_capable(&self) -> bool {
        matches!(self.first_word(), "SELECT" | "WITH" | "VALUES" | "TABLE")
    }

    /// The reason this statement needs `confirm_destructive`, if any.
    pub fn destructive(&self) -> Option<&'static str> {
        let first = self.first_word();
        match first {
            "DROP" => Some("DROP permanently removes an object and its data"),
            "TRUNCATE" => Some("TRUNCATE removes every row"),
            "DELETE" if !self.has_top("WHERE") => {
                Some("DELETE without WHERE removes every row of the table")
            }
            "UPDATE" if !self.has_top("WHERE") => {
                Some("UPDATE without WHERE changes every row of the table")
            }
            "ALTER" if self.top().skip(1).any(|word| word == "DROP") => {
                Some("ALTER … DROP removes a column, constraint or partition")
            }
            _ => None,
        }
    }

    /// Postgres statements that cannot run inside a transaction block.
    pub fn needs_autocommit(&self) -> bool {
        let first = self.first_word();
        first == "VACUUM"
            || self.has_top("CONCURRENTLY")
            || (matches!(first, "CREATE" | "DROP")
                && matches!(self.second_word(), "DATABASE" | "TABLESPACE"))
            || (first == "ALTER" && self.second_word() == "SYSTEM")
            || (first == "CLUSTER" && self.words.len() == 1)
            || (first == "REINDEX" && matches!(self.second_word(), "DATABASE" | "SYSTEM"))
    }

    /// The script manages its own transaction.
    pub fn controls_transaction(&self) -> bool {
        matches!(
            self.first_word(),
            "BEGIN" | "START" | "COMMIT" | "ROLLBACK" | "END" | "SAVEPOINT" | "RELEASE" | "ABORT"
        ) || (self.first_word() == "SET" && self.second_word() == "TRANSACTION")
    }

    /// MySQL statements that are rolled back with a transaction.
    pub fn mysql_transactional(&self) -> bool {
        matches!(
            self.first_word(),
            "INSERT"
                | "UPDATE"
                | "DELETE"
                | "REPLACE"
                | "SELECT"
                | "WITH"
                | "VALUES"
                | "TABLE"
                | "DO"
        )
    }
}

/// How a write script runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WritePlan {
    /// Wrapped in one transaction: every statement applies or none does.
    pub transactional: bool,
}

/// Decide whether a script can run atomically.
pub fn write_plan(statements: &[SqlStatement], dialect: SqlDialect) -> WritePlan {
    let manual = statements.iter().any(SqlStatement::controls_transaction);
    let transactional = !manual
        && match dialect {
            SqlDialect::Postgres => !statements.iter().any(SqlStatement::needs_autocommit),
            SqlDialect::Mysql => statements.iter().all(SqlStatement::mysql_transactional),
        };
    WritePlan { transactional }
}

/// Destructive statements, as `(index, reason)`.
pub fn destructive_statements(statements: &[SqlStatement]) -> Vec<(usize, &'static str)> {
    statements
        .iter()
        .enumerate()
        .filter_map(|(index, statement)| statement.destructive().map(|reason| (index, reason)))
        .collect()
}

/// Quote an identifier for the dialect.
pub fn quote_ident(name: &str, dialect: SqlDialect) -> Result<String, Error> {
    if name.is_empty() || name.len() > 128 || name.chars().any(|c| c.is_control()) {
        return Err(invalid(
            "Names must be 1 to 128 characters with no control characters.",
        ));
    }
    Ok(match dialect {
        SqlDialect::Postgres => format!("\"{}\"", name.replace('"', "\"\"")),
        SqlDialect::Mysql => format!("`{}`", name.replace('`', "``")),
    })
}

/// Quote a string literal for the dialect.
pub fn quote_literal(value: &str, dialect: SqlDialect) -> String {
    match dialect {
        SqlDialect::Postgres => format!("'{}'", value.replace('\'', "''")),
        SqlDialect::Mysql => format!("'{}'", value.replace('\\', "\\\\").replace('\'', "''")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pg(sql: &str) -> Vec<SqlStatement> {
        split_sql(sql, SqlDialect::Postgres).unwrap()
    }

    fn my(sql: &str) -> Vec<SqlStatement> {
        split_sql(sql, SqlDialect::Mysql).unwrap()
    }

    #[test]
    fn splits_on_top_level_semicolons_only() {
        let statements = pg("SELECT 'a;b'; SELECT \"x;y\" FROM t -- c;\n; SELECT $$q;$$ /* ; */");
        assert_eq!(statements.len(), 3);
        assert_eq!(statements[0].text, "SELECT 'a;b'");
        assert_eq!(statements[1].text, "SELECT \"x;y\" FROM t");
        assert_eq!(statements[2].text, "SELECT $$q;$$");
        let statements = my("SELECT 'it\\'s;'; SELECT `a;b` # x;\n FROM t");
        assert_eq!(statements.len(), 2);
        assert_eq!(statements[1].text, "SELECT `a;b` FROM t");
    }

    #[test]
    fn keeps_newlines_inside_literals_and_folds_the_rest() {
        let statements = pg("SELECT\n  'a\nb',\n  1\nFROM t");
        assert_eq!(statements[0].text, "SELECT 'a\nb', 1 FROM t");
        assert_eq!(statements[0].preview, "SELECT '?', 1 FROM t");
    }

    #[test]
    fn handles_escape_strings_and_dollar_tags() {
        let statements = pg("SELECT E'it\\'s;', $fn$ ; $fn$, 'a\\'; SELECT 2");
        assert_eq!(statements.len(), 2);
        assert!(pg("SELECT $1").len() == 1);
        assert!(split_sql("SELECT 'open", SqlDialect::Postgres).is_err());
        assert!(split_sql("SELECT $x$ open", SqlDialect::Postgres).is_err());
        assert!(split_sql("SELECT /* open", SqlDialect::Postgres).is_err());
    }

    #[test]
    fn rejects_client_commands() {
        for sql in ["\\! ls", "SELECT 1 \\g", "\\copy t to '/tmp/x'"] {
            assert!(split_sql(sql, SqlDialect::Postgres).is_err(), "{sql}");
        }
        for sql in [
            "system ls",
            "SOURCE /etc/passwd",
            "pager less",
            "SELECT 1; \\! sh",
            "delimiter //",
            "/*! \\! ls */ SELECT 1",
        ] {
            assert!(split_sql(sql, SqlDialect::Mysql).is_err(), "{sql}");
        }
    }

    #[test]
    fn rejects_server_file_and_program_access() {
        for sql in [
            "COPY t TO PROGRAM 'id'",
            "SELECT pg_read_file('/etc/passwd')",
            "SELECT lo_export(1, '/tmp/x')",
            "ALTER SYSTEM SET archive_command = 'sh'",
        ] {
            assert!(split_sql(sql, SqlDialect::Postgres).is_err(), "{sql}");
        }
        assert!(split_sql("ALTER SYSTEM SET work_mem = '64MB'", SqlDialect::Postgres).is_ok());
        for sql in [
            "LOAD DATA INFILE '/etc/passwd' INTO TABLE t",
            "SELECT * FROM t INTO OUTFILE '/tmp/x'",
            "SELECT LOAD_FILE('/etc/passwd')",
            "INSTALL PLUGIN x SONAME 'x.so'",
        ] {
            assert!(split_sql(sql, SqlDialect::Mysql).is_err(), "{sql}");
        }
    }

    #[test]
    fn classifies_reads_and_writes() {
        let reads = [
            "SELECT * FROM t",
            "WITH a AS (SELECT 1) SELECT * FROM a",
            "VALUES (1)",
            "SHOW work_mem",
            "EXPLAIN SELECT 1",
            "EXPLAIN ANALYZE SELECT 1",
        ];
        for sql in reads {
            assert_eq!(
                pg(sql)[0].kind(SqlDialect::Postgres),
                StatementKind::Read,
                "{sql}"
            );
        }
        let writes = [
            "INSERT INTO t VALUES (1)",
            "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d",
            "SELECT * INTO copy FROM t",
            "EXPLAIN ANALYZE DELETE FROM t",
            "CREATE INDEX ON t (a)",
            "VACUUM t",
            "SET search_path = x",
        ];
        for sql in writes {
            assert_eq!(
                pg(sql)[0].kind(SqlDialect::Postgres),
                StatementKind::Write,
                "{sql}"
            );
        }
        assert_eq!(
            my("DESCRIBE t")[0].kind(SqlDialect::Mysql),
            StatementKind::Read
        );
        assert_eq!(
            my("SHOW TABLES")[0].kind(SqlDialect::Mysql),
            StatementKind::Read
        );
    }

    #[test]
    fn read_mode_refuses_side_effect_functions() {
        let statement = &pg("SELECT pg_terminate_backend(123)")[0];
        assert!(statement.read_denied(SqlDialect::Postgres).is_some());
        let statement = &pg("SELECT * FROM pg_catalog.\"pg_authid\"")[0];
        assert!(statement.read_denied(SqlDialect::Postgres).is_some());
        assert!(pg("SELECT 1")[0]
            .read_denied(SqlDialect::Postgres)
            .is_none());
    }

    #[test]
    fn flags_destructive_statements() {
        let statements = pg(
            "DROP TABLE t; TRUNCATE t; DELETE FROM t; DELETE FROM t WHERE id = 1; UPDATE t SET a = 1; UPDATE t SET a = (SELECT 1 WHERE true) WHERE id = 2; ALTER TABLE t DROP COLUMN a; ALTER TABLE t ADD COLUMN b int",
        );
        let flagged: Vec<usize> = destructive_statements(&statements)
            .into_iter()
            .map(|(index, _)| index)
            .collect();
        assert_eq!(flagged, vec![0, 1, 2, 4, 6]);
        let tricky = &pg("UPDATE t SET a = (SELECT b FROM u WHERE u.id = 1)")[0];
        assert!(tricky.destructive().is_some());
    }

    #[test]
    fn plans_transactions() {
        assert!(
            write_plan(
                &pg("INSERT INTO t VALUES (1); UPDATE t SET a = 2 WHERE id = 1"),
                SqlDialect::Postgres
            )
            .transactional
        );
        assert!(
            write_plan(
                &pg("CREATE TABLE x (a int); CREATE INDEX ON x (a)"),
                SqlDialect::Postgres
            )
            .transactional
        );
        assert!(
            !write_plan(
                &pg("CREATE INDEX CONCURRENTLY i ON t (a)"),
                SqlDialect::Postgres
            )
            .transactional
        );
        assert!(!write_plan(&pg("VACUUM ANALYZE t"), SqlDialect::Postgres).transactional);
        assert!(
            !write_plan(
                &pg("BEGIN; INSERT INTO t VALUES (1); COMMIT"),
                SqlDialect::Postgres
            )
            .transactional
        );
        assert!(
            write_plan(
                &my("INSERT INTO t VALUES (1); DELETE FROM t WHERE id = 3"),
                SqlDialect::Mysql
            )
            .transactional
        );
        assert!(
            !write_plan(
                &my("CREATE TABLE x (a int); INSERT INTO x VALUES (1)"),
                SqlDialect::Mysql
            )
            .transactional
        );
    }

    #[test]
    fn keeps_routine_bodies_together() {
        let statements = pg(
            "CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT CASE WHEN true THEN 1 END; SELECT 2; END; SELECT f()",
        );
        assert_eq!(statements.len(), 2);
        assert!(statements[0].text.ends_with("END"));
        let statements = my(
            "CREATE PROCEDURE p() BEGIN IF 1 THEN SELECT 1; END IF; WHILE 0 DO SELECT 2; END WHILE; SELECT CASE WHEN 1 THEN 2 END; END; CALL p()",
        );
        assert_eq!(statements.len(), 2);
        assert_eq!(statements[1].text, "CALL p()");
        assert!(split_sql("CREATE PROCEDURE p() BEGIN SELECT 1;", SqlDialect::Mysql).is_err());
    }

    #[test]
    fn quotes_identifiers_and_literals() {
        assert_eq!(
            quote_ident("we\"ird", SqlDialect::Postgres).unwrap(),
            "\"we\"\"ird\""
        );
        assert_eq!(
            quote_ident("we`ird", SqlDialect::Mysql).unwrap(),
            "`we``ird`"
        );
        assert!(quote_ident("", SqlDialect::Mysql).is_err());
        assert_eq!(quote_literal("it's", SqlDialect::Postgres), "'it''s'");
        assert_eq!(quote_literal("a\\'", SqlDialect::Mysql), "'a\\\\'''");
    }

    #[test]
    fn limits_size_and_count() {
        assert!(split_sql(&"x".repeat(MAX_SQL_BYTES + 1), SqlDialect::Postgres).is_err());
        assert!(split_sql(
            &"SELECT 1;".repeat(MAX_STATEMENTS + 1),
            SqlDialect::Postgres
        )
        .is_err());
        assert!(split_sql(" ; -- nothing", SqlDialect::Postgres).is_err());
    }
}
