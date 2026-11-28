//! Redis commands for the database console.
//!
//! Commands run through `redis-cli` inside the container, one process per
//! request, so connection state (`SELECT`, `MULTI`, subscriptions) does not
//! carry over and is refused with a hint. Reads are an allow-list; anything
//! else is a write. Commands that block, stream forever, replicate, shut the
//! server down, write files, or change the password the panel manages are
//! refused in every mode.

use crate::Error;

use super::sql::StatementKind;

/// Arguments accepted in one command.
pub const MAX_REDIS_ARGS: usize = 1_000;
/// Bytes accepted across all arguments.
pub const MAX_REDIS_BYTES: usize = 512 * 1024;

const READ: &[&str] = &[
    "BITCOUNT",
    "BITFIELD_RO",
    "BITPOS",
    "DBSIZE",
    "ECHO",
    "EVALSHA_RO",
    "EVAL_RO",
    "EXISTS",
    "EXPIRETIME",
    "FCALL_RO",
    "GEODIST",
    "GEOHASH",
    "GEOPOS",
    "GEORADIUSBYMEMBER_RO",
    "GEORADIUS_RO",
    "GEOSEARCH",
    "GET",
    "GETBIT",
    "GETRANGE",
    "HEXISTS",
    "HGET",
    "HGETALL",
    "HKEYS",
    "HLEN",
    "HMGET",
    "HRANDFIELD",
    "HSCAN",
    "HSTRLEN",
    "HVALS",
    "INFO",
    "LASTSAVE",
    "LCS",
    "LINDEX",
    "LLEN",
    "LOLWUT",
    "LPOS",
    "LRANGE",
    "MGET",
    "PEXPIRETIME",
    "PFCOUNT",
    "PING",
    "PTTL",
    "RANDOMKEY",
    "ROLE",
    "SCAN",
    "SCARD",
    "SDIFF",
    "SINTER",
    "SINTERCARD",
    "SISMEMBER",
    "SMEMBERS",
    "SMISMEMBER",
    "SORT_RO",
    "SRANDMEMBER",
    "SSCAN",
    "STRLEN",
    "SUBSTR",
    "SUNION",
    "TIME",
    "TOUCH",
    "TTL",
    "TYPE",
    "XINFO",
    "XLEN",
    "XPENDING",
    "XRANGE",
    "XREAD",
    "XREVRANGE",
    "ZCARD",
    "ZCOUNT",
    "ZDIFF",
    "ZINTER",
    "ZINTERCARD",
    "ZLEXCOUNT",
    "ZMSCORE",
    "ZRANDMEMBER",
    "ZRANGE",
    "ZRANGEBYLEX",
    "ZRANGEBYSCORE",
    "ZRANK",
    "ZREVRANGE",
    "ZREVRANGEBYLEX",
    "ZREVRANGEBYSCORE",
    "ZREVRANK",
    "ZSCAN",
    "ZSCORE",
    "ZUNION",
];

/// Container commands whose read subcommands are listed here.
const READ_SUBCOMMANDS: &[(&str, &[&str])] = &[
    (
        "CLIENT",
        &[
            "LIST",
            "INFO",
            "GETNAME",
            "ID",
            "HELP",
            "NO-EVICT",
            "TRACKINGINFO",
        ],
    ),
    (
        "CLUSTER",
        &[
            "INFO", "NODES", "SLOTS", "SHARDS", "MYID", "KEYSLOT", "HELP",
        ],
    ),
    (
        "COMMAND",
        &[
            "COUNT",
            "DOCS",
            "INFO",
            "LIST",
            "GETKEYS",
            "GETKEYSANDFLAGS",
            "HELP",
        ],
    ),
    ("CONFIG", &["GET", "HELP"]),
    ("FUNCTION", &["LIST", "STATS", "DUMP", "HELP"]),
    (
        "LATENCY",
        &["LATEST", "HISTORY", "DOCTOR", "GRAPH", "HISTOGRAM", "HELP"],
    ),
    (
        "MEMORY",
        &["USAGE", "STATS", "DOCTOR", "MALLOC-STATS", "HELP"],
    ),
    ("MODULE", &["LIST", "HELP"]),
    (
        "OBJECT",
        &["ENCODING", "FREQ", "IDLETIME", "REFCOUNT", "HELP"],
    ),
    (
        "PUBSUB",
        &[
            "CHANNELS",
            "NUMSUB",
            "NUMPAT",
            "SHARDCHANNELS",
            "SHARDNUMSUB",
            "HELP",
        ],
    ),
    ("SCRIPT", &["EXISTS", "HELP"]),
    ("SLOWLOG", &["GET", "LEN", "HELP"]),
    ("ACL", &["WHOAMI", "CAT", "HELP"]),
];

