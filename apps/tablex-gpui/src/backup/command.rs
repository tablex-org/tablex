//! The options of a backup or restore and the command each one becomes.
//!
//! Every value that comes from the user or the server is its own argument (never pasted into a shell
//! line), and written as `--name=value` so a name that starts with `-` cannot become an option. A
//! command line holds no secret: the password is in a private file the environment (PostgreSQL), the
//! first argument (MySQL, MariaDB), `--config` (MongoDB) or `-fetch_password` (Firebird's `gbak`) points to.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::endpoint::Endpoint;
use super::tools::{Family, Found, Version};
use crate::connection_tls::{TlsFamily, TlsMode};
use crate::connections::ConnectionKind;

/// Why the options cannot be turned into a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OptionsError {
    CompressionRange(u32),
    CompressionNeedsArchive,
    JobsRange(u32),
    JobsNeedDirectory,
    JobsWithSingleTransaction,
    CleanWithDataOnly,
    NothingSelected,
    /// `mongodump` takes a filter for one collection only.
    QueryNeedsOneCollection,
    QueryNotJson,
    /// `gbak` cannot be pointed at this server or database, for the reason it says.
    Firebird(&'static str),
}

impl std::fmt::Display for OptionsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CompressionRange(level) => write!(f, "The compression level is 0 to 9, not {level}."),
            Self::CompressionNeedsArchive => f.write_str("Compression applies to the custom and directory formats."),
            Self::JobsRange(jobs) => write!(f, "The number of jobs is 1 to {MAX_JOBS}, not {jobs}."),
            Self::JobsNeedDirectory => f.write_str("Parallel jobs need the directory format."),
            Self::JobsWithSingleTransaction => f.write_str("Parallel jobs and a single transaction cannot be combined."),
            Self::CleanWithDataOnly => f.write_str("Dropping objects first (clean) or creating the database needs the structure: it cannot be combined with data only."),
            Self::NothingSelected => f.write_str("Select at least one schema, table or collection, or back up the whole database."),
            Self::QueryNeedsOneCollection => f.write_str("A filter applies to one collection: select exactly one, or clear the filter."),
            Self::QueryNotJson => f.write_str("The filter must be a JSON object in Extended JSON, like {\"status\": \"active\"}."),
            Self::Firebird(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for OptionsError {}

/// The most parallel jobs a backup or restore may ask for.
pub const MAX_JOBS: u32 = 64;

/// A command to run: the program, its arguments and environment.
#[derive(Clone, PartialEq, Eq)]
pub struct Invocation {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// Set for the child.
    pub env: Vec<(&'static str, OsString)>,
    /// Removed for the child: variables of the user's shell that would change where the tool connects.
    pub env_remove: &'static [&'static str],
}

/// The debug text shows the names of the variables set for the child, never their values: a value may be a secret.
impl std::fmt::Debug for Invocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let env: Vec<_> = self.env.iter().map(|(name, _)| format!("{name}=***")).collect();
        f.debug_struct("Invocation").field("program", &self.program).field("args", &self.args).field("env", &env).field("env_remove", &self.env_remove).finish()
    }
}

impl Invocation {
    /// The command line as the log shows it. It holds no secret.
    pub fn command_line(&self) -> String {
        let quote = |text: String| if text.is_empty() || text.contains(char::is_whitespace) { format!("\"{text}\"") } else { text };
        let name = self.program.file_name().map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        std::iter::once(name).chain(self.args.iter().map(|arg| quote(arg.to_string_lossy().into_owned()))).collect::<Vec<_>>().join(" ")
    }
}

/// libpq variables that would change where or as whom the tool connects, or what it trusts.
const PG_ENV_REMOVE: &[&str] = &[
    "PGPASSWORD",
    "PGPASSFILE",
    "PGHOST",
    "PGHOSTADDR",
    "PGPORT",
    "PGUSER",
    "PGDATABASE",
    "PGSERVICE",
    "PGSERVICEFILE",
    "PGSYSCONFDIR",
    "PGOPTIONS",
    "PGSSLMODE",
    "PGSSLROOTCERT",
    "PGSSLCERT",
    "PGSSLKEY",
    "PGSSLCRL",
    "PGSSLCRLDIR",
    "PGSSLCERTMODE",
    "PGSSLNEGOTIATION",
    "PGSSLMINPROTOCOLVERSION",
    "PGSSLMAXPROTOCOLVERSION",
    "PGGSSENCMODE",
    "PGREQUIREAUTH",
    "PGCHANNELBINDING",
    "PGTARGETSESSIONATTRS",
];
/// `MYSQL_HOME` and the group suffix change which option files and groups are read; the rest change where the client connects.
const MYSQL_ENV_REMOVE: &[&str] = &["MYSQL_PWD", "MYSQL_HOST", "MYSQL_TCP_PORT", "MYSQL_UNIX_PORT", "MYSQL_HOME", "MYSQL_GROUP_SUFFIX", "MYSQL_TEST_LOGIN_FILE"];

fn arg(name: &str, value: impl AsRef<std::ffi::OsStr>) -> OsString {
    let mut text = OsString::from(format!("--{name}="));
    text.push(value);
    text
}

/// PostgreSQL's name for a schema or table in a `--schema` / `--table` pattern: quoted, so case and dots
/// stay as they are and `*` is not a wildcard.
pub fn pg_pattern(parts: &[&str]) -> String {
    parts.iter().map(|part| format!("\"{}\"", part.replace('"', "\"\""))).collect::<Vec<_>>().join(".")
}

