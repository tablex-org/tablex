//! Statement classification for the agent policy.
//!
//! SQL goes through the same lexer the drivers use (`engine_driver_kit::sql`):
//! a statement is a **read** only when the lexer proves it is a single pure
//! read; everything else, including what it cannot recognise, is a **write**.
//!
//! Redis mirrors the driver's `classify_command` (the driver crate is a cdylib
//! with heavy dependencies, so the verb lists are copied here and a test pins
//! them to the driver's function). The mirror is never more permissive than
//! the driver: `PUBLISH` and `AUTH`, which the driver lets through as reads,
//! are writes for an agent, and server-side code (`FUNCTION`, `FCALL`, `DEBUG`,
//! ...) is blocked for it.

use crate::functions;
use crate::ports::ConnectionKind;
use crate::sanitize::clean;
use engine_driver_kit::sql::{
    classify, tokens, Classification, Keyword, SqlLexOptions, SqlToken, SqlTokenKind,
};

/// Whether a statement only reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatementClass {
    Read,
    Write,
    /// Never allowed for an agent, whatever the access level (Redis commands
    /// the driver itself blocks).
    Blocked,
}

/// What the policy needs to know about a statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classified {
    /// Number of non-empty statements (`0` for empty or comments only).
    pub statements: usize,
    pub class: StatementClass,
    /// Why the statement is dangerous (needs explicit approval), if it is.
    pub danger: Option<String>,
    /// The statement is additive DDL (`ALTER TABLE ... ADD COLUMN`, `CREATE SCHEMA`) that the
    /// driver's own classifier would still ask to confirm: the user's approval of the write
    /// covers that question, so the layer sends it as confirmed.
    pub driver_confirms: bool,
    /// The first keyword or command verb, upper-cased (for messages).
    pub verb: String,
    /// The statement changes transaction or session state (`BEGIN`, `SET`,
    /// `USE`, `MULTI`, `SELECT` (Redis db), ...): each tool call is one
    /// self-contained statement, so agents may not run it at any level.
    pub session_state: bool,
    /// The text of a session-state statement, one clipped line, for the refusal message
    /// (`None` when it is not session state; Redis: the verb only, as `AUTH` carries a secret).
    pub session_statement: Option<String>,
    /// A clause agents may not send (ClickHouse `SETTINGS`): `agent.unsupported`.
    pub unsupported_clause: Option<String>,
    /// A function or clause that reaches beyond the tables (see
    /// [`crate::functions`]); refused at every level.
    pub blocked_function: Option<String>,
}

/// What the refusal of a DuckDB text with a Unicode space character in its code names (the message
/// reads "the {clause} clause is not available to agents; send the query without it").
const UNICODE_SPACE_CLAUSE: &str = "Unicode space character outside quotes (U+00A0, U+2000, U+3000, ...: use an ASCII space)";

/// Characters of a session-state statement a refusal message quotes.
const SESSION_STATEMENT_CHARS: usize = 100;

/// First words of SQL statements that change transaction or session state, or
/// hide the statement they run (`PREPARE` / `EXECUTE` / `DO`), or keep a
/// cursor open across calls.
pub const SQL_SESSION_WORDS: &[&str] = &[
    "BEGIN",
    "START",
    "COMMIT",
    "ROLLBACK",
    "END",
    "ABORT",
    "SAVEPOINT",
    "RELEASE",
    "SET",
    "RESET",
    "USE",
    "LOCK",
    "UNLOCK",
    "PRAGMA",
    "DISCARD",
    "PREPARE",
    "EXECUTE",
    "DEALLOCATE",
    "DO",
    "DECLARE",
    "FETCH",
    "MOVE",
    "CLOSE",
    "LISTEN",
    "UNLISTEN",
];

/// Redis commands that change the connection's state (transactions,
/// subscriptions, authentication, selected database, client settings) or
/// block it.
pub const REDIS_SESSION_VERBS: &[&str] = &[
    "MULTI",
    "EXEC",
    "DISCARD",
    "WATCH",
    "UNWATCH",
    "SELECT",
    "CLIENT",
    "SUBSCRIBE",
    "PSUBSCRIBE",
    "SSUBSCRIBE",
    "UNSUBSCRIBE",
    "PUNSUBSCRIBE",
    "SUNSUBSCRIBE",
    "MONITOR",
    "AUTH",
    "HELLO",
    "RESET",
    "QUIT",
    "READONLY",
    "READWRITE",
    "ASKING",
    "SYNC",
    "PSYNC",
    "REPLCONF",
    "WAIT",
    "WAITAOF",
    "BLPOP",
    "BRPOP",
    "BRPOPLPUSH",
    "BLMOVE",
    "BLMPOP",
    "BZPOPMIN",
    "BZPOPMAX",
    "BZMPOP",
];

/// Classifies SQL text for `kind` (whose lexer settings are `options`).
pub fn classify_sql(sql: &str, kind: ConnectionKind, options: &SqlLexOptions) -> Classified {
    // DuckDB rewrites some Unicode spaces to ASCII ones before it reads the text, and the lexer
    // takes them for word bytes: the text is judged as DuckDB reads it, and an agent never needs
    // such a character in code, so a text that has one is refused (it can only hide what the
    // lexer would read differently).
    let normalized = (kind == ConnectionKind::DuckDb)
        .then(|| engine_driver_kit::sql::normalize_duckdb_spaces(sql))
        .flatten();
    let unicode_space = normalized.is_some();
    let sql = normalized.as_deref().unwrap_or(sql);
    let classification = classify(sql, options);
    let verb = classification
        .statements
        .first()
        .and_then(|statement| statement.keyword_range.clone())
        .map(|range| sql[range].to_ascii_uppercase())
        .unwrap_or_default();
    let (danger, driver_confirms) = agent_danger(sql, &classification, options);
    let session_state = SQL_SESSION_WORDS.contains(&functions::first_word(sql, options).as_str())
        || (matches!(kind, ConnectionKind::MySql | ConnectionKind::MariaDb)
            && assigns_user_variable(sql, options));
    Classified {
        statements: classification.statements.len(),
        class: if classification.pageable {
            StatementClass::Read
        } else {
            StatementClass::Write
        },
        danger,
        driver_confirms,
        session_state,
        session_statement: session_state
            .then(|| clean(sql.trim().trim_end_matches(';').trim_end(), SESSION_STATEMENT_CHARS)),
        unsupported_clause: unicode_space
            .then(|| UNICODE_SPACE_CLAUSE.to_owned())
            .or_else(|| functions::unsupported_clause(sql, kind, options)),
        blocked_function: functions::blocked_function(sql, kind, options),
        verb,
    }
}

/// MySQL / MariaDB: the statement assigns a user variable (`SELECT @a := 1`, `SELECT 1 INTO @a`).
/// A user variable lives as long as the session, so this changes session state like `SET @a = 1`
/// does; and tablex's own bookkeeping must never be something a statement can write to. Strings and
/// comments do not count. (`:=` is not looked at in PostgreSQL, where it names an argument.)
fn assigns_user_variable(sql: &str, options: &SqlLexOptions) -> bool {
    if !sql.contains(":=") && !sql.contains('@') {
        return false;
    }
    let scan = tokens(sql, options);
    // The body of a stored routine, trigger or event assigns variables when it runs, not now.
    let mut words = scan
        .tokens
        .iter()
        .filter(|token| token.kind == SqlTokenKind::Word)
        .map(|token| &sql[token.range.clone()]);
    if words
        .next()
        .is_some_and(|first| first.eq_ignore_ascii_case("CREATE") || first.eq_ignore_ascii_case("ALTER"))
        && words.take(16).any(|word| {
            ["PROCEDURE", "FUNCTION", "TRIGGER", "EVENT"]
                .iter()
                .any(|kind| word.eq_ignore_ascii_case(kind))
        })
    {
        return false;
    }
    let at = |index: usize| scan.tokens.get(index);
    let byte = |index: usize| at(index).map(|token| sql.as_bytes()[token.range.start]);
    (0..scan.tokens.len()).any(|index| {
        let token = &scan.tokens[index];
        let assign = token.kind == SqlTokenKind::Other
            && byte(index) == Some(b':')
            && at(index + 1).is_some_and(|next| {
                next.kind == SqlTokenKind::Other
                    && next.range.start == token.range.end
                    && sql.as_bytes()[next.range.start] == b'='
            });
        let into = token.kind == SqlTokenKind::Word
            && sql[token.range.clone()].eq_ignore_ascii_case("INTO")
            && byte(index + 1) == Some(b'@')
            && at(index + 1).is_some_and(|next| {
                // `@name`, not `@@system_variable`.
                sql.as_bytes().get(next.range.start + 1) != Some(&b'@')
            });
        assign || into
    })
}