fn denied(command: &str, subcommand: &str, args: &[String]) -> Option<String> {
    let reason = match command {
        "MONITOR" | "SUBSCRIBE" | "PSUBSCRIBE" | "SSUBSCRIBE" | "UNSUBSCRIBE" | "PUNSUBSCRIBE"
        | "SUNSUBSCRIBE" => "streams forever; the console runs one request at a time",
        "BLPOP" | "BRPOP" | "BRPOPLPUSH" | "BLMOVE" | "BLMPOP" | "BZPOPMIN" | "BZPOPMAX"
        | "BZMPOP" | "WAIT" | "WAITAOF" => {
            "blocks the connection; use the non-blocking form (LPOP, RPOP, ZPOPMIN, …)"
        }
        "XREAD" | "XREADGROUP" if args.iter().any(|arg| arg.eq_ignore_ascii_case("BLOCK")) => {
            "BLOCK waits for new entries; call it without BLOCK"
        }
        "KEYS" => "scans every key and blocks Redis; use SCAN with MATCH (or the key browser)",
        "SELECT" => "has no effect across requests; pass the database number as `db` instead",
        "MULTI" | "EXEC" | "DISCARD" | "WATCH" | "UNWATCH" => {
            "needs a session; send the commands one at a time, or use EVAL with a Lua script for atomic changes"
        }
        "SYNC" | "PSYNC" | "REPLCONF" | "REPLICAOF" | "SLAVEOF" | "FAILOVER" | "MIGRATE" => {
            "changes replication or copies data to another server"
        }
        "SHUTDOWN" | "DEBUG" => "can stop or crash the server; use the panel's restart instead",
        "AUTH" | "HELLO" | "QUIT" | "RESET" => "manages the connection, which the panel handles",
        "MODULE" if subcommand != "LIST" && subcommand != "HELP" => "loads native code",
        "CONFIG"
            if subcommand == "SET"
                && args.iter().skip(2).step_by(2).any(|name| {
                    matches!(
                        name.to_ascii_lowercase().as_str(),
                        "dir"
                            | "dbfilename"
                            | "logfile"
                            | "appenddirname"
                            | "appendfilename"
                            | "requirepass"
                            | "masterauth"
                            | "aclfile"
                            | "unixsocket"
                    )
                }) =>
        {
            "would write files elsewhere or change the password the panel manages"
        }
        "ACL" if !matches!(subcommand, "WHOAMI" | "CAT" | "HELP" | "LOG" | "LIST" | "GETUSER" | "USERS") => {
            "changes users and passwords, which the panel manages"
        }
        "CLUSTER" if !matches!(subcommand, "INFO" | "NODES" | "SLOTS" | "SHARDS" | "MYID" | "KEYSLOT" | "HELP") => {
            "changes cluster topology"
        }
        _ => return None,
    };
    Some(format!("{command} is not available: it {reason}."))
}

/// A checked command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedisCommand {
    pub args: Vec<String>,
    pub name: String,
    pub kind: StatementKind,
    /// Set for commands that need `confirm_destructive`.
    pub destructive: Option<&'static str>,
}

impl RedisCommand {
    /// Command and arguments with values hidden, for the audit log.
    pub fn preview(&self) -> String {
        let keep = self.args.len().min(2);
        let mut parts: Vec<String> = self.args.iter().take(keep).cloned().collect();
        if self.args.len() > keep {
            parts.push(format!("… ({} more)", self.args.len() - keep));
        }
        let text = parts.join(" ");
        text.chars().take(200).collect()
    }
}