/// The value of `--dbname`: a connection string with the one `dbname`, so that a name that holds `=` or starts with `postgresql://` is
/// the name of a database and never a connection string of its own (which would override the host, the TLS mode and the rest).
/// `\` and `'` are escaped the way libpq reads a quoted value.
pub fn dbname_argument(database: &str) -> String {
    format!("dbname='{}'", database.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// How libpq is told where and as whom to connect.
fn pg_connection(endpoint: &Endpoint, database: &str, passfile: Option<&Path>, args: &mut Vec<OsString>, env: &mut Vec<(&'static str, OsString)>) {
    if !endpoint.host.is_empty() {
        args.push(arg("host", &endpoint.host));
    }
    if let Some(port) = endpoint.port {
        args.push(arg("port", port.to_string()));
    }
    if let Some(user) = &endpoint.user {
        args.push(arg("username", user));
    }
    // Never ask: there is no terminal to answer.
    args.push("--no-password".into());
    args.push(arg("dbname", dbname_argument(database)));
    if let Some(passfile) = passfile {
        env.push(("PGPASSFILE", passfile.into()));
    }
    // A tunnel: the connection goes to its local address, while the host stays the name TLS checks and the password is matched on.
    if let Some(addr) = &endpoint.host_addr {
        env.push(("PGHOSTADDR", addr.into()));
    }
    let tls = &endpoint.tls;
    if tls.mode != TlsMode::Default {
        env.push(("PGSSLMODE", TlsFamily::Postgres.label(tls.mode).into()));
    }
    for (name, file) in [("PGSSLROOTCERT", &tls.ca_file), ("PGSSLCERT", &tls.client_cert), ("PGSSLKEY", &tls.client_key)] {
        if !file.trim().is_empty() {
            env.push((name, file.trim().into()));
        }
    }
}

// ---- pg_dump ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PgFormat {
    Plain,
    Custom,
    Directory,
    Tar,
}

impl PgFormat {
    pub const ALL: [Self; 4] = [Self::Plain, Self::Custom, Self::Directory, Self::Tar];

    pub fn label(self) -> &'static str {
        match self {
            Self::Plain => "Plain SQL script",
            Self::Custom => "Custom archive (compressed)",
            Self::Directory => "Directory (one file per table)",
            Self::Tar => "Tar archive",
        }
    }

    fn letter(self) -> &'static str {
        match self {
            Self::Plain => "p",
            Self::Custom => "c",
            Self::Directory => "d",
            Self::Tar => "t",
        }
    }

    /// The file name's extension; none for a directory.
    pub fn extension(self) -> Option<&'static str> {
        match self {
            Self::Plain => Some("sql"),
            Self::Custom => Some("dump"),
            Self::Directory => None,
            Self::Tar => Some("tar"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Content {
    SchemaAndData,
    SchemaOnly,
    DataOnly,
}

impl Content {
    pub const ALL: [Self; 3] = [Self::SchemaAndData, Self::SchemaOnly, Self::DataOnly];

    pub fn label(self) -> &'static str {
        match self {
            Self::SchemaAndData => "Structure and data",
            Self::SchemaOnly => "Structure only",
            Self::DataOnly => "Data only",
        }
    }
}

/// What of the database is dumped.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PgScope {
    Everything,
    Schemas(Vec<String>),
    /// `(schema, table)`.
    Tables(Vec<(String, String)>),
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PgDumpOptions {
    pub format: PgFormat,
    pub content: Content,
    pub scope: PgScope,
    pub no_owner: bool,
    pub no_privileges: bool,
    /// Plain format only (an archive takes it at restore): DROP the objects first, with IF EXISTS.
    pub clean: bool,
    /// Plain format only: CREATE DATABASE and connect to it.
    pub create: bool,
    /// Custom and directory formats.
    pub compression: Option<u32>,
    /// Directory format.
    pub jobs: Option<u32>,
}

impl Default for PgDumpOptions {
    fn default() -> Self {
        Self { format: PgFormat::Plain, content: Content::SchemaAndData, scope: PgScope::Everything, no_owner: false, no_privileges: false, clean: false, create: false, compression: None, jobs: None }
    }
}

impl PgDumpOptions {
    pub fn validate(&self) -> Result<(), OptionsError> {
        if let Some(level) = self.compression {
            if level > 9 {
                return Err(OptionsError::CompressionRange(level));
            }
            if !matches!(self.format, PgFormat::Custom | PgFormat::Directory) {
                return Err(OptionsError::CompressionNeedsArchive);
            }
        }
        if let Some(jobs) = self.jobs {
            if !(1..=MAX_JOBS).contains(&jobs) {
                return Err(OptionsError::JobsRange(jobs));
            }
            if jobs > 1 && self.format != PgFormat::Directory {
                return Err(OptionsError::JobsNeedDirectory);
            }
        }
        if self.format == PgFormat::Plain && self.content == Content::DataOnly && (self.clean || self.create) {
            return Err(OptionsError::CleanWithDataOnly);
        }
        match &self.scope {
            PgScope::Schemas(schemas) if schemas.is_empty() => Err(OptionsError::NothingSelected),
            PgScope::Tables(tables) if tables.is_empty() => Err(OptionsError::NothingSelected),
            _ => Ok(()),
        }
    }
}

/// `pg_dump` of `database` into `output` (a file, or a directory for the directory format).
pub fn pg_dump(tool: &Found, endpoint: &Endpoint, database: &str, passfile: Option<&Path>, options: &PgDumpOptions, output: &Path) -> Result<Invocation, OptionsError> {
    options.validate()?;
    let mut args = Vec::new();
    let mut env = Vec::new();
    pg_connection(endpoint, database, passfile, &mut args, &mut env);
    args.push(arg("format", options.format.letter()));
    args.push(arg("file", output));
    match options.content {
        Content::SchemaAndData => {}
        Content::SchemaOnly => args.push("--schema-only".into()),
        Content::DataOnly => args.push("--data-only".into()),
    }
    match &options.scope {
        PgScope::Everything => {}
        PgScope::Schemas(schemas) => args.extend(schemas.iter().map(|schema| arg("schema", pg_pattern(&[schema])))),
        PgScope::Tables(tables) => args.extend(tables.iter().map(|(schema, table)| arg("table", pg_pattern(&[schema, table])))),
    }
    if options.no_owner {
        args.push("--no-owner".into());
    }
    if options.no_privileges {
        args.push("--no-privileges".into());
    }
    if options.format == PgFormat::Plain {
        if options.clean {
            args.extend(["--clean".into(), "--if-exists".into()]);
        }
        if options.create {
            args.push("--create".into());
        }
    }
    args.extend(options.compression.map(|level| arg("compress", level.to_string())));
    args.extend(options.jobs.filter(|jobs| *jobs > 1).map(|jobs| arg("jobs", jobs.to_string())));
    args.push("--verbose".into());
    Ok(Invocation { program: tool.path.clone(), args, env, env_remove: PG_ENV_REMOVE })
}

// ---- pg_restore ------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PgRestoreOptions {
    /// DROP the objects first, with IF EXISTS.
    pub clean: bool,
    pub no_owner: bool,
    pub single_transaction: bool,
    pub jobs: Option<u32>,
    /// The archive's table of contents with the entries not wanted commented out (`--use-list`).
    pub list_file: Option<PathBuf>,
}

impl PgRestoreOptions {
    pub fn validate(&self) -> Result<(), OptionsError> {
        match self.jobs {
            Some(jobs) if !(1..=MAX_JOBS).contains(&jobs) => Err(OptionsError::JobsRange(jobs)),
            Some(jobs) if jobs > 1 && self.single_transaction => Err(OptionsError::JobsWithSingleTransaction),
            _ => Ok(()),
        }
    }
}

/// `pg_restore` of `archive` into `database`.
pub fn pg_restore(tool: &Found, endpoint: &Endpoint, database: &str, passfile: Option<&Path>, options: &PgRestoreOptions, archive: &Path) -> Result<Invocation, OptionsError> {
    options.validate()?;
    let mut args = Vec::new();
    let mut env = Vec::new();
    pg_connection(endpoint, database, passfile, &mut args, &mut env);
    if options.clean {
        args.extend(["--clean".into(), "--if-exists".into()]);
    }
    if options.no_owner {
        args.push("--no-owner".into());
    }
    if options.single_transaction {
        args.push("--single-transaction".into());
    }
    args.extend(options.jobs.filter(|jobs| *jobs > 1).map(|jobs| arg("jobs", jobs.to_string())));
    args.extend(options.list_file.as_ref().map(|list| arg("use-list", list)));
    args.push("--verbose".into());
    args.push("--".into());
    args.push(archive.into());
    Ok(Invocation { program: tool.path.clone(), args, env, env_remove: PG_ENV_REMOVE })
}

/// `pg_restore --list`: the table of contents of `archive`. It does not connect.
pub fn pg_restore_list(tool: &Found, archive: &Path) -> Invocation {
    Invocation { program: tool.path.clone(), args: vec!["--list".into(), "--".into(), archive.into()], env: Vec::new(), env_remove: PG_ENV_REMOVE }
}

// ---- mysqldump / mariadb-dump -----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MysqlScope {
    /// Every table, view and routine of the database.
    Database,
    Tables(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct MysqlDumpOptions {
    pub scope: MysqlScope,
    /// One transaction with a consistent snapshot, so the tables are read as of one moment without locking them.
    pub single_transaction: bool,
    pub routines: bool,
    pub triggers: bool,
    pub events: bool,
    pub no_data: bool,
    pub add_drop_table: bool,
    pub extended_insert: bool,
    /// CREATE DATABASE and USE statements (whole database only).
    pub create_database: bool,
    /// DROP DATABASE before it (needs `create_database`).
    pub add_drop_database: bool,
}

impl Default for MysqlDumpOptions {
    fn default() -> Self {
        Self { scope: MysqlScope::Database, single_transaction: true, routines: true, triggers: true, events: true, no_data: false, add_drop_table: true, extended_insert: true, create_database: true, add_drop_database: false }
    }
}

impl MysqlDumpOptions {
    pub fn validate(&self) -> Result<(), OptionsError> {
        match &self.scope {
            MysqlScope::Tables(tables) if tables.is_empty() => Err(OptionsError::NothingSelected),
            _ => Ok(()),
        }
    }
}

/// `mysqldump` / `mariadb-dump` of `database` into `output`. `defaults_file` holds the account and the TLS settings; as
/// `--defaults-file` and the first argument, as the client requires, it is the only option file read, so the user's `~/.my.cnf`
/// and `/etc/my.cnf` cannot change where the tool connects, as whom or with which TLS mode. `~/.mylogin.cnf`, which MySQL clients
/// read after it, is pointed at a file that does not exist. `server` is the kind of server dumped and `server_major` its major
/// version, when known.
pub fn mysql_dump(tool: &Found, server: ConnectionKind, server_major: Option<u32>, endpoint: &Endpoint, defaults_file: &Path, options: &MysqlDumpOptions, output: &Path) -> Result<Invocation, OptionsError> {
    options.validate()?;
    let mut args: Vec<OsString> = vec![arg("defaults-file", defaults_file)];
    if options.single_transaction {
        args.push("--single-transaction".into());
    }
    if options.routines {
        args.push("--routines".into());
    }
    if options.events {
        args.push("--events".into());
    }
    if !options.triggers {
        args.push("--skip-triggers".into());
    }
    if options.no_data {
        args.push("--no-data".into());
    }
    if !options.add_drop_table {
        args.push("--skip-add-drop-table".into());
    }
    if !options.extended_insert {
        args.push("--skip-extended-insert".into());
    }
    // Binary values as hexadecimal: the script stays text in any character set.
    args.push("--hex-blob".into());
    // MySQL 8's client asks the server for column statistics (a table MySQL 8.0 added): MariaDB and MySQL before 8 have none and refuse.
    // Only a client that knows the option (8.0.2 and later) is given it.
    let knows_option = tool.version.family == Family::Mysql && tool.version.version >= Version { major: 8, minor: 0, patch: 2 };
    let server_lacks_statistics = server == ConnectionKind::Mariadb || (server == ConnectionKind::Mysql && server_major.is_some_and(|major| major < 8));
    if knows_option && server_lacks_statistics {
        args.push("--column-statistics=0".into());
    }
    args.push("--verbose".into());
    args.push(arg("result-file", output));
    let databases = matches!(options.scope, MysqlScope::Database) && options.create_database;
    if databases {
        if options.add_drop_database {
            // Right after the option file, which stays first.
            args.insert(1, "--add-drop-database".into());
        }
        // An option: it must come before the `--` that ends the options.
        args.push("--databases".into());
    }
    args.push("--".into());
    args.push((&endpoint.database).into());
    if let MysqlScope::Tables(tables) = &options.scope {
        args.extend(tables.iter().map(OsString::from));
    }
    // The login file MySQL clients read last, which could override anything above: one that does not exist.
    let no_login_file = defaults_file.parent().unwrap_or_else(|| Path::new("")).join("no-login.cnf");
    Ok(Invocation { program: tool.path.clone(), args, env: vec![("MYSQL_TEST_LOGIN_FILE", no_login_file.into())], env_remove: MYSQL_ENV_REMOVE })
}

// ---- mongodump / mongorestore -----------------------------------------------------------------------------

/// Which members of a replica set `mongodump` reads from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ReadPreference {
    Primary,
    PrimaryPreferred,
    Secondary,
    SecondaryPreferred,
    Nearest,
}

impl ReadPreference {
    pub const ALL: [Self; 5] = [Self::Primary, Self::PrimaryPreferred, Self::Secondary, Self::SecondaryPreferred, Self::Nearest];

    /// The mode as `--readPreference` spells it.
    pub fn mode(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::PrimaryPreferred => "primaryPreferred",
            Self::Secondary => "secondary",
            Self::SecondaryPreferred => "secondaryPreferred",
            Self::Nearest => "nearest",
        }
    }
}