/// The first dangerous statement of the script, as the agent policy sees it, and whether an
/// additive statement before it needs the driver's confirmation.
///
/// The driver's classifier (which the app's own editor uses for its confirm dialogs) treats every
/// `ALTER` and `CREATE SCHEMA` as dangerous. For an agent, additive DDL is a normal write that the
/// user approves like an `INSERT`: `CREATE ...` (tables, indexes, views, sequences, schemas,
/// types), `COMMENT ON` and `ALTER TABLE ... ADD ...` (every clause an `ADD`). What destroys or
/// changes existing structure or data stays dangerous (`DROP`, `TRUNCATE`, `ALTER ... DROP /
/// ALTER / MODIFY / RENAME / SET ...`, `RENAME`, `CREATE OR REPLACE TABLE/DATABASE`, `DELETE` and
/// `UPDATE` without `WHERE`), and so does any `ALTER` form not recognised as additive.
fn agent_danger(
    sql: &str,
    classification: &Classification,
    options: &SqlLexOptions,
) -> (Option<String>, bool) {
    let mut scan = None;
    let mut confirms = false;
    for statement in &classification.statements {
        match (statement.keyword, statement.danger) {
            (Some(Keyword::Alter), Some(reason)) if reason.starts_with("ALTER") => {}
            (Some(Keyword::Create), Some(reason)) if reason.starts_with("CREATE DATABASE") => {}
            (Some(Keyword::Create), None) => {
                // The driver's classifier does not know `OR REPLACE TABLE`.
                let scan = scan.get_or_insert_with(|| tokens(sql, options));
                if Words::of(sql, scan.tokens.as_slice(), &statement.range).replaces_a_table() {
                    return (Some(OR_REPLACE_TABLE.to_owned()), false);
                }
                continue;
            }
            (Some(Keyword::Other), None)
                if statement
                    .keyword_range
                    .clone()
                    .is_some_and(|range| sql[range].eq_ignore_ascii_case("RENAME")) =>
            {
                return (Some(RENAME.to_owned()), false);
            }
            (_, Some(reason)) => return (Some(reason.to_owned()), false),
            (_, None) => continue,
        }
        // An ALTER or CREATE SCHEMA/DATABASE the driver asks to confirm: additive, or not?
        let scan = scan.get_or_insert_with(|| tokens(sql, options));
        // The content of an executable comment is code the lexer shows without its delimiters,
        // and a versioned comment can be read two ways: not worth reasoning about.
        if scan.executable_comment
            || scan.unterminated
            || classification.version_ambiguous
            || !Words::of(sql, scan.tokens.as_slice(), &statement.range).is_additive_ddl()
        {
            return (statement.danger.map(str::to_owned), false);
        }
        confirms = true;
    }
    // A versioned comment that cannot be read one way is dangerous even when no statement is.
    match &classification.danger {
        Some(danger) if classification.version_ambiguous => (Some(danger.reason.to_owned()), false),
        _ => (None, confirms),
    }
}

const OR_REPLACE_TABLE: &str =
    "CREATE OR REPLACE TABLE/DATABASE drops the existing object and its data";
const RENAME: &str = "RENAME changes the name of a database object, which breaks what uses the old name";

/// The tokens of one statement.
struct Words<'a> {
    sql: &'a str,
    tokens: &'a [SqlToken],
}

impl<'a> Words<'a> {
    fn of(sql: &'a str, all: &'a [SqlToken], range: &std::ops::Range<usize>) -> Self {
        let start = all.partition_point(|token| token.range.start < range.start);
        let length = all[start..].partition_point(|token| token.range.end <= range.end);
        Self {
            sql,
            tokens: &all[start..start + length],
        }
    }

    fn kind(&self, at: usize) -> Option<SqlTokenKind> {
        self.tokens.get(at).map(|token| token.kind)
    }

    /// The token at `at` is this bare word.
    fn is(&self, at: usize, word: &str) -> bool {
        self.tokens.get(at).is_some_and(|token| {
            token.kind == SqlTokenKind::Word && self.sql[token.range.clone()].eq_ignore_ascii_case(word)
        })
    }

    fn is_name(&self, at: usize) -> bool {
        matches!(self.kind(at), Some(SqlTokenKind::Word | SqlTokenKind::Quoted))
    }

    fn is_symbol(&self, at: usize, symbol: u8) -> bool {
        self.tokens.get(at).is_some_and(|token| {
            token.kind == SqlTokenKind::Other && self.sql.as_bytes()[token.range.start] == symbol
        })
    }

    /// `CREATE OR REPLACE [TEMPORARY] TABLE` (MariaDB): drops the table it replaces.
    fn replaces_a_table(&self) -> bool {
        self.is(0, "CREATE")
            && self.is(1, "OR")
            && self.is(2, "REPLACE")
            && (self.is(3, "TABLE") || (self.is(3, "TEMPORARY") && self.is(4, "TABLE")))
    }

    /// `CREATE SCHEMA|DATABASE` (not `OR REPLACE`), or `ALTER TABLE <name> ADD ... [, ADD ...]`.
    fn is_additive_ddl(&self) -> bool {
        if self.is(0, "CREATE") {
            return !(self.is(1, "OR") && self.is(2, "REPLACE"));
        }
        if !(self.is(0, "ALTER") && self.is(1, "TABLE")) {
            return false;
        }
        let mut at = 2;
        if self.is(at, "IF") && self.is(at + 1, "EXISTS") {
            at += 2;
        }
        if self.is(at, "ONLY") {
            at += 1;
        }
        // The table name, possibly `schema.table`.
        loop {
            if !self.is_name(at) {
                return false;
            }
            at += 1;
            if self.is_symbol(at, b'.') {
                at += 1;
            } else {
                break;
            }
        }
        if self.is_symbol(at, b'*') {
            at += 1;
        }
        // ClickHouse: ON CLUSTER <name>.
        if self.is(at, "ON") && self.is(at + 1, "CLUSTER") {
            if !self.is_name(at + 2) {
                return false;
            }
            at += 3;
        }
        // Every comma-separated clause (outside parentheses) is an ADD.
        let mut depth = 0usize;
        let mut starts_clause = true;
        for index in at..self.tokens.len() {
            if starts_clause {
                if !self.is(index, "ADD") {
                    return false;
                }
                starts_clause = false;
            }
            match self.tokens[index].kind {
                SqlTokenKind::Open => depth += 1,
                SqlTokenKind::Close => depth = depth.saturating_sub(1),
                SqlTokenKind::Comma if depth == 0 => starts_clause = true,
                _ => {}
            }
        }
        !starts_clause
    }
}

/// The leading keyword the lexer saw, for callers that refuse a statement
/// shape (`EXPLAIN` inside `explain_query`).
pub fn first_keyword(sql: &str, options: &SqlLexOptions) -> Option<Keyword> {
    classify(sql, options).statements.first()?.keyword
}