/// Check a command given as separate arguments.
pub fn check_redis(args: Vec<String>) -> Result<RedisCommand, Error> {
    let Some(first) = args.first() else {
        return Err(Error::Validation(
            "Send a Redis command, for example [\"GET\", \"key\"].".into(),
        ));
    };
    if args.len() > MAX_REDIS_ARGS {
        return Err(Error::Validation(format!(
            "Send at most {MAX_REDIS_ARGS} arguments."
        )));
    }
    if args.iter().map(String::len).sum::<usize>() > MAX_REDIS_BYTES {
        return Err(Error::Validation(format!(
            "Arguments are limited to {MAX_REDIS_BYTES} bytes in total."
        )));
    }
    if args.iter().any(|arg| arg.contains('\0')) {
        return Err(Error::Validation(
            "Arguments cannot contain NUL characters.".into(),
        ));
    }
    if first.is_empty()
        || first.starts_with('-')
        || !first
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'|' || b == b'-')
    {
        return Err(Error::Validation(format!(
            "{first:?} is not a Redis command name."
        )));
    }
    let name = first.to_ascii_uppercase();
    let subcommand = args
        .get(1)
        .map(|arg| arg.to_ascii_uppercase())
        .unwrap_or_default();
    if let Some(reason) = denied(&name, &subcommand, &args) {
        return Err(Error::Validation(reason));
    }
    let read = READ.contains(&name.as_str())
        || READ_SUBCOMMANDS
            .iter()
            .any(|(command, subs)| *command == name && subs.contains(&subcommand.as_str()));
    let destructive = match (name.as_str(), subcommand.as_str()) {
        ("FLUSHALL", _) => Some("FLUSHALL deletes every key in every database"),
        ("FLUSHDB", _) => Some("FLUSHDB deletes every key in this database"),
        ("SCRIPT", "FLUSH") => Some("SCRIPT FLUSH removes every cached script"),
        ("FUNCTION", "FLUSH") => Some("FUNCTION FLUSH removes every function library"),
        ("FUNCTION", "DELETE") => Some("FUNCTION DELETE removes a function library"),
        _ => None,
    };
    Ok(RedisCommand {
        args,
        name,
        kind: if read {
            StatementKind::Read
        } else {
            StatementKind::Write
        },
        destructive,
    })
}

/// Split a command line the way redis-cli does: whitespace separates
/// arguments; `"…"` supports `\n \r \t \b \a \\ \" \xHH`; `'…'` supports `\'`.
pub fn parse_redis_line(line: &str) -> Result<Vec<String>, Error> {
    let mut args = Vec::new();
    let mut chars = line.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let Some(&first) = chars.peek() else {
            break;
        };
        let mut arg = String::new();
        match first {
            '"' => {
                chars.next();
                let mut closed = false;
                while let Some(c) = chars.next() {
                    match c {
                        '\\' => match chars.next() {
                            Some('n') => arg.push('\n'),
                            Some('r') => arg.push('\r'),
                            Some('t') => arg.push('\t'),
                            Some('b') => arg.push('\u{8}'),
                            Some('a') => arg.push('\u{7}'),
                            Some('x') => {
                                let hex: String = chars.by_ref().take(2).collect();
                                let byte = u8::from_str_radix(&hex, 16).map_err(|_| {
                                    Error::Validation(format!("\\x{hex} is not a hex byte."))
                                })?;
                                arg.push(char::from(byte));
                            }
                            Some(other) => arg.push(other),
                            None => break,
                        },
                        '"' => {
                            closed = true;
                            break;
                        }
                        other => arg.push(other),
                    }
                }
                if !closed {
                    return Err(Error::Validation("A double quote is not closed.".into()));
                }
            }
            '\'' => {
                chars.next();
                let mut closed = false;
                while let Some(c) = chars.next() {
                    match c {
                        '\\' if chars.peek() == Some(&'\'') => {
                            chars.next();
                            arg.push('\'');
                        }
                        '\'' => {
                            closed = true;
                            break;
                        }
                        other => arg.push(other),
                    }
                }
                if !closed {
                    return Err(Error::Validation("A single quote is not closed.".into()));
                }
            }
            _ => {
                while let Some(&c) = chars.peek() {
                    if c.is_whitespace() {
                        break;
                    }
                    arg.push(c);
                    chars.next();
                }
            }
        }
        if chars.peek().is_some_and(|c| !c.is_whitespace()) {
            return Err(Error::Validation(
                "A quoted argument must be followed by a space.".into(),
            ));
        }
        args.push(arg);
    }
    Ok(args)
}

/// `EVAL_RO` script: one SCAN step plus type, TTL and memory of each key.
/// ARGV: cursor, pattern, count, type filter (empty for all). Returns JSON.
pub const REDIS_SCAN_SCRIPT: &str = r#"
local args = {'SCAN', ARGV[1], 'MATCH', ARGV[2], 'COUNT', ARGV[3]}
if ARGV[4] ~= '' then table.insert(args, 'TYPE'); table.insert(args, ARGV[4]) end
local page = redis.call(unpack(args))
local keys = {}
for i, key in ipairs(page[2]) do
  keys[i] = {key, redis.call('TYPE', key)['ok'], redis.call('PTTL', key), redis.call('MEMORY', 'USAGE', key) or 0}
end
return cjson.encode({cursor = page[1], keys = keys})
"#;

