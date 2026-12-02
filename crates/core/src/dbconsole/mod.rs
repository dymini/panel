//! Database console: browse, query, and look after managed databases.
//!
//! Everything runs inside the database container with its own client
//! (`psql`, `mysql`/`mariadb`, `redis-cli`) through `docker exec`, so it works
//! on local and remote servers alike and no database port has to be opened.
//! Passwords travel in the exec environment; SQL and Redis arguments are argv
//! entries, never shell text.

mod insights;
mod output;
mod redis;
mod sql;

pub use insights::*;
pub use output::*;
pub use redis::*;
pub use sql::*;

use crate::{Engine, Error, ToolCommand};

/// What AI agents and apps signed in with an agent grant may do with a
/// database's data. People signed in to the panel follow their role instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AgentAccess {
    /// No data access: schema, rows, queries and keys are refused.
    Off,
    /// Read-only queries, browsing, statistics and insights.
    Read,
    /// Also writes: DDL, DML, maintenance, Redis writes, cancelling sessions.
    ReadWrite,
}

impl AgentAccess {
    pub fn parse(value: &str) -> Result<Self, Error> {
        match value {
            "off" => Ok(Self::Off),
            "read" => Ok(Self::Read),
            "read_write" => Ok(Self::ReadWrite),
            _ => Err(Error::Validation(
                "agent_access must be off, read, or read_write".into(),
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Read => "read",
            Self::ReadWrite => "read_write",
        }
    }
}

/// Bounds for one request, already validated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConsoleLimits {
    pub max_rows: usize,
    pub timeout_secs: u64,
}

pub const DEFAULT_MAX_ROWS: usize = 500;
pub const MAX_ROWS_LIMIT: usize = 5_000;
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;
pub const MAX_TIMEOUT_SECS: u64 = 300;

impl ConsoleLimits {
    /// Clamp request values into the allowed range.
    pub fn new(
        max_rows: Option<i64>,
        timeout_secs: Option<i64>,
        defaults: ConsoleLimits,
    ) -> Result<Self, Error> {
        let max_rows = match max_rows {
            None => defaults.max_rows,
            Some(value) if (1..=MAX_ROWS_LIMIT as i64).contains(&value) => value as usize,
            Some(_) => {
                return Err(Error::Validation(format!(
                    "max_rows must be 1 to {MAX_ROWS_LIMIT}."
                )))
            }
        };
        let timeout_secs = match timeout_secs {
            None => defaults.timeout_secs,
            Some(value) if (1..=MAX_TIMEOUT_SECS as i64).contains(&value) => value as u64,
            Some(_) => {
                return Err(Error::Validation(format!(
                    "timeout_secs must be 1 to {MAX_TIMEOUT_SECS}."
                )))
            }
        };
        Ok(Self {
            max_rows,
            timeout_secs,
        })
    }
}

impl Default for ConsoleLimits {
    fn default() -> Self {
        Self {
            max_rows: DEFAULT_MAX_ROWS,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
        }
    }
}

/// Who the console connects as.
#[derive(Clone)]
pub struct ConsoleLogin {
    pub engine: Engine,
    pub database: String,
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for ConsoleLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConsoleLogin")
            .field("engine", &self.engine)
            .field("database", &self.database)
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

/// SQL dialect of an engine, or an error for engines the console does not run SQL on.
pub fn dialect(engine: Engine) -> Result<SqlDialect, Error> {
    match engine {
        Engine::Postgres => Ok(SqlDialect::Postgres),
        Engine::Mysql | Engine::Mariadb => Ok(SqlDialect::Mysql),
        Engine::Mongo | Engine::Redis => Err(Error::Validation(format!(
            "{} does not use SQL; {}",
            engine.as_str(),
            if engine == Engine::Redis {
                "use the Redis command endpoint (POST …/db/redis)"
            } else {
                "the console supports Postgres, MySQL, MariaDB and Redis"
            }
        ))),
    }
}

fn psql_base(login: &ConsoleLogin, options: String, quiet: bool) -> ToolCommand {
    // psql treats -d as conninfo when it resembles a connection string.
    // Pass one quoted libpq value so even those names stay on the same server.
    let database = login.database.replace('\\', "\\\\").replace('\'', "\\'");
    let database = format!("dbname='{database}'");
    let mut argv = vec![
        "psql".to_owned(),
        "-X".into(),
        "--csv".into(),
        "-v".into(),
        "ON_ERROR_STOP=1".into(),
        "-P".into(),
        format!("null={PSQL_NULL}"),
        "-U".into(),
        login.username.clone(),
        "-d".into(),
        database,
    ];
    if quiet {
        argv.push("-q".into());
    }
    ToolCommand {
        argv,
        env: vec![
            ("PGPASSWORD".into(), login.password.clone()),
            ("PGOPTIONS".into(), options),
            ("PGCONNECT_TIMEOUT".into(), "10".into()),
            ("PGAPPNAME".into(), "dymini-panel-console".into()),
        ],
    }
}

fn pg_options(limits: ConsoleLimits, read_only: bool) -> String {
    let ms = limits.timeout_secs * 1000;
    let mut options = format!(
        "-c statement_timeout={ms} -c lock_timeout={} -c idle_in_transaction_session_timeout={} -c client_min_messages=warning",
        ms.min(10_000),
        ms + 5_000
    );
    if read_only {
        options.push_str(" -c default_transaction_read_only=on");
    }
    options
}

/// One read-only Postgres statement. Row-returning statements go through a
/// cursor so only `max_rows + 1` rows are fetched.
pub fn pg_read_command(
    login: &ConsoleLogin,
    statement: &SqlStatement,
    limits: ConsoleLimits,
) -> ToolCommand {
    let mut command = psql_base(login, pg_options(limits, true), true);
    if statement.cursor_capable() {
        command.argv.extend([
            "-c".into(),
            "BEGIN READ ONLY".into(),
            "-c".into(),
            format!(
                "DECLARE dymini_console NO SCROLL CURSOR FOR {}",
                statement.text
            ),
            "-c".into(),
            format!("FETCH FORWARD {} FROM dymini_console", limits.max_rows + 1),
            "-c".into(),
            "ROLLBACK".into(),
        ]);
    } else {
        command.argv.extend(["-c".into(), statement.text.clone()]);
    }
    command
}

/// A Postgres write script. Output is cut by [`psql_marker`]: part 0 is
/// preamble, part `i` belongs to statement `i - 1`.
pub fn pg_write_command(
    login: &ConsoleLogin,
    statements: &[SqlStatement],
    plan: WritePlan,
    limits: ConsoleLimits,
    nonce: &str,
) -> ToolCommand {
    let mut command = psql_base(login, pg_options(limits, false), false);
    if plan.transactional {
        command.argv.extend(["-c".into(), "BEGIN".into()]);
    }
    command
        .argv
        .extend(["-c".into(), format!("\\echo {}", psql_marker(nonce, 0))]);
    for (index, statement) in statements.iter().enumerate() {
        command.argv.extend([
            "-c".into(),
            statement.text.clone(),
            "-c".into(),
            format!("\\echo {}", psql_marker(nonce, index + 1)),
        ]);
    }
    if plan.transactional {
        command.argv.extend(["-c".into(), "COMMIT".into()]);
    }
    command
}

/// Delimiter for one mysql run; random so user SQL cannot end a statement
/// early. The client accepts at most 15 characters.
pub fn mysql_delimiter(nonce: &str) -> String {
    let short: String = nonce.chars().take(8).collect();
    format!("$$d{short}$$")
}

fn mysql_base(login: &ConsoleLogin, delimiter: &str, script: String) -> ToolCommand {
    let client = if login.engine == Engine::Mariadb {
        "mariadb"
    } else {
        "mysql"
    };
    ToolCommand {
        argv: vec![
            client.to_owned(),
            "--xml".into(),
            "--batch".into(),
            "--default-character-set=utf8mb4".into(),
            "--connect-timeout=10".into(),
            format!("--delimiter={delimiter}"),
            "-u".into(),
            login.username.clone(),
            "-D".into(),
            login.database.clone(),
            "-e".into(),
            script,
        ],
        env: vec![("MYSQL_PWD".into(), login.password.clone())],
    }
}

fn reject_delimiter(statements: &[&str], delimiter: &str) -> Result<(), Error> {
    if statements.iter().any(|text| text.contains(delimiter)) {
        return Err(Error::Validation(
            "The SQL contains a reserved marker.".into(),
        ));
    }
    Ok(())
}

fn mysql_timeout(engine: Engine, limits: ConsoleLimits) -> String {
    if engine == Engine::Mariadb {
        format!("SET SESSION max_statement_time = {}", limits.timeout_secs)
    } else {
        format!(
            "SET SESSION max_execution_time = {}",
            limits.timeout_secs * 1000
        )
    }
}

/// One read-only MySQL/MariaDB statement in a read-only session.
pub fn mysql_read_command(
    login: &ConsoleLogin,
    statement: &SqlStatement,
    limits: ConsoleLimits,
    nonce: &str,
) -> Result<ToolCommand, Error> {
    let delimiter = mysql_delimiter(nonce);
    reject_delimiter(&[&statement.text], &delimiter)?;
    let script = [
        "SET SESSION TRANSACTION READ ONLY".to_owned(),
        format!("SET SESSION sql_select_limit = {}", limits.max_rows + 1),
        mysql_timeout(login.engine, limits),
        statement.text.clone(),
    ]
    .join(&format!("{delimiter}\n"));
    Ok(mysql_base(login, &delimiter, script))
}

/// Column name of the marker select after statement `index`.
pub fn mysql_marker(nonce: &str, index: usize) -> String {
    format!("dymini_{nonce}_{index}")
}

/// A MySQL/MariaDB write script. Each statement is followed by
/// `SELECT ROW_COUNT() AS <marker>` so results can be matched to statements.
pub fn mysql_write_command(
    login: &ConsoleLogin,
    statements: &[SqlStatement],
    plan: WritePlan,
    limits: ConsoleLimits,
    nonce: &str,
) -> Result<ToolCommand, Error> {
    let delimiter = mysql_delimiter(nonce);
    let texts: Vec<&str> = statements.iter().map(|s| s.text.as_str()).collect();
    reject_delimiter(&texts, &delimiter)?;
    let wait = limits.timeout_secs.clamp(1, 60);
    let mut script = vec![
        format!("SET SESSION innodb_lock_wait_timeout = {wait}"),
        format!("SET SESSION lock_wait_timeout = {wait}"),
        format!("SET SESSION sql_select_limit = {}", limits.max_rows + 1),
    ];
    if plan.transactional {
        script.push("START TRANSACTION".into());
    }
    for (index, statement) in statements.iter().enumerate() {
        script.push(statement.text.clone());
        script.push(format!(
            "SELECT ROW_COUNT() AS {}",
            mysql_marker(nonce, index)
        ));
    }
    if plan.transactional {
        script.push("COMMIT".into());
    }
    Ok(mysql_base(
        login,
        &delimiter,
        script.join(&format!("{delimiter}\n")),
    ))
}

/// Match mysql result sets to statements using the marker selects.
/// Returns one entry per completed statement: `(result, affected_rows)`.
pub fn mysql_split_results(
    sets: Vec<QueryResult>,
    nonce: &str,
) -> Vec<(Option<QueryResult>, Option<i64>)> {
    let mut out = Vec::new();
    let mut pending: Option<QueryResult> = None;
    for set in sets {
        if set.columns.len() == 1 && set.columns[0] == mysql_marker(nonce, out.len()) {
            let affected = set
                .rows
                .first()
                .and_then(|row| row.first().cloned().flatten())
                .and_then(|value| value.parse::<i64>().ok())
                .filter(|value| *value >= 0);
            out.push((pending.take(), affected));
        } else {
            pending = Some(set);
        }
    }
    out
}

fn redis_base(password: &str, db: u8, json: bool) -> ToolCommand {
    let mut argv = vec!["redis-cli".to_owned(), "-n".into(), db.to_string()];
    if json {
        argv.push("--json".into());
    }
    ToolCommand {
        argv,
        env: vec![("REDISCLI_AUTH".into(), password.to_owned())],
    }
}

/// A checked Redis command, printed as JSON.
pub fn redis_command(password: &str, db: u8, command: &RedisCommand) -> ToolCommand {
    let mut tool = redis_base(password, db, true);
    tool.argv.extend(command.args.iter().cloned());
    tool
}

/// A fixed read command such as `INFO` or `SLOWLOG GET 20`, raw output.
pub fn redis_raw(password: &str, db: u8, args: &[&str]) -> ToolCommand {
    let mut tool = redis_base(password, db, false);
    tool.argv.extend(args.iter().map(|arg| (*arg).to_owned()));
    tool
}

/// Run a read-only Lua script that returns a JSON string.
pub fn redis_script(
    password: &str,
    db: u8,
    script: &str,
    keys: &[&str],
    args: &[String],
) -> ToolCommand {
    let mut tool = redis_base(password, db, false);
    tool.argv.extend([
        "EVAL_RO".to_owned(),
        script.to_owned(),
        keys.len().to_string(),
    ]);
    tool.argv.extend(keys.iter().map(|key| (*key).to_owned()));
    tool.argv.extend(args.iter().cloned());
    tool
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login(engine: Engine) -> ConsoleLogin {
        ConsoleLogin {
            engine,
            database: "app".into(),
            username: "app".into(),
            password: "secret-password-1".into(),
        }
    }

    #[test]
    fn access_levels_order_and_parse() {
        assert!(AgentAccess::Off < AgentAccess::Read && AgentAccess::Read < AgentAccess::ReadWrite);
        for value in ["off", "read", "read_write"] {
            assert_eq!(AgentAccess::parse(value).unwrap().as_str(), value);
        }
        assert!(AgentAccess::parse("all").is_err());
    }

    #[test]
    fn limits_are_bounded() {
        let defaults = ConsoleLimits::default();
        assert_eq!(ConsoleLimits::new(None, None, defaults).unwrap(), defaults);
        assert_eq!(
            ConsoleLimits::new(Some(10), Some(5), defaults)
                .unwrap()
                .max_rows,
            10
        );
        assert!(ConsoleLimits::new(Some(0), None, defaults).is_err());
        assert!(ConsoleLimits::new(None, Some(301), defaults).is_err());
    }

    #[test]
    fn passwords_stay_in_the_environment() {
        let statement = &split_sql("SELECT 1", SqlDialect::Postgres).unwrap()[0];
        let read = pg_read_command(
            &login(Engine::Postgres),
            statement,
            ConsoleLimits::default(),
        );
        assert!(read
            .argv
            .iter()
            .all(|arg| !arg.contains("secret-password-1")));
        assert!(read
            .env
            .iter()
            .any(|(key, value)| key == "PGPASSWORD" && value == "secret-password-1"));
        let options = &read
            .env
            .iter()
            .find(|(key, _)| key == "PGOPTIONS")
            .unwrap()
            .1;
        assert!(options.contains("default_transaction_read_only=on"));
        assert!(read
            .argv
            .contains(&"FETCH FORWARD 501 FROM dymini_console".to_owned()));
        let mysql = mysql_read_command(
            &login(Engine::Mariadb),
            &split_sql("SELECT 1", SqlDialect::Mysql).unwrap()[0],
            ConsoleLimits::default(),
            "n1",
        )
        .unwrap();
        assert_eq!(mysql.argv[0], "mariadb");
        assert!(mysql
            .argv
            .iter()
            .all(|arg| !arg.contains("secret-password-1")));
        assert!(mysql
            .argv
            .last()
            .unwrap()
            .contains("max_statement_time = 30"));
        let redis = redis_command(
            "secret-password-1",
            0,
            &check_redis(vec!["GET".into(), "k".into()]).unwrap(),
        );
        assert_eq!(redis.argv, ["redis-cli", "-n", "0", "--json", "GET", "k"]);
        assert_eq!(redis.env[0].0, "REDISCLI_AUTH");
    }

    #[test]
    fn non_cursor_reads_run_directly() {
        let statement = &split_sql("EXPLAIN SELECT 1", SqlDialect::Postgres).unwrap()[0];
        let read = pg_read_command(
            &login(Engine::Postgres),
            statement,
            ConsoleLimits::default(),
        );
        assert_eq!(read.argv.last().unwrap(), "EXPLAIN SELECT 1");
    }

    #[test]
    fn write_scripts_mark_every_statement() {
        let statements = split_sql(
            "INSERT INTO t VALUES (1); DELETE FROM t WHERE id = 2",
            SqlDialect::Postgres,
        )
        .unwrap();
        let plan = write_plan(&statements, SqlDialect::Postgres);
        let command = pg_write_command(
            &login(Engine::Postgres),
            &statements,
            plan,
            ConsoleLimits::default(),
            "n",
        );
        let tail: Vec<&str> = command
            .argv
            .iter()
            .skip_while(|a| *a != "BEGIN")
            .map(String::as_str)
            .collect();
        assert_eq!(
            tail,
            [
                "BEGIN",
                "-c",
                "\\echo @@dymini:n:0",
                "-c",
                "INSERT INTO t VALUES (1)",
                "-c",
                "\\echo @@dymini:n:1",
                "-c",
                "DELETE FROM t WHERE id = 2",
                "-c",
                "\\echo @@dymini:n:2",
                "-c",
                "COMMIT"
            ]
        );
        let statements = split_sql("UPDATE t SET a = 1 WHERE id = 1", SqlDialect::Mysql).unwrap();
        let command = mysql_write_command(
            &login(Engine::Mysql),
            &statements,
            write_plan(&statements, SqlDialect::Mysql),
            ConsoleLimits::default(),
            "n",
        )
        .unwrap();
        let script = command.argv.last().unwrap();
        assert!(script.contains("START TRANSACTION$$dn$$\nUPDATE t SET a = 1 WHERE id = 1$$dn$$\nSELECT ROW_COUNT() AS dymini_n_0$$dn$$\nCOMMIT"));
    }

    #[test]
    fn mysql_delimiter_fits_the_client_limit() {
        assert!(mysql_delimiter("0123456789abcdef").len() <= 15);
    }

    #[test]
    fn mysql_results_follow_markers() {
        let marker = |i: usize, value: &str| QueryResult {
            columns: vec![mysql_marker("n", i)],
            rows: vec![vec![Some(value.into())]],
            truncated: false,
        };
        let rows = QueryResult {
            columns: vec!["a".into()],
            rows: vec![vec![Some("1".into())]],
            truncated: false,
        };
        let split = mysql_split_results(
            vec![
                marker(0, "3"),
                rows.clone(),
                marker(1, "-1"),
                marker(2, "0"),
            ],
            "n",
        );
        assert_eq!(split.len(), 3);
        assert_eq!(split[0], (None, Some(3)));
        assert_eq!(split[1], (Some(rows), None));
        assert_eq!(split[2], (None, Some(0)));
    }

    #[test]
    fn redis_is_the_only_non_sql_engine_with_a_console() {
        assert!(dialect(Engine::Postgres).is_ok());
        assert!(dialect(Engine::Mariadb).is_ok());
        assert!(dialect(Engine::Redis)
            .unwrap_err()
            .to_string()
            .contains("Redis command endpoint"));
    }
}