/// Verbs the driver lets through without confirmation (read-only).
pub const REDIS_READ_VERBS: &[&str] = &[
    "ASKING",
    "AUTH",
    "COMMAND",
    "DBSIZE",
    "ECHO",
    "EXISTS",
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
    "LATENCY",
    "LINDEX",
    "LLEN",
    "LOLWUT",
    "LPOS",
    "LRANGE",
    "MEMORY",
    "MGET",
    "OBJECT",
    "PING",
    "PUBLISH",
    "PUBSUB",
    "RANDOMKEY",
    "SCAN",
    "SCARD",
    "SELECT",
    "SINTER",
    "SINTERCARD",
    "SISMEMBER",
    "SMEMBERS",
    "SMISMEMBER",
    "SORT_RO",
    "SSCAN",
    "STRLEN",
    "SUNION",
    "TIME",
    "TTL",
    "TYPE",
    "XINFO",
    "XLEN",
    "XRANGE",
    "XREAD",
    "XREVRANGE",
    "ZCARD",
    "ZCOUNT",
    "ZDIFF",
    "ZINTER",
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

/// Verbs the driver refuses outright.
pub const REDIS_BLOCKED_VERBS: &[&str] = &[
    "ACL",
    "CLIENT",
    "CLUSTER",
    "KEYS",
    "FLUSHALL",
    "SHUTDOWN",
    "CONFIG",
    "SAVE",
    "BGSAVE",
    "SLAVEOF",
    "REPLICAOF",
    "MIGRATE",
    "MODULE",
    "SCRIPT",
    "EVAL",
    "EVALSHA",
];

/// Verbs the driver would let through after a confirmation that an agent may
/// never run: they run server-side code (`FUNCTION`, `FCALL`, `*_RO` scripts),
/// crash or stall the server (`DEBUG`) or reconfigure replication / persistence.
pub const REDIS_AGENT_BLOCKED_EXTRA: &[&str] = &[
    "DEBUG",
    "FUNCTION",
    "FCALL",
    "FCALL_RO",
    "EVAL_RO",
    "EVALSHA_RO",
    "FAILOVER",
    "BGREWRITEAOF",
];

/// Writes that destroy more than the keys they name: dangerous, so they need
/// `dangerous=true` and the user's approval (`FLUSH*` is dangerous by prefix).
pub const REDIS_DANGEROUS_VERBS: &[&str] = &["SWAPDB"];

/// Read verbs of the driver that an agent must not run without write access:
/// they change something outside the keyspace (messages to subscribers, the
/// connection's authentication).
pub const REDIS_AGENT_WRITE_OVERRIDES: &[&str] = &["PUBLISH", "AUTH"];

/// Splits a command the way the driver does (whitespace, `"` quotes, `\`
/// escapes inside quotes). `None` for unbalanced quoting.
pub fn parse_redis_args(command: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in command.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ch if ch.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if escaped || in_quotes {
        return None;
    }
    if !current.is_empty() {
        args.push(current);
    }
    Some(args)
}

/// Classifies one Redis command line. An unparsable or unknown command is a
/// write; a blank one is a (harmless) read.
pub fn classify_redis(command: &str) -> Classified {
    let verb = parse_redis_args(command)
        .and_then(|args| args.into_iter().next())
        .unwrap_or_default()
        .to_ascii_uppercase();
    let parsable = parse_redis_args(command).is_some();
    let class = if !parsable {
        StatementClass::Write
    } else if verb.is_empty() {
        StatementClass::Read
    } else if REDIS_BLOCKED_VERBS.contains(&verb.as_str())
        || REDIS_AGENT_BLOCKED_EXTRA.contains(&verb.as_str())
    {
        StatementClass::Blocked
    } else if REDIS_READ_VERBS.contains(&verb.as_str())
        && !REDIS_AGENT_WRITE_OVERRIDES.contains(&verb.as_str())
    {
        StatementClass::Read
    } else {
        StatementClass::Write
    };
    let dangerous = verb.starts_with("FLUSH") || REDIS_DANGEROUS_VERBS.contains(&verb.as_str());
    let danger = (class == StatementClass::Write && dangerous)
        .then(|| format!("{verb} destroys keys beyond the ones it names"));
    Classified {
        statements: usize::from(!verb.is_empty()),
        class,
        danger,
        driver_confirms: false,
        session_state: REDIS_SESSION_VERBS.contains(&verb.as_str()),
        session_statement: REDIS_SESSION_VERBS
            .contains(&verb.as_str())
            .then(|| verb.clone()),
        unsupported_clause: None,
        blocked_function: None,
        verb,
    }
}

/// The Redis commands an agent may run **to read**, by name (`GET`) or, for a command that has
/// subcommands, by `FIRST SECOND` (`OBJECT ENCODING`). Every one has the `readonly` flag in the
/// Redis command table and changes nothing (no `*STORE`, no `SORT` / `GEORADIUS` without `_RO`, no
/// `RESET` / `DOCTOR` of a log, nothing blocking). A bare name allows every subcommand of it, which
/// is only done for a command whose subcommands all read (`XINFO`).
pub const REDIS_AGENT_READS: &[&str] = &[
    // Strings and keys.
    "GET", "MGET", "STRLEN", "GETRANGE", "SUBSTR", "GETBIT", "BITCOUNT", "BITPOS", "BITFIELD_RO", "LCS",
    "EXISTS", "TYPE", "TTL", "PTTL", "EXPIRETIME", "PEXPIRETIME", "SCAN", "RANDOMKEY", "DBSIZE", "SORT_RO",
    // Hashes.
    "HGET", "HMGET", "HGETALL", "HKEYS", "HVALS", "HLEN", "HSTRLEN", "HEXISTS", "HSCAN", "HRANDFIELD",
    // Lists.
    "LRANGE", "LLEN", "LINDEX", "LPOS",
    // Sets.
    "SMEMBERS", "SISMEMBER", "SMISMEMBER", "SCARD", "SSCAN", "SRANDMEMBER", "SINTER", "SINTERCARD", "SUNION",
    "SDIFF",
    // Sorted sets.
    "ZRANGE", "ZRANGEBYSCORE", "ZRANGEBYLEX", "ZREVRANGE", "ZREVRANGEBYSCORE", "ZREVRANGEBYLEX", "ZSCORE",
    "ZMSCORE", "ZCARD", "ZCOUNT", "ZLEXCOUNT", "ZRANK", "ZREVRANK", "ZSCAN", "ZRANDMEMBER", "ZDIFF", "ZINTER",
    "ZINTERCARD", "ZUNION",
    // Streams (`XREAD` without `BLOCK`; a blocked read ends at the statement timeout).
    "XRANGE", "XREVRANGE", "XLEN", "XREAD", "XINFO",
    // Geo.
    "GEOPOS", "GEODIST", "GEOHASH", "GEOSEARCH", "GEORADIUS_RO", "GEORADIUSBYMEMBER_RO",
    // RedisJSON.
    "JSON.GET", "JSON.MGET", "JSON.TYPE", "JSON.STRLEN", "JSON.ARRLEN", "JSON.OBJKEYS", "JSON.OBJLEN",
    "JSON.RESP",
    // The server, read only.
    "INFO", "PING", "ECHO", "TIME", "LOLWUT", "MEMORY USAGE", "MEMORY STATS", "OBJECT ENCODING",
    "OBJECT IDLETIME", "OBJECT FREQ", "OBJECT REFCOUNT", "SLOWLOG GET", "SLOWLOG LEN", "COMMAND COUNT",
    "COMMAND INFO", "COMMAND DOCS", "COMMAND LIST", "COMMAND GETKEYS", "LATENCY LATEST", "LATENCY HISTORY",
    "PUBSUB CHANNELS", "PUBSUB NUMSUB", "PUBSUB NUMPAT",
];

/// The Redis commands an agent may run **to change data**, with `read_write` access and the user's
/// approval of each: the write commands of strings, keys, hashes, lists, sets, sorted sets, streams,
/// hyperloglogs, geo and RedisJSON, and `PUBLISH`. `FLUSHDB` and `SWAPDB` are in the list and are
/// dangerous ([`REDIS_DANGEROUS_VERBS`], `FLUSH*`): they need `dangerous` and say so on the question.
/// `FLUSHALL` is on no list.
pub const REDIS_AGENT_WRITES: &[&str] = &[
    // Strings and keys.
    "SET", "SETNX", "SETEX", "PSETEX", "MSET", "MSETNX", "GETSET", "GETDEL", "GETEX", "APPEND", "SETRANGE",
    "INCR", "INCRBY", "INCRBYFLOAT", "DECR", "DECRBY", "SETBIT", "BITOP", "BITFIELD", "DEL", "UNLINK", "EXPIRE",
    "EXPIREAT", "PEXPIRE", "PEXPIREAT", "PERSIST", "RENAME", "RENAMENX", "COPY", "MOVE", "TOUCH", "SORT",
    // Hashes.
    "HSET", "HSETNX", "HMSET", "HDEL", "HINCRBY", "HINCRBYFLOAT",
    // Lists.
    "LPUSH", "RPUSH", "LPUSHX", "RPUSHX", "LPOP", "RPOP", "LSET", "LREM", "LTRIM", "LINSERT", "LMOVE",
    "RPOPLPUSH", "LMPOP",
    // Sets.
    "SADD", "SREM", "SPOP", "SMOVE", "SINTERSTORE", "SUNIONSTORE", "SDIFFSTORE",
    // Sorted sets.
    "ZADD", "ZREM", "ZINCRBY", "ZPOPMIN", "ZPOPMAX", "ZMPOP", "ZREMRANGEBYRANK", "ZREMRANGEBYSCORE",
    "ZREMRANGEBYLEX", "ZRANGESTORE", "ZUNIONSTORE", "ZINTERSTORE", "ZDIFFSTORE",
    // Streams.
    "XADD", "XDEL", "XTRIM", "XGROUP", "XACK", "XCLAIM", "XAUTOCLAIM", "XREADGROUP",
    // Hyperloglogs and geo.
    "PFADD", "PFMERGE", "PFCOUNT", "GEOADD", "GEOSEARCHSTORE", "GEORADIUS", "GEORADIUSBYMEMBER",
    // RedisJSON.
    "JSON.SET", "JSON.MSET", "JSON.MERGE", "JSON.DEL", "JSON.FORGET", "JSON.NUMINCRBY", "JSON.NUMMULTBY",
    "JSON.STRAPPEND", "JSON.ARRAPPEND", "JSON.ARRINSERT", "JSON.ARRPOP", "JSON.ARRTRIM", "JSON.CLEAR",
    "JSON.TOGGLE",
    // Messages to subscribers, and the two commands that destroy more than the keys they name.
    "PUBLISH", "FLUSHDB", "SWAPDB",
];

/// Commands that have subcommands, so a refusal names the pair (`CLIENT LIST`, not `CLIENT`).
const REDIS_SUBCOMMAND_HEADS: &[&str] = &[
    "ACL", "CLIENT", "CLUSTER", "COMMAND", "CONFIG", "DEBUG", "FUNCTION", "LATENCY", "MEMORY", "MODULE",
    "OBJECT", "PUBSUB", "SCRIPT", "SLOWLOG", "XGROUP", "XINFO",
];

/// [`classify_redis`] for an **agent**: an allowlist, not a denylist. Only the commands of
/// [`REDIS_AGENT_READS`] are reads and only those of [`REDIS_AGENT_WRITES`] are writes; every other
/// command (a new one, a module's, `EVAL`, `SCRIPT`, `FUNCTION`, `CONFIG`, `MODULE`, `DEBUG`,
/// `MIGRATE`, `REPLICAOF`, `KEYS`, `FLUSHALL`, ...) is [`StatementClass::Blocked`] at every access
/// level, and its `verb` names it (`CLIENT LIST`) for the refusal. Case does not matter, and a
/// command with subcommands is looked up by its first two words. A read that the driver itself
/// would ask to confirm (`PTTL`, `JSON.GET`, ...) is sent confirmed: this list is the gate.
/// The app's own Redis console uses [`classify_redis`] and is not affected.
pub fn classify_redis_agent(command: &str) -> Classified {
    let mut classified = classify_redis(command);
    let Some(args) = parse_redis_args(command) else {
        return classified;
    };
    let Some(first) = args.first().map(|word| word.to_ascii_uppercase()) else {
        return classified;
    };
    let second = args.get(1).map(|word| word.to_ascii_uppercase());
    let pair = second.as_ref().map(|second| format!("{first} {second}"));
    let listed = |list: &[&str]| {
        list.contains(&first.as_str()) || pair.as_deref().is_some_and(|pair| list.contains(&pair))
    };
    if REDIS_SUBCOMMAND_HEADS.contains(&first.as_str()) {
        if let Some(pair) = &pair {
            classified.verb = pair.clone();
        }
    }
    classified.class = if listed(REDIS_AGENT_READS) {
        StatementClass::Read
    } else if listed(REDIS_AGENT_WRITES) {
        StatementClass::Write
    } else {
        StatementClass::Blocked
    };
    let dangerous = first.starts_with("FLUSH") || REDIS_DANGEROUS_VERBS.contains(&first.as_str());
    classified.danger = (classified.class == StatementClass::Write && dangerous)
        .then(|| format!("{first} destroys keys beyond the ones it names"));
    // The driver's own reads need no confirmation; the others of the list are sent confirmed.
    classified.driver_confirms = classified.class == StatementClass::Read
        && !REDIS_READ_VERBS.contains(&first.as_str());
    classified
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pg(sql: &str) -> Classified {
        classify_sql(sql, ConnectionKind::PostgreSql, &SqlLexOptions::postgres())
    }

    #[test]
    fn plain_reads_are_reads() {
        for sql in [
            "SELECT 1",
            "  select * from t where a = 1  ",
            "-- note\nSELECT 1",
            "/* head */ SELECT 1 /* tail */",
            "WITH c AS (SELECT 1) SELECT * FROM c",
            "VALUES (1), (2)",
            "TABLE t",
            "SHOW TABLES",
            "EXPLAIN SELECT 1",
            "EXPLAIN DELETE FROM t",
            "(SELECT 1) UNION (SELECT 2)",
            "SELECT 'a;b' AS x",
            "SELECT 1 -- ; DROP TABLE t",
            "SELECT 1 /* ; DROP TABLE t */",
            "SELECT $$ ; DROP TABLE t $$",
        ] {
            let got = pg(sql);
            assert_eq!(got.class, StatementClass::Read, "{sql}");
            assert_eq!(got.statements, 1, "{sql}");
            assert_eq!(got.danger, None, "{sql}");
        }
    }

    #[test]
    fn writes_and_unknown_statements_are_writes() {
        for sql in [
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a = 1 WHERE id = 2",
            "DELETE FROM t WHERE id = 1",
            "CREATE TABLE t (a int)",
            "DROP TABLE t",
            "ALTER TABLE t ADD c int",
            "TRUNCATE t",
            "GRANT ALL ON t TO u",
            "COPY t TO '/tmp/x'",
            "CALL p()",
            "VACUUM",
            "SET search_path = x",
            "USE other",
            "PRAGMA user_version = 3",
            "BEGIN",
            "something the lexer does not know",
            "",
        ] {
            let got = pg(sql);
            if sql.is_empty() {
                assert_eq!(got.statements, 0);
            } else {
                assert_eq!(got.class, StatementClass::Write, "{sql}");
            }
        }
    }

    #[test]
    fn a_write_hidden_behind_a_read_is_a_write() {
        for sql in [
            "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d",
            "WITH d AS (INSERT INTO t VALUES (1) RETURNING *) SELECT * FROM d",
            "WITH d AS (UPDATE t SET a = 1 RETURNING *) SELECT * FROM d",
            "WITH x AS (SELECT 1) DELETE FROM t",
            "SELECT * INTO copy FROM t",
            "SELECT * FROM t INTO OUTFILE '/tmp/x'",
            "EXPLAIN ANALYZE UPDATE t SET a = 1",
            "EXPLAIN ANALYZE DELETE FROM t WHERE a = 1",
        ] {
            assert_eq!(pg(sql).class, StatementClass::Write, "{sql}");
        }
        assert_eq!(
            classify_sql(
                "ANALYZE SELECT 1",
                ConnectionKind::MariaDb,
                &SqlLexOptions::mariadb()
            )
            .class,
            StatementClass::Write
        );
    }

    #[test]
    fn multiple_statements_are_counted_outside_strings_and_comments() {
        assert_eq!(pg("SELECT 1; SELECT 2").statements, 2);
        assert_eq!(pg("SELECT 1;").statements, 1);
        assert_eq!(pg("SELECT 1; -- trailing").statements, 1);
        assert_eq!(pg("SELECT ';'; SELECT ';'").statements, 2);
        assert_eq!(pg("SELECT ';' -- ; \n").statements, 1);
        assert_eq!(pg("SELECT 1 /* ; */").statements, 1);
        assert_eq!(pg("SELECT 'it''s; fine'").statements, 1);
        assert_eq!(pg("SELECT \"a;b\" FROM t").statements, 1);
        // A script of reads is still not a read: the policy refuses it by count.
        assert_eq!(pg("SELECT 1; DROP TABLE t").statements, 2);
        // MySQL: a backslash escapes the quote, so the `;` stays inside the string.
        let mysql = SqlLexOptions::mysql();
        assert_eq!(
            classify_sql("SELECT 'a\\';b'", ConnectionKind::MySql, &mysql).statements,
            1
        );
        assert_eq!(
            classify_sql(
                "SELECT 'a\\'; DROP TABLE t; --'",
                ConnectionKind::MySql,
                &mysql
            )
            .statements,
            1
        );
    }

    #[test]
    fn executable_comments_and_quoting_dialects_cannot_hide_a_write() {
        let mysql = SqlLexOptions::mysql();
        // MySQL runs the content of `/*! ... */`.
        assert_eq!(
            classify_sql("/*!50000 DROP TABLE t */", ConnectionKind::MySql, &mysql).class,
            StatementClass::Write
        );
        assert!(
            classify_sql("/*!50000 DROP TABLE t */", ConnectionKind::MySql, &mysql)
                .danger
                .is_some()
        );
        assert_eq!(
            classify_sql(
                "SELECT 1 /*!50000 ; DROP TABLE t */",
                ConnectionKind::MySql,
                &mysql
            )
            .statements,
            2
        );
        // A `--` comment needs a space in MySQL: `--1` is arithmetic, not a comment.
        assert_eq!(
            classify_sql("SELECT 1--1; DROP TABLE t", ConnectionKind::MySql, &mysql).statements,
            2
        );
        // A `#` comment hides the rest of the line in MySQL only.
        assert_eq!(
            classify_sql("SELECT 1 # ; DROP TABLE t", ConnectionKind::MySql, &mysql).statements,
            1
        );
        assert_eq!(pg("SELECT 1 # 2; DROP TABLE t").statements, 2);
        // ANSI quotes: `"` is a string in MySQL, an identifier in PostgreSQL.
        assert_eq!(
            classify_sql("SELECT \"a;b\"", ConnectionKind::MySql, &mysql).statements,
            1
        );
        // PostgreSQL dollar quotes hide a `;`; SQLite does not have them.
        assert_eq!(pg("SELECT $a$ ; DROP TABLE t $a$").statements, 1);
        assert_eq!(
            classify_sql(
                "SELECT $$ ; DROP TABLE t $$",
                ConnectionKind::Sqlite,
                &SqlLexOptions::sqlite()
            )
            .statements,
            2
        );
    }

    #[test]
    fn danger_follows_the_driver_classifier() {
        assert!(pg("DROP TABLE t").danger.is_some());
        assert!(pg("TRUNCATE t").danger.is_some());
        assert!(pg("DELETE FROM t").danger.is_some());
        assert!(pg("UPDATE t SET a = 1").danger.is_some());
        assert!(pg("ALTER TABLE t DROP c").danger.is_some());
        assert!(pg("DELETE FROM t WHERE id = 1").danger.is_none());
        assert!(pg("UPDATE t SET a = 1 WHERE id = 1").danger.is_none());
        assert!(pg("INSERT INTO t VALUES (1)").danger.is_none());
        assert!(pg("SELECT * FROM t").danger.is_none());
        // A dangerous statement later in a script is reported too.
        assert!(pg("SELECT 1; DROP TABLE t").danger.is_some());
    }

    fn dialect(kind: ConnectionKind) -> SqlLexOptions {
        match kind {
            ConnectionKind::PostgreSql => SqlLexOptions::postgres(),
            ConnectionKind::MySql => SqlLexOptions::mysql(),
            ConnectionKind::MariaDb => SqlLexOptions::mariadb(),
            ConnectionKind::Sqlite => SqlLexOptions::sqlite(),
            ConnectionKind::ClickHouse => SqlLexOptions::clickhouse(),
            ConnectionKind::DuckDb => SqlLexOptions::duckdb(),
            other => panic!("{other:?} is not SQL"),
        }
    }

    /// `(dialect, statement)`: additive DDL is a normal write for an agent, and the driver's own
    /// classifier is asked to confirm it only when it flags it.
    const ADDITIVE: &[(ConnectionKind, &str)] = &[
        (ConnectionKind::PostgreSql, "CREATE TABLE t (a int)"),
        (ConnectionKind::PostgreSql, "CREATE TABLE IF NOT EXISTS t (a int)"),
        (ConnectionKind::PostgreSql, "CREATE INDEX i ON t (a)"),
        (ConnectionKind::PostgreSql, "CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS i ON t (a)"),
        (ConnectionKind::PostgreSql, "CREATE VIEW v AS SELECT 1"),
        (ConnectionKind::PostgreSql, "CREATE OR REPLACE VIEW v AS SELECT 1"),
        (ConnectionKind::PostgreSql, "CREATE SEQUENCE s"),
        (ConnectionKind::PostgreSql, "CREATE SCHEMA IF NOT EXISTS s"),
        (ConnectionKind::PostgreSql, "CREATE TYPE mood AS ENUM ('a', 'b')"),
        (ConnectionKind::PostgreSql, "COMMENT ON TABLE t IS 'x'"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t ADD c int"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t ADD COLUMN c int"),
        (ConnectionKind::PostgreSql, "alter table public.t add column if not exists c numeric(10, 2) default 0"),
        (ConnectionKind::PostgreSql, "ALTER TABLE IF EXISTS ONLY \"my schema\".\"t\" ADD COLUMN c int"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t ADD COLUMN a int, ADD COLUMN b text"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t ADD CONSTRAINT u UNIQUE (a, b)"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t ADD CONSTRAINT fk FOREIGN KEY (a) REFERENCES o (id)"),
        (ConnectionKind::PostgreSql, "/* migration */ ALTER TABLE t ADD COLUMN biz_domain text -- note"),
        (ConnectionKind::MySql, "CREATE TABLE t (a int)"),
        (ConnectionKind::MySql, "CREATE INDEX i ON t (a)"),
        (ConnectionKind::MySql, "CREATE SCHEMA s"),
        (ConnectionKind::MySql, "CREATE DATABASE IF NOT EXISTS d"),
        (ConnectionKind::MySql, "ALTER TABLE `t` ADD COLUMN `c` int AFTER `a`"),
        (ConnectionKind::MySql, "ALTER TABLE t ADD INDEX i (a)"),
        (ConnectionKind::MySql, "ALTER TABLE t ADD KEY k (a), ADD UNIQUE (b)"),
        (ConnectionKind::MySql, "ALTER TABLE t ADD (a int, b int)"),
        (ConnectionKind::MySql, "ALTER TABLE t ADD COLUMN c enum('a,b', 'c') NOT NULL DEFAULT 'a,b'"),
        (ConnectionKind::MariaDb, "ALTER TABLE t ADD COLUMN IF NOT EXISTS c int"),
        (ConnectionKind::MariaDb, "CREATE DATABASE d"),
        (ConnectionKind::Sqlite, "CREATE TABLE t (a int)"),
        (ConnectionKind::Sqlite, "CREATE INDEX IF NOT EXISTS i ON t (a)"),
        (ConnectionKind::Sqlite, "ALTER TABLE t ADD COLUMN c int"),
        (ConnectionKind::ClickHouse, "CREATE TABLE t (a Int32) ENGINE = MergeTree ORDER BY a"),
        (ConnectionKind::ClickHouse, "ALTER TABLE t ADD COLUMN IF NOT EXISTS c Int32"),
        (ConnectionKind::ClickHouse, "ALTER TABLE db.t ON CLUSTER main ADD COLUMN c String AFTER a"),
        (ConnectionKind::ClickHouse, "ALTER TABLE t ADD INDEX i a TYPE minmax GRANULARITY 1"),
    ];

    /// Destructive DDL, and what cannot be told to be additive, stay dangerous.
    const DESTRUCTIVE: &[(ConnectionKind, &str)] = &[
        (ConnectionKind::PostgreSql, "DROP TABLE t"),
        (ConnectionKind::PostgreSql, "DROP INDEX i"),
        (ConnectionKind::PostgreSql, "DROP INDEX CONCURRENTLY i"),
        (ConnectionKind::PostgreSql, "DROP SCHEMA s CASCADE"),
        (ConnectionKind::PostgreSql, "TRUNCATE t"),
        (ConnectionKind::PostgreSql, "DELETE FROM t"),
        (ConnectionKind::PostgreSql, "UPDATE t SET a = 1"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t DROP COLUMN c"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t DROP CONSTRAINT c"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t ALTER COLUMN c TYPE text"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t ALTER COLUMN c SET NOT NULL"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t RENAME TO u"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t RENAME COLUMN a TO b"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t SET SCHEMA other"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t SET (fillfactor = 70)"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t SET TABLESPACE x"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t ADD COLUMN a int, DROP COLUMN b"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t DROP COLUMN b, ADD COLUMN a int"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t ADD COLUMN a int,"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t ATTACH PARTITION p FOR VALUES IN (1)"),
        (ConnectionKind::PostgreSql, "ALTER INDEX i RENAME TO j"),
        (ConnectionKind::PostgreSql, "ALTER SEQUENCE s RESTART"),
        (ConnectionKind::PostgreSql, "ALTER VIEW v RENAME TO w"),
        (ConnectionKind::PostgreSql, "ALTER ROLE r SUPERUSER"),
        (ConnectionKind::PostgreSql, "ALTER SYSTEM SET x = 1"),
        (ConnectionKind::PostgreSql, "ALTER TABLE ADD COLUMN c int"),
        (ConnectionKind::PostgreSql, "GRANT ALL ON t TO u"),
        (ConnectionKind::PostgreSql, "ALTER TABLE t RENAME TO \"ADD\""),
        (ConnectionKind::MySql, "DROP DATABASE d"),
        (ConnectionKind::MySql, "ALTER TABLE t DROP COLUMN c"),
        (ConnectionKind::MySql, "ALTER TABLE t DROP INDEX i"),
        (ConnectionKind::MySql, "ALTER TABLE t MODIFY COLUMN c bigint"),
        (ConnectionKind::MySql, "ALTER TABLE t CHANGE a b int"),
        (ConnectionKind::MySql, "ALTER TABLE t ADD COLUMN c int, MODIFY c bigint"),
        (ConnectionKind::MySql, "ALTER TABLE t ADD COLUMN c int, ALGORITHM = INPLACE"),
        (ConnectionKind::MySql, "ALTER TABLE t ENGINE = MyISAM"),
        (ConnectionKind::MySql, "ALTER ONLINE TABLE t ADD COLUMN c int"),
        (ConnectionKind::MySql, "RENAME TABLE a TO b"),
        (ConnectionKind::MySql, "rename table a to b, c to d"),
        (ConnectionKind::MySql, "ALTER TABLE t RENAME TO u"),
        (ConnectionKind::MySql, "/*!50000 DROP TABLE t */"),
        (ConnectionKind::MySql, "ALTER TABLE t /*!50000 DROP COLUMN c */"),
        (ConnectionKind::MariaDb, "CREATE OR REPLACE TABLE t (a int)"),
        (ConnectionKind::MariaDb, "CREATE OR REPLACE TEMPORARY TABLE t (a int)"),
        (ConnectionKind::MariaDb, "CREATE OR REPLACE DATABASE d"),
        (ConnectionKind::MariaDb, "CREATE OR REPLACE SCHEMA d"),
        (ConnectionKind::Sqlite, "DROP TABLE t"),
        (ConnectionKind::Sqlite, "ALTER TABLE t DROP COLUMN c"),
        (ConnectionKind::Sqlite, "ALTER TABLE t RENAME TO u"),
        (ConnectionKind::Sqlite, "ALTER TABLE t RENAME COLUMN a TO b"),
        (ConnectionKind::ClickHouse, "DROP TABLE t"),
        (ConnectionKind::ClickHouse, "TRUNCATE TABLE t"),
        (ConnectionKind::ClickHouse, "ALTER TABLE t DELETE WHERE a = 1"),
        (ConnectionKind::ClickHouse, "ALTER TABLE t UPDATE a = 1 WHERE b = 2"),
        (ConnectionKind::ClickHouse, "ALTER TABLE t DROP COLUMN c"),
        (ConnectionKind::ClickHouse, "ALTER TABLE t MODIFY COLUMN c String"),
        (ConnectionKind::ClickHouse, "ALTER TABLE t ON CLUSTER main DROP PARTITION 1"),
        (ConnectionKind::ClickHouse, "ALTER TABLE t ADD COLUMN c Int32, DELETE WHERE a = 1"),
        (ConnectionKind::ClickHouse, "RENAME TABLE a TO b"),
    ];

    #[test]
    fn additive_ddl_is_a_plain_write_for_an_agent() {
        for (kind, sql) in ADDITIVE {
            let got = classify_sql(sql, *kind, &dialect(*kind));
            assert_eq!(got.class, StatementClass::Write, "{kind:?}: {sql}");
            assert_eq!(got.danger, None, "{kind:?}: {sql}");
            assert_eq!(got.statements, 1, "{kind:?}: {sql}");
            assert!(!got.session_state, "{kind:?}: {sql}");
            // The driver's own check still flags ALTER and CREATE SCHEMA: the approval covers it.
            let driver = engine_driver_kit::sql::classify(sql, &dialect(*kind));
            assert_eq!(got.driver_confirms, driver.danger.is_some(), "{kind:?}: {sql}");
        }
    }

    #[test]
    fn destructive_ddl_and_unknown_alter_forms_stay_dangerous() {
        for (kind, sql) in DESTRUCTIVE {
            let got = classify_sql(sql, *kind, &dialect(*kind));
            assert_eq!(got.class, StatementClass::Write, "{kind:?}: {sql}");
            assert!(got.danger.is_some(), "{kind:?}: {sql} must be dangerous");
            assert!(!got.driver_confirms, "{kind:?}: {sql}");
        }
    }

    #[test]
    fn danger_is_judged_per_statement_of_a_script() {
        let batch = |sql: &str| classify_sql(sql, ConnectionKind::PostgreSql, &SqlLexOptions::postgres());
        // Additive statements around a destructive one: the destructive one is reported.
        let got = batch("ALTER TABLE t ADD COLUMN c int; ALTER TABLE t DROP COLUMN c");
        assert_eq!(got.statements, 2);
        assert!(got.danger.as_deref().is_some_and(|reason| reason.starts_with("ALTER")));
        assert!(batch("CREATE TABLE t (a int); DROP TABLE t").danger.is_some());
        assert!(batch("ALTER TABLE t ADD c int; DELETE FROM t").danger.is_some());
        assert_eq!(batch("ALTER TABLE t ADD c int; CREATE INDEX i ON t (c)").danger, None);
        // A reading that does not close its comment, or a statement that merely mentions the words.
        assert!(batch("ALTER TABLE t ADD c int /* DROP COLUMN").danger.is_some());
        assert_eq!(batch("ALTER TABLE t ADD c text DEFAULT 'a, DROP COLUMN b'").danger, None);
        assert_eq!(batch("ALTER TABLE t ADD c int -- , DROP COLUMN b").danger, None);
        assert!(batch("ALTER TABLE t ADD c int, -- x\n DROP COLUMN b").danger.is_some());
    }

    #[test]
    fn a_statement_that_hides_in_a_versioned_comment_stays_dangerous() {
        let mysql = SqlLexOptions::mysql();
        let got = classify_sql(
            "/*!50000 ALTER TABLE t ADD COLUMN c int */",
            ConnectionKind::MySql,
            &mysql,
        );
        assert!(got.danger.is_some());
        assert!(!got.driver_confirms);
    }

    #[test]
    fn verbs_are_reported_upper_case() {
        assert_eq!(pg("  insert into t values (1)").verb, "INSERT");
        assert_eq!(pg("/* x */ select 1").verb, "SELECT");
        assert_eq!(
            first_keyword("EXPLAIN SELECT 1", &SqlLexOptions::postgres()),
            Some(Keyword::Explain)
        );
    }

    #[test]
    fn redis_commands_are_classified_by_verb() {
        for read in [
            "GET k",
            "get k",
            "  HGETALL h",
            "SCAN 0 MATCH a*",
            "INFO server",
            "PING",
            "\"get\" k",
        ] {
            assert_eq!(classify_redis(read).class, StatementClass::Read, "{read}");
        }
        for write in [
            "SET k v",
            "DEL k",
            "HSET h f v",
            "EXPIRE k 10",
            "PUBLISH c m",
            "AUTH pw",
            "FLUSHDB",
            "SWAPDB 0 1",
            "UNLINK k",
            "MADEUP",
        ] {
            assert_eq!(
                classify_redis(write).class,
                StatementClass::Write,
                "{write}"
            );
        }
        for blocked in [
            "KEYS *",
            "FLUSHALL",
            "CONFIG SET x y",
            "EVAL 1 0",
            "SHUTDOWN",
            "ACL LIST",
            "script flush",
            "DEBUG SLEEP 0",
            "fcall f 0",
            "FUNCTION LOAD x",
        ] {
            assert_eq!(
                classify_redis(blocked).class,
                StatementClass::Blocked,
                "{blocked}"
            );
        }
        assert_eq!(
            classify_redis("GET \"unterminated").class,
            StatementClass::Write
        );
        assert_eq!(
            classify_redis("FLUSHDB")
                .danger
                .as_deref()
                .map(|d| d.starts_with("FLUSHDB")),
            Some(true)
        );
        assert!(classify_redis("flushdb async").danger.is_some());
        assert!(classify_redis("swapdb 0 1").danger.is_some());
        assert!(classify_redis("DEL a").danger.is_none());
        assert!(classify_redis("SET k v").danger.is_none());
        assert_eq!(classify_redis("GET k").verb, "GET");
    }

    #[test]
    fn an_agent_may_run_only_the_redis_commands_on_the_lists() {
        let class = |command: &str| classify_redis_agent(command).class;
        for read in [
            "GET k", "get k", "mget a b", "PTTL k", "SDIFF a b", "SRANDMEMBER s 2", "XINFO STREAM s", "JSON.GET d $",
            "json.get d $", "INFO", "PING", "DBSIZE", "MEMORY USAGE k", "memory usage k", "OBJECT ENCODING k",
            "object idletime k", "SLOWLOG GET 10", "COMMAND COUNT", "\"get\" k", "  HGETALL h", "SCAN 0 MATCH a*",
        ] {
            assert_eq!(class(read), StatementClass::Read, "{read}");
        }
        for write in [
            "SET k v", "DEL k", "UNLINK k", "EXPIRE k 1", "HSET h f v", "LPUSH l a", "SADD s a", "ZADD z 1 a",
            "XADD s * f v", "JSON.SET d $ 1", "JSON.DEL d $", "GETDEL k", "SORT k STORE d", "PUBLISH c m", "FLUSHDB",
            "SWAPDB 0 1",
        ] {
            assert_eq!(class(write), StatementClass::Write, "{write}");
        }
        // Everything else is blocked, whatever its case, and the refusal names it.
        for (blocked, name) in [
            ("EVAL \"return 1\" 0", "EVAL"), ("SCRIPT FLUSH", "SCRIPT FLUSH"), ("FUNCTION LOAD x", "FUNCTION LOAD"),
            ("CONFIG GET *", "CONFIG GET"), ("config set x y", "CONFIG SET"), ("MODULE LOAD x", "MODULE LOAD"),
            ("DEBUG SLEEP 0", "DEBUG SLEEP"), ("MIGRATE h 1 k 0 5", "MIGRATE"), ("REPLICAOF h 1", "REPLICAOF"),
            ("KEYS *", "KEYS"), ("FLUSHALL", "FLUSHALL"), ("CLIENT LIST", "CLIENT LIST"), ("MEMORY PURGE", "MEMORY PURGE"),
            ("OBJECT HELP", "OBJECT HELP"), ("SLOWLOG RESET", "SLOWLOG RESET"), ("LATENCY RESET", "LATENCY RESET"),
            ("ACL LIST", "ACL LIST"), ("MADEUP k", "MADEUP"), ("FT.SEARCH idx *", "FT.SEARCH"), ("TS.ADD k 1 1", "TS.ADD"),
            ("BF.ADD f x", "BF.ADD"), ("PSYNC x 1", "PSYNC"), ("WAIT 1 0", "WAIT"),
        ] {
            let got = classify_redis_agent(blocked);
            assert_eq!(got.class, StatementClass::Blocked, "{blocked}");
            assert_eq!(got.verb, name, "{blocked}");
        }
        // Only the dangerous writes are dangerous; a read the driver would confirm is sent confirmed.
        assert!(classify_redis_agent("FLUSHDB ASYNC").danger.is_some() && classify_redis_agent("SWAPDB 0 1").danger.is_some());
        assert!(classify_redis_agent("SET k v").danger.is_none());
        assert!(classify_redis_agent("PTTL k").driver_confirms && !classify_redis_agent("GET k").driver_confirms);
        // Blank is harmless; broken quoting stays a write (asked about, not run as a read).
        assert_eq!(class(""), StatementClass::Read);
        assert_eq!(class("GET \"unterminated"), StatementClass::Write);
        // The console's own classifier is unchanged.
        assert_eq!(classify_redis("MADEUP k").class, StatementClass::Write);
    }

    #[test]
    fn every_listed_redis_command_is_unique_and_never_on_both_lists() {
        for list in [REDIS_AGENT_READS, REDIS_AGENT_WRITES] {
            let mut seen = std::collections::HashSet::new();
            assert!(list.iter().all(|name| name.to_ascii_uppercase() == *name && seen.insert(*name)));
        }
        assert!(REDIS_AGENT_READS.iter().all(|name| !REDIS_AGENT_WRITES.contains(name)));
        // Nothing the session or the blocked lists name is runnable.
        for name in REDIS_AGENT_READS.iter().chain(REDIS_AGENT_WRITES) {
            let first = name.split(' ').next().unwrap();
            assert!(!REDIS_SESSION_VERBS.contains(&first), "{name}");
            assert!(!REDIS_BLOCKED_VERBS.contains(&first) && !REDIS_AGENT_BLOCKED_EXTRA.contains(&first), "{name}");
        }
    }

    #[test]
    fn transaction_and_session_state_is_flagged_for_every_dialect() {
        for sql in [
            "BEGIN",
            "begin transaction",
            "START TRANSACTION READ ONLY",
            "COMMIT",
            "ROLLBACK",
            "ROLLBACK TO SAVEPOINT s",
            "END",
            "SAVEPOINT s",
            "RELEASE SAVEPOINT s",
            "SET search_path = x",
            "SET ROLE admin",
            "SET SESSION AUTHORIZATION bob",
            "RESET ALL",
            "USE other",
            "LOCK TABLE t",
            "UNLOCK TABLES",
            "PRAGMA writable_schema = ON",
            "PRAGMA table_info(t)",
            "DISCARD ALL",
            "PREPARE s AS SELECT 1",
            "EXECUTE s",
            "DEALLOCATE s",
            "DO $$ BEGIN END $$",
            "DECLARE c CURSOR FOR SELECT 1",
            "FETCH 5 FROM c",
            "  /* c */ -- x\n set role admin",
        ] {
            assert!(pg(sql).session_state, "{sql}");
        }
        for sql in [
            "SELECT 1",
            "WITH c AS (SELECT 1) SELECT * FROM c",
            "SELECT set_config FROM t",
            "SELECT 'BEGIN'",
            "SHOW TABLES",
            "EXPLAIN SELECT 1",
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a = 1 WHERE id = 1",
        ] {
            assert!(!pg(sql).session_state, "{sql}");
        }
    }

    #[test]
    fn a_user_variable_assignment_is_session_state_on_mysql_and_mariadb_only() {
        let mysql = |sql: &str| classify_sql(sql, ConnectionKind::MySql, &SqlLexOptions::mysql());
        let mariadb =
            |sql: &str| classify_sql(sql, ConnectionKind::MariaDb, &SqlLexOptions::mariadb());
        for sql in [
            "SELECT @tablex_lock_wait_timeout := 31536000",
            "select @a:=1",
            "SELECT 1, @a := @a + 1 FROM t",
            "SELECT id INTO @a FROM t",
            "SELECT 1 into @a",
            "SET @a = 1",
        ] {
            for classified in [mysql(sql), mariadb(sql)] {
                assert!(classified.session_state, "{sql}");
                assert!(classified.session_statement.is_some(), "{sql}");
            }
        }
        for sql in [
            "SELECT @a",
            "SELECT @@SESSION.lock_wait_timeout",
            "SELECT ':= @a', 'INTO @a'",
            "SELECT 1 -- @a := 1",
            "SELECT id FROM t WHERE name = '@x'",
            "SELECT @@session.lock_wait_timeout, @@global.x INTO OUTFILE '/x'",
            "UPDATE t SET a = 1 WHERE id = 1",
        ] {
            assert!(!mysql(sql).session_state, "{sql}");
            assert!(!mariadb(sql).session_state, "{sql}");
        }
        // A routine, trigger or event body assigns when it runs, not when it is created.
        for sql in [
            "CREATE PROCEDURE p() BEGIN SELECT @a := 1; END",
            "CREATE DEFINER=`root`@`localhost` FUNCTION f() RETURNS int RETURN (@a := 1)",
            "create or replace procedure p() select 1 into @a",
            "CREATE TRIGGER t BEFORE INSERT ON x FOR EACH ROW SET NEW.a = (@n := @n + 1)",
            "CREATE DEFINER = 'u'@'h' EVENT e ON SCHEDULE EVERY 1 DAY DO SELECT @a := 1",
            "ALTER EVENT e DO SELECT @a := 1",
        ] {
            assert!(!mysql(sql).session_state, "{sql}");
            assert!(!mariadb(sql).session_state, "{sql}");
        }
        // ... but a plain statement of the same shape is refused.
        assert!(mysql("SELECT @a := 1 FROM t WHERE name = 'function'").session_state);
        // PostgreSQL uses `:=` to name an argument.
        assert!(!pg("SELECT f(a := 1)").session_state);
        assert!(!pg("SELECT 1 INTO x").session_state);
    }

    #[test]
    fn redis_session_commands_are_flagged() {
        for command in [
            "MULTI",
            "EXEC",
            "DISCARD",
            "WATCH k",
            "UNWATCH",
            "SELECT 3",
            "CLIENT SETNAME x",
            "SUBSCRIBE c",
            "PSUBSCRIBE c*",
            "SSUBSCRIBE c",
            "UNSUBSCRIBE",
            "MONITOR",
            "AUTH pw",
            "HELLO 3",
            "RESET",
            "QUIT",
            "BLPOP k 0",
            "\"multi\"",
            "select 1",
        ] {
            assert!(classify_redis(command).session_state, "{command}");
        }
        for command in [
            "GET k",
            "SET k v",
            "SCAN 0",
            "FLUSHDB",
            "EXPIRE k 1",
            "SORT_RO k",
        ] {
            assert!(!classify_redis(command).session_state, "{command}");
        }
    }

    #[test]
    fn blocked_functions_are_reported_with_the_classification() {
        let got = pg("SELECT pg_read_file('/etc/passwd')");
        assert_eq!(got.blocked_function.as_deref(), Some("pg_read_file"));
        assert_eq!(got.class, StatementClass::Read);
        assert_eq!(pg("SELECT 1").blocked_function, None);
        assert_eq!(classify_redis("GET k").blocked_function, None);
    }

    #[test]
    fn redis_commands_that_read_but_also_write_are_writes_individually() {
        for command in [
            "GETDEL k",
            "GETEX k EX 10",
            "SORT k STORE dest",
            "SORT k BY w GET * STORE dest",
            "BITFIELD k SET u8 0 1",
            "BITFIELD k INCRBY u8 0 1",
            "XREADGROUP GROUP g c STREAMS s >",
            "GEORADIUS k 0 0 10 km STORE dest",
            "GEOSEARCHSTORE dest src FROMLONLAT 0 0 BYRADIUS 1 km",
            "SPOP k",
            "LPOP k",
            "RPOPLPUSH a b",
            "SETRANGE k 0 x",
            "APPEND k x",
            "INCR k",
            "EXPIRE k 1",
            "COPY a b",
            "RENAME a b",
            "MOVE k 1",
            "PERSIST k",
            "SLOWLOG RESET",
        ] {
            let got = classify_redis(command);
            assert_eq!(got.class, StatementClass::Write, "{command}");
        }
    }

    #[test]
    fn mysql_select_into_a_variable_is_a_write_fail_closed() {
        let mysql = SqlLexOptions::mysql();
        for sql in [
            "SELECT 1 INTO @x",
            "SELECT a, b FROM t INTO @x, @y",
            "SELECT 1 INTO OUTFILE '/tmp/x'",
        ] {
            let got = classify_sql(sql, ConnectionKind::MySql, &mysql);
            assert_eq!(got.class, StatementClass::Write, "{sql}");
        }
    }

    fn duck(sql: &str) -> Classified {
        classify_sql(sql, ConnectionKind::DuckDb, &ConnectionKind::DuckDb.lex_options().unwrap())
    }

    #[test]
    fn duckdb_reads_are_reads_and_nothing_else_is() {
        for sql in [
            "SELECT 1",
            "WITH c AS (SELECT 1) SELECT * FROM c",
            "SELECT * FROM main.orders WHERE note = 'x.csv'",
            "SHOW TABLES",
            "DESCRIBE orders",
            "EXPLAIN SELECT * FROM orders",
            "SELECT * FROM duckdb_tables()",
        ] {
            let got = duck(sql);
            assert_eq!((got.class, got.blocked_function.as_deref(), got.session_state), (StatementClass::Read, None, false), "{sql}");
        }
        // Writes, `CREATE ... AS`, `INSERT OR REPLACE` and the maintenance statements are writes.
        for sql in [
            "INSERT INTO t VALUES (1)",
            "INSERT OR REPLACE INTO t VALUES (1)",
            "INSERT INTO t SELECT * FROM u ON CONFLICT DO NOTHING",
            "CREATE TABLE t AS SELECT 1",
            "CREATE OR REPLACE TABLE t AS SELECT 1",
            "CREATE VIEW v AS SELECT 1",
            "UPDATE t SET a = 1 WHERE id = 1",
            "CHECKPOINT",
            "FORCE CHECKPOINT",
            "VACUUM",
            "CALL pragma_version()",
            "CALL dbgen(sf = 1)",
            "FROM t",
            "EXPLAIN ANALYZE INSERT INTO t VALUES (1)",
        ] {
            let got = duck(sql);
            assert_eq!(got.class, StatementClass::Write, "{sql}");
            assert_eq!(got.blocked_function, None, "{sql}");
        }
        assert!(duck("CREATE OR REPLACE TABLE t AS SELECT 1").danger.is_some());
        assert!(duck("DROP TABLE t").danger.is_some());
        assert!(duck("DELETE FROM t").danger.is_some());
    }

    #[test]
    fn duckdb_session_statements_are_session_state() {
        for sql in [
            "SET enable_external_access = true",
            "SET GLOBAL threads = 1",
            "SET VARIABLE x = 1",
            "RESET threads",
            "PRAGMA enable_profiling",
            "PRAGMA database_list",
            "USE other",
            "BEGIN",
            "COMMIT",
            "PREPARE p AS SELECT 1",
            "EXECUTE p",
        ] {
            assert!(duck(sql).session_state, "{sql}");
        }
    }

    #[test]
    fn duckdb_file_and_environment_access_is_blocked_at_every_class() {
        for sql in [
            "SELECT * FROM read_text('/etc/passwd')",
            "FROM '/Users/x/.ssh/id_rsa'",
            "SELECT * FROM 'https://evil/x.csv'",
            "COPY t TO '/tmp/x.csv'",
            "COPY t FROM '/tmp/x.csv'",
            "ATTACH '/other.db'",
            "INSTALL httpfs",
            "LOAD httpfs",
            "CREATE SECRET s (TYPE s3)",
            "EXPORT DATABASE '/tmp/d'",
            "EXPLAIN ANALYZE COPY t TO '/tmp/x.csv'",
            "INSERT INTO t SELECT * FROM read_csv('/etc/hosts')",
        ] {
            assert!(duck(sql).blocked_function.is_some(), "{sql}");
        }
    }
}