/// `EVAL_RO` script: type, TTL, size and the first ARGV[1] elements of KEYS[1].
pub const REDIS_KEY_SCRIPT: &str = r#"
local key, n = KEYS[1], tonumber(ARGV[1])
local kind = redis.call('TYPE', key)['ok']
local out = {key = key, type = kind, ttl_ms = redis.call('PTTL', key)}
if kind == 'none' then return cjson.encode(out) end
out.memory_bytes = redis.call('MEMORY', 'USAGE', key) or 0
if kind == 'string' then
  out.length = redis.call('STRLEN', key)
  out.value = redis.call('GETRANGE', key, 0, 65535)
elseif kind == 'list' then
  out.length = redis.call('LLEN', key)
  out.items = redis.call('LRANGE', key, 0, n - 1)
elseif kind == 'hash' then
  out.length = redis.call('HLEN', key)
  local flat = redis.call('HSCAN', key, 0, 'COUNT', n)[2]
  out.pairs = {}
  for i = 1, #flat, 2 do table.insert(out.pairs, {flat[i], flat[i + 1]}) end
elseif kind == 'set' then
  out.length = redis.call('SCARD', key)
  out.items = redis.call('SSCAN', key, 0, 'COUNT', n)[2]
elseif kind == 'zset' then
  out.length = redis.call('ZCARD', key)
  local flat = redis.call('ZRANGE', key, 0, n - 1, 'WITHSCORES')
  out.pairs = {}
  for i = 1, #flat, 2 do table.insert(out.pairs, {flat[i], flat[i + 1]}) end
elseif kind == 'stream' then
  out.length = redis.call('XLEN', key)
  local entries = redis.call('XREVRANGE', key, '+', '-', 'COUNT', n)
  out.entries = {}
  for i, entry in ipairs(entries) do
    local fields = {}
    for j = 1, #entry[2], 2 do table.insert(fields, {entry[2][j], entry[2][j + 1]}) end
    out.entries[i] = {entry[1], fields}
  end
end
return cjson.encode(out)
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<String> {
        parse_redis_line(line).unwrap()
    }

    #[test]
    fn parses_like_redis_cli() {
        assert_eq!(
            args("SET k \"a b\\n\" 'it\\'s'"),
            ["SET", "k", "a b\n", "it's"]
        );
        assert_eq!(args("  GET   key  "), ["GET", "key"]);
        assert_eq!(args("SET k \"\\x41\""), ["SET", "k", "A"]);
        assert!(parse_redis_line("GET \"open").is_err());
        assert!(parse_redis_line("GET \"a\"b").is_err());
        assert!(args("").is_empty());
    }

    #[test]
    fn classifies_commands() {
        assert_eq!(
            check_redis(args("get k")).unwrap().kind,
            StatementKind::Read
        );
        assert_eq!(
            check_redis(args("CONFIG GET maxmemory")).unwrap().kind,
            StatementKind::Read
        );
        assert_eq!(
            check_redis(args("SLOWLOG GET 10")).unwrap().kind,
            StatementKind::Read
        );
        assert_eq!(
            check_redis(args("SET k v")).unwrap().kind,
            StatementKind::Write
        );
        assert_eq!(
            check_redis(args("CONFIG SET maxmemory 100mb"))
                .unwrap()
                .kind,
            StatementKind::Write
        );
        assert_eq!(
            check_redis(args("SLOWLOG RESET")).unwrap().kind,
            StatementKind::Write
        );
        assert_eq!(
            check_redis(args("EVAL \"return 1\" 0")).unwrap().kind,
            StatementKind::Write
        );
    }

    #[test]
    fn refuses_dangerous_commands() {
        for line in [
            "MONITOR",
            "KEYS *",
            "BLPOP q 0",
            "XREAD BLOCK 0 STREAMS s $",
            "SHUTDOWN",
            "DEBUG SEGFAULT",
            "CONFIG SET dir /etc",
            "config set maxmemory 1 requirepass x",
            "ACL SETUSER bob on",
            "SELECT 1",
            "MULTI",
            "REPLICAOF host 1",
            "MODULE LOAD /x.so",
            "-h",
        ] {
            assert!(check_redis(args(line)).is_err(), "{line}");
        }
        assert!(check_redis(args("XREAD COUNT 1 STREAMS s 0")).is_ok());
        assert!(check_redis(Vec::new()).is_err());
    }

    #[test]
    fn flags_flushes() {
        assert!(check_redis(args("FLUSHALL")).unwrap().destructive.is_some());
        assert!(check_redis(args("flushdb async"))
            .unwrap()
            .destructive
            .is_some());
        assert!(check_redis(args("DEL k")).unwrap().destructive.is_none());
    }

    #[test]
    fn preview_hides_values() {
        let command = check_redis(args("SET session:1 secret-token EX 60")).unwrap();
        assert_eq!(command.preview(), "SET session:1 … (3 more)");
    }
}