/// What of the database `mongodump` reads.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MongoScope {
    Database,
    /// The collections chosen, and the others of the database. One chosen is `--collection`; several are every other one
    /// `--excludeCollection`, since `mongodump` takes no list of collections to dump.
    Collections { selected: Vec<String>, others: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct MongoDumpOptions {
    pub scope: MongoScope,
    /// One archive file (`--archive`), else a folder (`--out`).
    pub archive: bool,
    pub gzip: bool,
    /// An Extended JSON filter, for one collection (written to a private file: `--queryFile`).
    pub query: Option<String>,
    pub read_preference: Option<ReadPreference>,
    pub parallel_collections: Option<u32>,
}

impl Default for MongoDumpOptions {
    fn default() -> Self {
        Self { scope: MongoScope::Database, archive: false, gzip: false, query: None, read_preference: None, parallel_collections: None }
    }
}

impl MongoDumpOptions {
    /// The filter, when there is one (a blank one is none).
    pub fn filter(&self) -> Option<&str> {
        self.query.as_deref().map(str::trim).filter(|query| !query.is_empty())
    }

    pub fn validate(&self) -> Result<(), OptionsError> {
        if let Some(jobs) = self.parallel_collections {
            if !(1..=MAX_JOBS).contains(&jobs) {
                return Err(OptionsError::JobsRange(jobs));
            }
        }
        let one_collection = match &self.scope {
            MongoScope::Database => false,
            MongoScope::Collections { selected, .. } if selected.is_empty() => return Err(OptionsError::NothingSelected),
            MongoScope::Collections { selected, .. } => selected.len() == 1,
        };
        match self.filter() {
            None => Ok(()),
            Some(_) if !one_collection => Err(OptionsError::QueryNeedsOneCollection),
            Some(query) if serde_json::from_str::<serde_json::Value>(query).is_ok_and(|value| value.is_object()) => Ok(()),
            Some(_) => Err(OptionsError::QueryNotJson),
        }
    }
}

/// `mongodump` of `database` into `output` (a folder, or the archive file). `config` is the private file that holds the address, as
/// `--config`; `query_file` the private file of the filter.
pub fn mongo_dump(tool: &Found, config: &Path, database: &str, options: &MongoDumpOptions, query_file: Option<&Path>, output: &Path) -> Result<Invocation, OptionsError> {
    options.validate()?;
    let mut args: Vec<OsString> = vec![arg("config", config), arg("db", database)];
    match &options.scope {
        MongoScope::Database => {}
        MongoScope::Collections { selected, .. } if selected.len() == 1 => args.push(arg("collection", &selected[0])),
        MongoScope::Collections { others, .. } => args.extend(others.iter().map(|name| arg("excludeCollection", name))),
    }
    args.push(arg(if options.archive { "archive" } else { "out" }, output));
    if options.gzip {
        args.push("--gzip".into());
    }
    args.extend(query_file.map(|file| arg("queryFile", file)));
    args.extend(options.read_preference.map(|mode| arg("readPreference", mode.mode())));
    args.extend(options.parallel_collections.map(|jobs| arg("numParallelCollections", jobs.to_string())));
    Ok(Invocation { program: tool.path.clone(), args, env: Vec::new(), env_remove: &[] })
}

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct MongoRestoreOptions {
    /// The backup is one archive file (`--archive`), else a folder (`--dir`).
    pub archive: bool,
    pub gzip: bool,
    /// Drop each collection before it is restored.
    pub drop: bool,
    /// Namespace patterns to restore (`shop.orders`, `shop.*`); none: everything in the backup.
    pub ns_include: Vec<String>,
    /// `(database in the backup, database to restore into)`.
    pub into: Option<(String, String)>,
    pub no_index_restore: bool,
    pub stop_on_error: bool,
    /// Read the backup and say what would be restored, writing nothing.
    pub dry_run: bool,
}

/// `mongorestore` of `backup` (an archive file or a folder). `config` is the private file that holds the address, as `--config`.
pub fn mongo_restore(tool: &Found, config: &Path, options: &MongoRestoreOptions, backup: &Path) -> Invocation {
    let mut args: Vec<OsString> = vec![arg("config", config), arg(if options.archive { "archive" } else { "dir" }, backup)];
    if options.gzip {
        args.push("--gzip".into());
    }
    if options.drop {
        args.push("--drop".into());
    }
    if let Some((from, to)) = &options.into {
        // The database that moves is the only one restored, unless the patterns say more.
        if options.ns_include.is_empty() {
            args.push(arg("nsInclude", format!("{from}.*")));
        }
        args.push(arg("nsFrom", format!("{from}.*")));
        args.push(arg("nsTo", format!("{to}.*")));
    }
    args.extend(options.ns_include.iter().map(|pattern| arg("nsInclude", pattern)));
    for (on, flag) in [(options.no_index_restore, "--noIndexRestore"), (options.stop_on_error, "--stopOnError"), (options.dry_run, "--dryRun")] {
        if on {
            args.push(flag.into());
        }
    }
    Invocation { program: tool.path.clone(), args, env: Vec::new(), env_remove: &[] }
}

// ---- gbak ---------------------------------------------------------------------------------------------------

/// Firebird variables that would change as whom `gbak` connects.
const FIREBIRD_ENV_REMOVE: &[&str] = &["ISC_USER", "ISC_PASSWORD", "ISC_PATH"];

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct FirebirdBackupOptions {
    /// The structure only, no rows (`-metadata`).
    pub metadata_only: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct FirebirdRestoreOptions {
    /// Replace the database when there is one (`-replace`); else it is created (`-create`) and an existing one is refused.
    pub replace: bool,
    /// Where on the server the database is made, a path or an alias; none: the connection's own database.
    pub into: Option<String>,
}

/// The value of `name` in a URI's query, as `gbak` is given it.
fn query_value(query: &str, name: &str) -> Option<String> {
    url::form_urlencoded::parse(query.as_bytes()).find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.into_owned()).filter(|value| !value.is_empty())
}

/// The connection asks for `wire_crypt=required`. `gbak` has no option for it: it encrypts as its own `firebird.conf` says (`WireCrypt`),
/// so a backup or restore may go over a server's unencrypted port where the connection itself would refuse to.
pub fn gbak_wire_crypt_required(endpoint: &Endpoint) -> bool {
    ["wire_crypt", "wirecrypt"].iter().any(|name| query_value(&endpoint.query, name).is_some_and(|value| value.eq_ignore_ascii_case("required")))
}

/// `host/port:path`, the way `gbak` names a database on a server. `database` is a path on the server or an alias.
pub fn gbak_database(endpoint: &Endpoint, database: &str) -> Result<String, OptionsError> {
    if endpoint.host.is_empty() {
        return Err(OptionsError::Firebird("gbak needs the server's host: the connection names none."));
    }
    if endpoint.host.contains(':') {
        return Err(OptionsError::Firebird("gbak is given a server by name: an IPv6 address cannot be used here. Use the host's name in the connection."));
    }
    if database.is_empty() || database.chars().any(char::is_control) {
        return Err(OptionsError::Firebird("The database is a path on the server or an alias, with no control characters."));
    }
    Ok(match endpoint.port {
        Some(port) => format!("{}/{port}:{database}", endpoint.host),
        None => format!("{}:{database}", endpoint.host),
    })
}

/// The account (in the environment), the file `gbak` reads the password from, and the role. The password is only in `passfile`
/// (see [`super::secrets::gbak_password`]), never on the command line or in the environment: `ISC_PASSWORD` is removed for the child.
fn gbak_login(endpoint: &Endpoint, passfile: Option<&Path>, args: &mut Vec<OsString>, env: &mut Vec<(&'static str, OsString)>) {
    if let Some(user) = &endpoint.user {
        env.push(("ISC_USER", user.into()));
    }
    if let Some(passfile) = passfile {
        args.extend(["-fetch_password".into(), passfile.into()]);
    }
    if let Some(role) = query_value(&endpoint.query, "role") {
        args.extend(["-role".into(), role.into()]);
    }
}

/// `gbak -b` of `endpoint`'s database into `output`, a file on this computer (a backup without `-se` is written by the client).
pub fn gbak_backup(tool: &Found, endpoint: &Endpoint, passfile: Option<&Path>, options: &FirebirdBackupOptions, output: &Path) -> Result<Invocation, OptionsError> {
    let (mut args, mut env) = (vec!["-b".into(), "-v".into()], Vec::new());
    if options.metadata_only {
        args.push("-m".into());
    }
    gbak_login(endpoint, passfile, &mut args, &mut env);
    args.push(gbak_database(endpoint, &endpoint.database)?.into());
    args.push(output.into());
    Ok(Invocation { program: tool.path.clone(), args, env, env_remove: FIREBIRD_ENV_REMOVE })
}

/// Whether `target` starts with the name of a server (`host:`, `host/3050:`, `inet://host/`): `gbak` would read it as one more hop,
/// as the connection's own host and port are put before the target. A Windows drive (`C:/data/x.fdb`) is a path.
fn has_host_prefix(target: &str) -> bool {
    let Some(colon) = target.find(':') else { return false };
    let (before, after) = (&target[..colon], &target[colon + 1..]);
    let drive = before.len() == 1 && before.chars().all(|ch| ch.is_ascii_alphabetic()) && after.starts_with(['/', '\\']);
    // `host/port:` has a `/` before the colon; a path (`/data/a:b.fdb`, `C:\data`) has one before any host name there could be.
    let with_port = before.split_once('/').is_some_and(|(host, port)| !host.is_empty() && !host.contains('\\') && !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()));
    (!before.contains(['/', '\\']) || with_port) && !drive
}

/// `gbak -c` (or `-rep`) of the backup file `archive` into the database `options.into` names, else `endpoint`'s own.
pub fn gbak_restore(tool: &Found, endpoint: &Endpoint, passfile: Option<&Path>, options: &FirebirdRestoreOptions, archive: &Path) -> Result<Invocation, OptionsError> {
    let (mut args, mut env) = (vec![if options.replace { "-rep" } else { "-c" }.into(), "-v".into()], Vec::new());
    gbak_login(endpoint, passfile, &mut args, &mut env);
    let typed = options.into.as_deref().map(str::trim).filter(|path| !path.is_empty());
    if typed.is_some_and(has_host_prefix) {
        return Err(OptionsError::Firebird("The database to make is a path on the connection's server (or an alias): it must not start with a server name and a colon, like `host:`. To restore on another server, connect to it."));
    }
    let database = typed.unwrap_or(&endpoint.database);
    args.push(archive.into());
    args.push(gbak_database(endpoint, database)?.into());
    Ok(Invocation { program: tool.path.clone(), args, env, env_remove: FIREBIRD_ENV_REMOVE })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::tools::{Tool, ToolVersion, Version};

    fn found(tool: Tool, family: Family, major: u32) -> Found {
        Found { tool, path: PathBuf::from(format!("/opt/bin/{}", tool.program())), version: ToolVersion { family, version: Version { major, minor: 0, patch: 36 } } }
    }

    fn pg_endpoint() -> Endpoint {
        Endpoint::parse(ConnectionKind::Postgres, "postgres://ann:hunter2-pass@db.example.com:6543/sales?sslmode=verify-full&sslrootcert=/ca.pem&sslcert=/c.pem&sslkey=/k.pem&hostaddr=127.0.0.1").unwrap()
    }

    fn text(invocation: &Invocation) -> Vec<String> {
        invocation.args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect()
    }

    fn env(invocation: &Invocation, name: &str) -> Option<String> {
        invocation.env.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string_lossy().into_owned())
    }

    #[test]
    fn pg_dump_gets_the_connection_the_format_and_every_option_as_separate_arguments() {
        let options = PgDumpOptions {
            format: PgFormat::Directory,
            content: Content::SchemaOnly,
            scope: PgScope::Tables(vec![("public".into(), "Orders".into()), ("we\"ird".into(), "a.b".into())]),
            no_owner: true,
            no_privileges: true,
            compression: Some(5),
            jobs: Some(4),
            ..PgDumpOptions::default()
        };
        let invocation = pg_dump(&found(Tool::PgDump, Family::Postgres, 17), &pg_endpoint(), "sales", Some(Path::new("/tmp/p/pgpass")), &options, Path::new("/out/dir")).unwrap();
        assert_eq!(
            text(&invocation),
            [
                "--host=db.example.com",
                "--port=6543",
                "--username=ann",
                "--no-password",
                "--dbname=dbname='sales'",
                "--format=d",
                "--file=/out/dir",
                "--schema-only",
                "--table=\"public\".\"Orders\"",
                "--table=\"we\"\"ird\".\"a.b\"",
                "--no-owner",
                "--no-privileges",
                "--compress=5",
                "--jobs=4",
                "--verbose",
            ]
        );
        assert_eq!(env(&invocation, "PGPASSFILE").as_deref(), Some("/tmp/p/pgpass"));
        assert_eq!(env(&invocation, "PGSSLMODE").as_deref(), Some("verify-full"));
        assert_eq!(env(&invocation, "PGHOSTADDR").as_deref(), Some("127.0.0.1"));
        assert_eq!((env(&invocation, "PGSSLROOTCERT").as_deref(), env(&invocation, "PGSSLCERT").as_deref(), env(&invocation, "PGSSLKEY").as_deref()), (Some("/ca.pem"), Some("/c.pem"), Some("/k.pem")));
        assert!(invocation.env_remove.contains(&"PGPASSWORD"), "a PGPASSWORD of the user's shell must not win over the connection's");
    }

    fn firebird_endpoint(uri: &str) -> Endpoint {
        Endpoint::parse(ConnectionKind::Firebird, uri).unwrap()
    }

    #[test]
    fn gbak_gets_the_server_and_database_the_file_the_account_and_the_password_file() {
        let tool = found(Tool::Gbak, Family::Firebird, 5);
        let endpoint = firebird_endpoint("firebird://SYSDBA:hunter2-pass@db.example.com:3051//var/lib/firebird/data/ledger.fdb?role=AUDIT&wire_crypt=required");
        let passfile = Some(Path::new("/tmp/p/gbak.pw"));
        let backup = gbak_backup(&tool, &endpoint, passfile, &FirebirdBackupOptions::default(), Path::new("/out/ledger.fbk")).unwrap();
        assert_eq!(
            text(&backup),
            ["-b", "-v", "-fetch_password", "/tmp/p/gbak.pw", "-role", "AUDIT", "db.example.com/3051:/var/lib/firebird/data/ledger.fdb", "/out/ledger.fbk"]
        );
        // The account is in the environment; the password is in the file and nowhere else: not on the command line, not in the
        // environment (`ISC_PASSWORD` of the user's shell is removed), not in what the debug text shows.
        assert_eq!((env(&backup, "ISC_USER").as_deref(), env(&backup, "ISC_PASSWORD").as_deref()), (Some("SYSDBA"), None));
        assert!(!format!("{} {:?} {:?}", backup.command_line(), backup.args, backup).contains("hunter2"));
        assert!(["ISC_USER", "ISC_PASSWORD"].iter().all(|name| backup.env_remove.contains(name)), "the shell's own account must not win");
        let metadata = gbak_backup(&tool, &endpoint, passfile, &FirebirdBackupOptions { metadata_only: true }, Path::new("/out/a.fbk")).unwrap();
        assert_eq!(&text(&metadata)[..3], ["-b", "-v", "-m"]);
        // No port: the server's default; an alias is a name, not a path; no password, no file option.
        let alias = gbak_backup(&tool, &firebird_endpoint("firebird://u@h/employee"), None, &FirebirdBackupOptions::default(), Path::new("/o.fbk")).unwrap();
        assert_eq!(text(&alias), ["-b", "-v", "h:employee", "/o.fbk"]);
        // The connection's wire_crypt=required is said, since gbak does not apply it.
        assert!(gbak_wire_crypt_required(&endpoint));
        assert!(!gbak_wire_crypt_required(&firebird_endpoint("firebird://u@h/employee?wire_crypt=enabled")) && !gbak_wire_crypt_required(&firebird_endpoint("firebird://u@h/employee")));
    }

    #[test]
    fn the_debug_text_of_a_command_hides_the_values_of_its_environment() {
        let invocation = Invocation {
            program: "/usr/bin/tool".into(),
            args: vec!["-x".into()],
            env: vec![("TOOL_PASSWORD", "hunter2-pass".into()), ("TOOL_USER", "ann".into())],
            env_remove: &[],
        };
        let shown = format!("{invocation:?}");
        assert!(!shown.contains("hunter2") && !shown.contains("ann\""), "{shown}");
        assert!(shown.contains("TOOL_PASSWORD=***") && shown.contains("/usr/bin/tool") && shown.contains("-x"), "{shown}");
    }

    #[test]
    fn gbak_restores_by_creating_a_database_and_replaces_one_only_when_asked() {
        let tool = found(Tool::Gbak, Family::Firebird, 5);
        let endpoint = firebird_endpoint("firebird://SYSDBA:hunter2-pass@h:3050//data/app.fdb");
        let passfile = Some(Path::new("/tmp/p/gbak.pw"));
        let create = gbak_restore(&tool, &endpoint, passfile, &FirebirdRestoreOptions::default(), Path::new("/in/app.fbk")).unwrap();
        assert_eq!(text(&create), ["-c", "-v", "-fetch_password", "/tmp/p/gbak.pw", "/in/app.fbk", "h/3050:/data/app.fdb"]);
        let replace = gbak_restore(&tool, &endpoint, passfile, &FirebirdRestoreOptions { replace: true, into: Some("  /data/copy.fdb ".into()) }, Path::new("/in/app.fbk")).unwrap();
        assert_eq!(text(&replace), ["-rep", "-v", "-fetch_password", "/tmp/p/gbak.pw", "/in/app.fbk", "h/3050:/data/copy.fdb"]);
        assert_eq!(env(&replace, "ISC_PASSWORD"), None);
        assert!(!format!("{} {:?} {:?}", replace.command_line(), replace.args, replace).contains("hunter2"));
        // A blank target is the connection's own database.
        assert_eq!(text(&gbak_restore(&tool, &endpoint, None, &FirebirdRestoreOptions { replace: false, into: Some("   ".into()) }, Path::new("/a.fbk")).unwrap())[3], "h/3050:/data/app.fdb");
    }

    #[test]
    fn a_restore_target_with_a_server_prefix_is_refused_and_a_path_or_a_windows_drive_is_not() {
        let tool = found(Tool::Gbak, Family::Firebird, 5);
        let endpoint = firebird_endpoint("firebird://u@h:3050//data/app.fdb");
        let restore = |into: &str| gbak_restore(&tool, &endpoint, None, &FirebirdRestoreOptions { replace: false, into: Some(into.into()) }, Path::new("/a.fbk"));
        // `other:/path` would become `h/3050:other:/path`, a hop through the server to another one.
        for target in ["other:/path/x.fdb", "other/3050:/path/x.fdb", "other:x.fdb", " other:/path/x.fdb ", "inet://other/x.fdb", "xnet://x.fdb"] {
            assert!(matches!(restore(target), Err(OptionsError::Firebird(reason)) if reason.contains("server name")), "{target}");
        }
        // A path, an alias, a Windows drive (either slash) and a colon inside a path name.
        for (target, wanted) in [
            ("C:/data/x.fdb", "h/3050:C:/data/x.fdb"),
            ("d:\\data\\x.fdb", "h/3050:d:\\data\\x.fdb"),
            ("/data/a:b.fdb", "h/3050:/data/a:b.fdb"),
            ("\\\\share\\x.fdb", "h/3050:\\\\share\\x.fdb"),
            ("copy", "h/3050:copy"),
        ] {
            assert_eq!(text(&restore(target).unwrap())[3], wanted, "{target}");
        }
    }

    #[test]
    fn gbak_refuses_what_it_cannot_reach_before_anything_runs() {
        let tool = found(Tool::Gbak, Family::Firebird, 5);
        let backup = |endpoint: &Endpoint| gbak_backup(&tool, endpoint, None, &FirebirdBackupOptions::default(), Path::new("/o.fbk")).unwrap_err();
        assert!(matches!(backup(&firebird_endpoint("firebird:///data/app.fdb")), OptionsError::Firebird(reason) if reason.contains("host")));
        assert!(matches!(backup(&firebird_endpoint("firebird://u@[::1]:3050//data/app.fdb")), OptionsError::Firebird(reason) if reason.contains("IPv6")));
        let endpoint = firebird_endpoint("firebird://u@h//data/app.fdb");
        let restore = |into: &str| gbak_restore(&tool, &endpoint, None, &FirebirdRestoreOptions { replace: false, into: Some(into.into()) }, Path::new("/a.fbk"));
        assert!(matches!(restore("/data/a\nb.fdb"), Err(OptionsError::Firebird(_))));
        // A target that starts with a dash is still part of `host:path`, never an option.
        assert_eq!(text(&restore("-rep").unwrap())[3], "h:-rep");
    }

    #[test]
    fn no_password_is_on_any_command_line_or_in_the_environment() {
        let tool = found(Tool::PgDump, Family::Postgres, 17);
        let endpoint = pg_endpoint();
        let invocation = pg_dump(&tool, &endpoint, "sales", Some(Path::new("/tmp/p/pgpass")), &PgDumpOptions::default(), Path::new("/out/a.sql")).unwrap();
        let restore = pg_restore(&tool, &endpoint, "sales", Some(Path::new("/tmp/p/pgpass")), &PgRestoreOptions::default(), Path::new("/in/a.dump")).unwrap();
        let mysql_endpoint = Endpoint::parse(ConnectionKind::Mysql, "mysql://root:hunter2-pass@127.0.0.1:3306/shop").unwrap();
        let mysql = mysql_dump(&found(Tool::MysqlDump, Family::Mysql, 8), ConnectionKind::Mysql, Some(8), &mysql_endpoint, Path::new("/tmp/p/defaults"), &MysqlDumpOptions::default(), Path::new("/out/a.sql")).unwrap();
        for invocation in [invocation, restore, mysql] {
            let everything = format!("{} {:?} {:?}", invocation.command_line(), invocation.args, invocation.env);
            assert!(!everything.contains("hunter2"), "{everything}");
        }
    }

    #[test]
    fn plain_dumps_take_clean_and_create_and_archives_leave_them_to_the_restore() {
        let tool = found(Tool::PgDump, Family::Postgres, 17);
        let mut options = PgDumpOptions { clean: true, create: true, ..PgDumpOptions::default() };
        let plain = pg_dump(&tool, &pg_endpoint(), "sales", None, &options, Path::new("/o.sql")).unwrap();
        assert!(text(&plain).windows(3).any(|w| w == ["--clean", "--if-exists", "--create"]), "{:?}", text(&plain));
        options.format = PgFormat::Custom;
        let custom = pg_dump(&tool, &pg_endpoint(), "sales", None, &options, Path::new("/o.dump")).unwrap();
        assert!(!text(&custom).iter().any(|arg| arg == "--clean" || arg == "--create"), "pg_dump ignores them for an archive: {:?}", text(&custom));
        assert!(plain.env.iter().all(|(name, _)| *name != "PGPASSFILE"), "no password, no passfile");
    }

    #[test]
    fn options_that_cannot_work_together_are_refused_before_anything_runs() {
        let tool = found(Tool::PgDump, Family::Postgres, 17);
        let run = |options: PgDumpOptions| pg_dump(&tool, &pg_endpoint(), "sales", None, &options, Path::new("/o")).unwrap_err();
        assert_eq!(run(PgDumpOptions { compression: Some(10), format: PgFormat::Custom, ..PgDumpOptions::default() }), OptionsError::CompressionRange(10));
        assert_eq!(run(PgDumpOptions { compression: Some(3), ..PgDumpOptions::default() }), OptionsError::CompressionNeedsArchive);
        assert_eq!(run(PgDumpOptions { jobs: Some(4), format: PgFormat::Custom, ..PgDumpOptions::default() }), OptionsError::JobsNeedDirectory);
        assert_eq!(run(PgDumpOptions { jobs: Some(0), format: PgFormat::Directory, ..PgDumpOptions::default() }), OptionsError::JobsRange(0));
        assert_eq!(run(PgDumpOptions { clean: true, content: Content::DataOnly, ..PgDumpOptions::default() }), OptionsError::CleanWithDataOnly);
        assert_eq!(run(PgDumpOptions { scope: PgScope::Tables(Vec::new()), ..PgDumpOptions::default() }), OptionsError::NothingSelected);
        let restore = |options: PgRestoreOptions| pg_restore(&tool, &pg_endpoint(), "sales", None, &options, Path::new("/a")).unwrap_err();
        assert_eq!(restore(PgRestoreOptions { jobs: Some(4), single_transaction: true, ..PgRestoreOptions::default() }), OptionsError::JobsWithSingleTransaction);
        assert_eq!(restore(PgRestoreOptions { jobs: Some(65), ..PgRestoreOptions::default() }), OptionsError::JobsRange(65));
    }

    #[test]
    fn pg_restore_gets_its_options_the_selection_list_and_the_archive_last() {
        let options = PgRestoreOptions { clean: true, no_owner: true, single_transaction: true, jobs: None, list_file: Some(PathBuf::from("/tmp/p/toc.list")) };
        let invocation = pg_restore(&found(Tool::PgRestore, Family::Postgres, 17), &pg_endpoint(), "target", None, &options, Path::new("/in/a.dump")).unwrap();
        assert_eq!(
            text(&invocation),
            ["--host=db.example.com", "--port=6543", "--username=ann", "--no-password", "--dbname=dbname='target'", "--clean", "--if-exists", "--no-owner", "--single-transaction", "--use-list=/tmp/p/toc.list", "--verbose", "--", "/in/a.dump"]
        );
        let jobs = pg_restore(&found(Tool::PgRestore, Family::Postgres, 17), &pg_endpoint(), "target", None, &PgRestoreOptions { jobs: Some(3), ..PgRestoreOptions::default() }, Path::new("/in/dir")).unwrap();
        assert!(text(&jobs).contains(&"--jobs=3".to_owned()));
        let list = pg_restore_list(&found(Tool::PgRestore, Family::Postgres, 17), Path::new("/in/a.dump"));
        assert_eq!(text(&list), ["--list", "--", "/in/a.dump"]);
    }

    fn mysql_endpoint() -> Endpoint {
        Endpoint::parse(ConnectionKind::Mysql, "mysql://root:hunter2@127.0.0.1:3306/shop").unwrap()
    }

    #[test]
    fn mysqldump_has_the_option_file_first_and_each_option_where_it_belongs() {
        let tool = found(Tool::MysqlDump, Family::Mysql, 8);
        let defaults = Path::new("/tmp/p/defaults");
        let invocation = mysql_dump(&tool, ConnectionKind::Mysql, Some(8), &mysql_endpoint(), defaults, &MysqlDumpOptions::default(), Path::new("/out/shop.sql")).unwrap();
        assert_eq!(text(&invocation), ["--defaults-file=/tmp/p/defaults", "--single-transaction", "--routines", "--events", "--hex-blob", "--verbose", "--result-file=/out/shop.sql", "--databases", "--", "shop"]);

        let options = MysqlDumpOptions {
            scope: MysqlScope::Tables(vec!["orders".into(), "-odd name".into()]),
            single_transaction: false,
            routines: true,
            triggers: false,
            events: true,
            no_data: true,
            add_drop_table: false,
            extended_insert: false,
            create_database: true,
            add_drop_database: true,
        };
        let invocation = mysql_dump(&tool, ConnectionKind::Mysql, Some(8), &mysql_endpoint(), defaults, &options, Path::new("/out/shop.sql")).unwrap();
        assert_eq!(
            text(&invocation),
            [
                "--defaults-file=/tmp/p/defaults",
                "--routines",
                "--events",
                "--skip-triggers",
                "--no-data",
                "--skip-add-drop-table",
                "--skip-extended-insert",
                "--hex-blob",
                "--verbose",
                "--result-file=/out/shop.sql",
                "--",
                "shop",
                "orders",
                "-odd name"
            ]
        );
        assert_eq!(text(&invocation)[0], "--defaults-file=/tmp/p/defaults", "the option file is the first argument");

        let drop_database = MysqlDumpOptions { add_drop_database: true, ..MysqlDumpOptions::default() };
        let invocation = mysql_dump(&tool, ConnectionKind::Mysql, Some(8), &mysql_endpoint(), defaults, &drop_database, Path::new("/o.sql")).unwrap();
        assert_eq!(text(&invocation)[..2], ["--defaults-file=/tmp/p/defaults", "--add-drop-database"]);
        let no_create = MysqlDumpOptions { create_database: false, ..MysqlDumpOptions::default() };
        let invocation = mysql_dump(&tool, ConnectionKind::Mysql, Some(8), &mysql_endpoint(), defaults, &no_create, Path::new("/o.sql")).unwrap();
        assert_eq!(text(&invocation).last().map(String::as_str), Some("shop"));
        assert!(!text(&invocation).contains(&"--databases".to_owned()));
        let databases = text(&invocation);
        let with = text(&mysql_dump(&tool, ConnectionKind::Mysql, Some(8), &mysql_endpoint(), defaults, &MysqlDumpOptions::default(), Path::new("/o.sql")).unwrap());
        assert!(with.iter().position(|arg| arg == "--databases") < with.iter().position(|arg| arg == "--"), "--databases is an option and comes before the end of the options: {with:?}");
        let _ = databases;
        assert_eq!(mysql_dump(&tool, ConnectionKind::Mysql, Some(8), &mysql_endpoint(), defaults, &MysqlDumpOptions { scope: MysqlScope::Tables(Vec::new()), ..MysqlDumpOptions::default() }, Path::new("/o.sql")).unwrap_err(), OptionsError::NothingSelected);
    }

    #[test]
    fn a_mysql_8_client_against_mariadb_skips_the_column_statistics_mariadb_does_not_have() {
        let defaults = Path::new("/d");
        let run = |tool: Found, server| text(&mysql_dump(&tool, server, Some(8), &mysql_endpoint(), defaults, &MysqlDumpOptions::default(), Path::new("/o.sql")).unwrap());
        assert!(run(found(Tool::MysqlDump, Family::Mysql, 8), ConnectionKind::Mariadb).contains(&"--column-statistics=0".to_owned()));
        assert!(!run(found(Tool::MysqlDump, Family::Mysql, 8), ConnectionKind::Mysql).contains(&"--column-statistics=0".to_owned()));
        assert!(!run(found(Tool::MariadbDump, Family::Mariadb, 11), ConnectionKind::Mariadb).contains(&"--column-statistics=0".to_owned()));
    }

    fn mongo_found(tool: Tool) -> Found {
        Found { tool, path: PathBuf::from(format!("/opt/bin/{}", tool.program())), version: ToolVersion { family: Family::Mongo, version: Version { major: 100, minor: 9, patch: 4 } } }
    }

    #[test]
    fn mongodump_gets_the_config_the_database_the_scope_and_every_option_as_separate_arguments() {
        let tool = mongo_found(Tool::MongoDump);
        let config = Path::new("/tmp/p/mongo.yaml");
        let args = |options: &MongoDumpOptions, query: Option<&Path>, output: &str| text(&mongo_dump(&tool, config, "shop", options, query, Path::new(output)).unwrap());

        // The whole database into a folder: nothing else.
        assert_eq!(args(&MongoDumpOptions::default(), None, "/out/dump"), ["--config=/tmp/p/mongo.yaml", "--db=shop", "--out=/out/dump"]);
        // An archive with gzip, a read preference and parallel collections.
        let options = MongoDumpOptions { archive: true, gzip: true, read_preference: Some(ReadPreference::SecondaryPreferred), parallel_collections: Some(8), ..MongoDumpOptions::default() };
        assert_eq!(args(&options, None, "/out/shop.archive"), ["--config=/tmp/p/mongo.yaml", "--db=shop", "--archive=/out/shop.archive", "--gzip", "--readPreference=secondaryPreferred", "--numParallelCollections=8"]);
        // Several collections: one run, every other one excluded.
        let several = MongoDumpOptions { scope: MongoScope::Collections { selected: vec!["orders".into(), "items".into()], others: vec!["logs".into(), "-odd=name".into()] }, ..MongoDumpOptions::default() };
        assert_eq!(args(&several, None, "/out/dump"), ["--config=/tmp/p/mongo.yaml", "--db=shop", "--excludeCollection=logs", "--excludeCollection=-odd=name", "--out=/out/dump"]);
        // One collection with a filter.
        let one = MongoDumpOptions { scope: MongoScope::Collections { selected: vec!["orders".into()], others: vec!["items".into()] }, query: Some("{\"status\": \"active\"}".into()), ..MongoDumpOptions::default() };
        assert_eq!(args(&one, Some(Path::new("/tmp/p/query.json")), "/out/dump"), ["--config=/tmp/p/mongo.yaml", "--db=shop", "--collection=orders", "--out=/out/dump", "--queryFile=/tmp/p/query.json"]);
    }

    #[test]
    fn mongodump_options_that_cannot_work_together_are_refused_before_anything_runs() {
        let tool = mongo_found(Tool::MongoDump);
        let run = |options: MongoDumpOptions| mongo_dump(&tool, Path::new("/c"), "shop", &options, None, Path::new("/o")).unwrap_err();
        let collections = |selected: &[&str]| MongoScope::Collections { selected: selected.iter().map(|name| (*name).to_owned()).collect(), others: Vec::new() };
        assert_eq!(run(MongoDumpOptions { scope: collections(&[]), ..MongoDumpOptions::default() }), OptionsError::NothingSelected);
        assert_eq!(run(MongoDumpOptions { query: Some("{}".into()), ..MongoDumpOptions::default() }), OptionsError::QueryNeedsOneCollection);
        assert_eq!(run(MongoDumpOptions { scope: collections(&["a", "b"]), query: Some("{}".into()), ..MongoDumpOptions::default() }), OptionsError::QueryNeedsOneCollection);
        assert_eq!(run(MongoDumpOptions { scope: collections(&["a"]), query: Some("[1]".into()), ..MongoDumpOptions::default() }), OptionsError::QueryNotJson);
        assert_eq!(run(MongoDumpOptions { scope: collections(&["a"]), query: Some("{status: active}".into()), ..MongoDumpOptions::default() }), OptionsError::QueryNotJson);
        assert_eq!(run(MongoDumpOptions { parallel_collections: Some(0), ..MongoDumpOptions::default() }), OptionsError::JobsRange(0));
        // A blank filter is no filter, and Extended JSON is JSON.
        let ok = |query: &str| MongoDumpOptions { scope: collections(&["a"]), query: Some(query.into()), ..MongoDumpOptions::default() }.validate();
        assert!(ok("  ").is_ok() && ok("{\"day\": {\"$gte\": {\"$date\": \"2024-01-01T00:00:00Z\"}}}").is_ok());
        assert!(MongoDumpOptions { query: Some("  ".into()), ..MongoDumpOptions::default() }.validate().is_ok(), "a blank filter does not need a collection");
    }

    #[test]
    fn mongorestore_gets_the_backup_and_its_options_and_a_database_is_moved_with_nsfrom_and_nsto() {
        let tool = mongo_found(Tool::MongoRestore);
        let config = Path::new("/tmp/p/mongo.yaml");
        let plain = mongo_restore(&tool, config, &MongoRestoreOptions::default(), Path::new("/in/dump"));
        assert_eq!(text(&plain), ["--config=/tmp/p/mongo.yaml", "--dir=/in/dump"]);
        let options = MongoRestoreOptions {
            archive: true,
            gzip: true,
            drop: true,
            ns_include: vec!["shop.orders".into(), "shop.items".into()],
            into: None,
            no_index_restore: true,
            stop_on_error: true,
            dry_run: true,
        };
        let full = mongo_restore(&tool, config, &options, Path::new("/in/shop.archive"));
        assert_eq!(
            text(&full),
            ["--config=/tmp/p/mongo.yaml", "--archive=/in/shop.archive", "--gzip", "--drop", "--nsInclude=shop.orders", "--nsInclude=shop.items", "--noIndexRestore", "--stopOnError", "--dryRun"]
        );
        // Into another database: only that database, renamed.
        let moved = MongoRestoreOptions { into: Some(("shop".into(), "shop_copy".into())), ..MongoRestoreOptions::default() };
        assert_eq!(text(&mongo_restore(&tool, config, &moved, Path::new("/in/dump"))), ["--config=/tmp/p/mongo.yaml", "--dir=/in/dump", "--nsInclude=shop.*", "--nsFrom=shop.*", "--nsTo=shop_copy.*"]);
        let narrowed = MongoRestoreOptions { into: Some(("shop".into(), "shop_copy".into())), ns_include: vec!["shop.orders".into()], ..MongoRestoreOptions::default() };
        assert_eq!(text(&mongo_restore(&tool, config, &narrowed, Path::new("/in/dump"))), ["--config=/tmp/p/mongo.yaml", "--dir=/in/dump", "--nsFrom=shop.*", "--nsTo=shop_copy.*", "--nsInclude=shop.orders"]);
    }

    #[test]
    fn no_mongo_command_line_or_environment_holds_the_address() {
        let dump = mongo_dump(&mongo_found(Tool::MongoDump), Path::new("/tmp/p/mongo.yaml"), "shop", &MongoDumpOptions::default(), None, Path::new("/o")).unwrap();
        let restore = mongo_restore(&mongo_found(Tool::MongoRestore), Path::new("/tmp/p/mongo.yaml"), &MongoRestoreOptions::default(), Path::new("/i"));
        for invocation in [dump, restore] {
            let everything = format!("{} {:?} {:?}", invocation.command_line(), invocation.args, invocation.env);
            assert!(!everything.contains("mongodb://") && !everything.contains("--uri") && !everything.contains("password"), "{everything}");
            assert!(invocation.env.is_empty());
        }
    }

    #[test]
    fn the_command_line_of_the_log_quotes_what_has_blanks() {
        let invocation = Invocation { program: PathBuf::from("/opt/bin/pg_dump"), args: vec!["--file=/a b/c.sql".into(), "--verbose".into()], env: Vec::new(), env_remove: &[] };
        assert_eq!(invocation.command_line(), "pg_dump \"--file=/a b/c.sql\" --verbose");
    }

    #[test]
    fn a_database_name_is_never_read_as_a_connection_string() {
        let tool = found(Tool::PgDump, Family::Postgres, 17);
        let endpoint = pg_endpoint();
        for (name, expected) in [
            ("sales", "--dbname=dbname='sales'"),
            ("realdb sslmode=disable", "--dbname=dbname='realdb sslmode=disable'"),
            ("a=b", "--dbname=dbname='a=b'"),
            ("postgresql://evil@elsewhere/db", "--dbname=dbname='postgresql://evil@elsewhere/db'"),
            ("it's a \\ name", "--dbname=dbname='it\\'s a \\\\ name'"),
        ] {
            let dump = pg_dump(&tool, &endpoint, name, None, &PgDumpOptions::default(), Path::new("/o.sql")).unwrap();
            let restore = pg_restore(&found(Tool::PgRestore, Family::Postgres, 17), &endpoint, name, None, &PgRestoreOptions::default(), Path::new("/a.dump")).unwrap();
            for invocation in [dump, restore] {
                let args = text(&invocation);
                assert!(args.contains(&expected.to_owned()), "{name}: {args:?}");
                assert_eq!(args.iter().filter(|arg| arg.starts_with("--dbname=")).count(), 1);
            }
        }
    }

    #[test]
    fn the_option_file_of_a_mysql_client_is_the_only_one_read_and_the_login_file_is_pointed_away() {
        let tool = found(Tool::MysqlDump, Family::Mysql, 8);
        let invocation = mysql_dump(&tool, ConnectionKind::Mysql, Some(8), &mysql_endpoint(), Path::new("/tmp/p/client.cnf"), &MysqlDumpOptions::default(), Path::new("/o.sql")).unwrap();
        assert_eq!(text(&invocation)[0], "--defaults-file=/tmp/p/client.cnf", "--defaults-extra-file would be read before ~/.my.cnf, which could override it");
        assert!(!text(&invocation).iter().any(|arg| arg.contains("defaults-extra-file")));
        let no_login_file = Path::new("/tmp/p").join("no-login.cnf").to_string_lossy().into_owned();
        assert_eq!(env(&invocation, "MYSQL_TEST_LOGIN_FILE").as_deref(), Some(no_login_file.as_str()), "~/.mylogin.cnf is read last and could override the host and the TLS mode");
        for variable in ["MYSQL_HOME", "MYSQL_PWD", "MYSQL_HOST", "MYSQL_GROUP_SUFFIX"] {
            assert!(invocation.env_remove.contains(&variable), "{variable}");
        }
    }

    #[test]
    fn libpq_variables_that_change_trust_or_the_connection_are_cleaned_from_the_environment() {
        let invocation = pg_dump(&found(Tool::PgDump, Family::Postgres, 17), &pg_endpoint(), "sales", None, &PgDumpOptions::default(), Path::new("/o.sql")).unwrap();
        for variable in ["PGGSSENCMODE", "PGSSLNEGOTIATION", "PGSSLCERTMODE", "PGREQUIREAUTH", "PGCHANNELBINDING", "PGTARGETSESSIONATTRS", "PGSSLCRLDIR", "PGSSLCRL", "PGSSLMINPROTOCOLVERSION", "PGSSLMAXPROTOCOLVERSION", "PGSERVICE", "PGSERVICEFILE", "PGSYSCONFDIR"] {
            assert!(invocation.env_remove.contains(&variable), "{variable}");
        }
        assert!(!invocation.env_remove.contains(&"PGPASSCOMMAND"), "not a libpq variable");
    }

    #[test]
    fn column_statistics_are_skipped_for_every_server_that_has_none_and_only_for_clients_that_know_the_option() {
        let args = |tool: Found, server, major| text(&mysql_dump(&tool, server, major, &mysql_endpoint(), Path::new("/d"), &MysqlDumpOptions::default(), Path::new("/o.sql")).unwrap());
        let flag = "--column-statistics=0".to_owned();
        assert!(args(found(Tool::MysqlDump, Family::Mysql, 8), ConnectionKind::Mysql, Some(5)).contains(&flag), "a MySQL 5.7 server has no column statistics");
        assert!(!args(found(Tool::MysqlDump, Family::Mysql, 8), ConnectionKind::Mysql, Some(8)).contains(&flag));
        assert!(!args(found(Tool::MysqlDump, Family::Mysql, 8), ConnectionKind::Mysql, None).contains(&flag), "unknown server: the client's default");
        let old_client = Found { version: ToolVersion { family: Family::Mysql, version: Version { major: 5, minor: 7, patch: 40 } }, ..found(Tool::MysqlDump, Family::Mysql, 8) };
        assert!(!args(old_client, ConnectionKind::Mariadb, Some(11)).contains(&flag), "a 5.7 client does not know the option");
    }
}
