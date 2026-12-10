//! A backup chosen to restore: which kind it is (a `pg_dump` archive, a `mongodump` archive or folder, a `gbak` file), and the table of contents of
//! a `pg_dump` archive as `pg_restore --list` prints it, so the user can choose what is restored (`pg_restore --use-list`).

use std::collections::HashSet;
use std::io::Read as _;
use std::path::Path;

/// What a file chosen for a restore is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveKind {
    /// `pg_dump --format=custom` (starts with `PGDMP`).
    Custom,
    /// `pg_dump --format=tar`.
    Tar,
    /// `pg_dump --format=directory` (a directory with a `toc.dat`).
    Directory,
    /// An SQL script: not for `pg_restore`.
    Plain,
    /// `mongodump --archive`.
    MongoArchive,
    /// `mongodump --archive --gzip`: the whole file is gzip.
    MongoGzipArchive,
    /// `mongodump --out`: a folder of `<database>/<collection>.bson`.
    MongoDirectory,
    /// `gbak -b`: Firebird's backup file (`.fbk`).
    Firebird,
}

impl ArchiveKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Custom => "custom archive",
            Self::Tar => "tar archive",
            Self::Directory => "directory archive",
            Self::Plain => "SQL script",
            Self::MongoArchive => "mongodump archive",
            Self::MongoGzipArchive => "mongodump archive (gzip)",
            Self::MongoDirectory => "mongodump folder",
            Self::Firebird => "gbak backup",
        }
    }

    /// For `pg_restore`.
    pub fn is_postgres(self) -> bool {
        matches!(self, Self::Custom | Self::Tar | Self::Directory)
    }

    /// For `mongorestore`.
    pub fn is_mongo(self) -> bool {
        matches!(self, Self::MongoArchive | Self::MongoGzipArchive | Self::MongoDirectory)
    }

    /// For `gbak`.
    pub fn is_firebird(self) -> bool {
        self == Self::Firebird
    }
}

/// The first bytes of a `gbak` backup file (the same on Firebird 3, 4 and 5: the fourth says which backup format).
const GBAK_MAGIC: [u8; 3] = [0x00, 0x02, 0x04];

/// The first bytes of a `mongodump --archive`: the magic number `0x8199e26d`, which the tool writes little-endian (the other order is
/// accepted too).
const MONGO_ARCHIVE_MAGIC: [[u8; 4]; 2] = [[0x6d, 0xe2, 0x99, 0x81], [0x81, 0x99, 0xe2, 0x6d]];

/// Whether `dir` holds `.bson` files, directly (a database's folder) or in a folder of its own (a dump folder).
fn holds_bson(dir: &Path) -> bool {
    let is_bson = |path: &Path| path.extension().is_some_and(|extension| extension == "bson" || (extension == "gz" && path.file_stem().is_some_and(|stem| Path::new(stem).extension().is_some_and(|inner| inner == "bson"))));
    let Ok(entries) = std::fs::read_dir(dir) else { return false };
    entries.flatten().take(10_000).any(|entry| {
        let path = entry.path();
        if path.is_dir() {
            std::fs::read_dir(&path).into_iter().flatten().flatten().take(10_000).any(|inner| is_bson(&inner.path()))
        } else {
            is_bson(&path)
        }
    })
}

/// Looks at `path`: the first bytes of a file, the `toc.dat` of a directory.
pub fn detect_archive(path: &Path) -> std::io::Result<ArchiveKind> {
    if path.is_dir() {
        return if path.join("toc.dat").is_file() {
            Ok(ArchiveKind::Directory)
        } else if holds_bson(path) {
            Ok(ArchiveKind::MongoDirectory)
        } else {
            Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "this folder is neither a pg_dump directory archive (no toc.dat) nor a mongodump folder (no .bson files)"))
        };
    }
    let mut head = Vec::with_capacity(512);
    std::fs::File::open(path)?.take(512).read_to_end(&mut head)?;
    Ok(if head.starts_with(b"PGDMP") {
        ArchiveKind::Custom
    } else if MONGO_ARCHIVE_MAGIC.iter().any(|magic| head.starts_with(magic)) {
        ArchiveKind::MongoArchive
    } else if head.starts_with(&[0x1f, 0x8b]) {
        // The only gzip file this tool makes a backup of is `mongodump --archive --gzip`.
        ArchiveKind::MongoGzipArchive
    } else if head.get(257..262) == Some(b"ustar".as_slice()) {
        ArchiveKind::Tar
    } else if head.starts_with(&GBAK_MAGIC) || path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("fbk")) {
        ArchiveKind::Firebird
    } else {
        ArchiveKind::Plain
    })
}

/// The kinds of object a table of contents names, longest first where one is the start of another.
const DESCRIPTIONS: &[&str] = &[
    "TEXT SEARCH CONFIGURATION",
    "TEXT SEARCH DICTIONARY",
    "TEXT SEARCH TEMPLATE",
    "TEXT SEARCH PARSER",
    "PUBLICATION TABLES IN SCHEMA",
    "REFRESH MATERIALIZED VIEW",
    "MATERIALIZED VIEW DATA",
    "FOREIGN DATA WRAPPER",
    "PROCEDURAL LANGUAGE",
    "SEQUENCE OWNED BY",
    "MATERIALIZED VIEW",
    "PUBLICATION TABLE",
    "OPERATOR FAMILY",
    "OPERATOR CLASS",
    "CHECK CONSTRAINT",
    "FK CONSTRAINT",
    "EVENT TRIGGER",
    "FOREIGN TABLE",
    "ACCESS METHOD",
    "SEQUENCE SET",
    "ROW SECURITY",
    "LARGE OBJECT",
    "DEFAULT ACL",
    "USER MAPPING",
    "INDEX ATTACH",
    "TABLE ATTACH",
    "SHELL TYPE",
    "TABLE DATA",
    "CONSTRAINT",
    "COLLATION",
    "CONVERSION",
    "STATISTICS",
    "SUBSCRIPTION",
    "TRANSFORM",
    "AGGREGATE",
    "PUBLICATION",
    "SEARCHPATH",
    "STDSTRINGS",
    "ENCODING",
    "EXTENSION",
    "SEQUENCE",
    "FUNCTION",
    "PROCEDURE",
    "OPERATOR",
    "DATABASE",
    "DEFAULT",
    "COMMENT",
    "TRIGGER",
    "SCHEMA",
    "SERVER",
    "DOMAIN",
    "POLICY",
    "INDEX",
    "TABLE",
    "BLOBS",
    "BLOB",
    "CAST",
    "RULE",
    "TYPE",
    "VIEW",
    "ACL",
];

/// One object of the archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TocEntry {
    /// The archive's own number for it; what `--use-list` is keyed on.
    pub id: u32,
    pub description: String,
    /// Empty when the object has none.
    pub schema: String,
    pub name: String,
    pub owner: String,
}

impl TocEntry {
    /// `TABLE DATA public.items`.
    pub fn label(&self) -> String {
        match (self.schema.is_empty(), self.name.is_empty()) {
            (true, true) => self.description.clone(),
            (true, false) => format!("{} {}", self.description, self.name),
            (false, true) => format!("{} {}", self.description, self.schema),
            (false, false) => format!("{} {}.{}", self.description, self.schema, self.name),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Line {
    /// A `;` line: kept as it is.
    Other(String),
    Entry(usize, String),
}

/// The table of contents of an archive.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Toc {
    pub entries: Vec<TocEntry>,
    lines: Vec<Line>,
}

/// An entry line is `<id>; <catalog oid> <object oid> <DESCRIPTION> [<schema>] <name> <owner>`.
fn parse_entry(line: &str) -> Option<TocEntry> {
    let (id, rest) = line.split_once(';')?;
    let id: u32 = id.trim().parse().ok()?;
    let mut tokens = rest.split_whitespace();
    tokens.next()?.parse::<u64>().ok()?;
    tokens.next()?.parse::<u64>().ok()?;
    let remainder = tokens.collect::<Vec<_>>().join(" ");
    let description = DESCRIPTIONS
        .iter()
        .find(|description| remainder.strip_prefix(**description).is_some_and(|after| after.is_empty() || after.starts_with(' ')))
        .map_or_else(|| remainder.split(' ').next().unwrap_or_default(), |description| *description);
    let after = remainder[description.len()..].trim_start();
    let mut words: Vec<&str> = after.split(' ').filter(|word| !word.is_empty()).collect();
    let owner = if words.len() >= 2 { words.pop().unwrap_or_default() } else { "" };
    let schema = if words.len() >= 2 { words.remove(0) } else { "" };
    Some(TocEntry {
        id,
        description: description.to_owned(),
        schema: if schema == "-" { String::new() } else { schema.to_owned() },
        name: if words.len() == 1 && words[0] == "-" { String::new() } else { words.join(" ") },
        owner: owner.to_owned(),
    })
}

impl Toc {
    /// Reads the output of `pg_restore --list`.
    pub fn parse(listing: &str) -> Self {
        let mut toc = Self::default();
        for line in listing.lines() {
            let entry = if line.starts_with(';') || line.trim().is_empty() { None } else { parse_entry(line) };
            match entry {
                Some(entry) => {
                    toc.lines.push(Line::Entry(toc.entries.len(), line.to_owned()));
                    toc.entries.push(entry);
                }
                None => toc.lines.push(Line::Other(line.to_owned())),
            }
        }
        toc
    }

    /// The listing with every entry not in `wanted` commented out: the file for `pg_restore --use-list`.
    pub fn use_list(&self, wanted: &HashSet<u32>) -> String {
        let mut text = String::new();
        for line in &self.lines {
            match line {
                Line::Other(other) => text.push_str(other),
                Line::Entry(index, original) if wanted.contains(&self.entries[*index].id) => text.push_str(original),
                Line::Entry(_, original) => {
                    text.push(';');
                    text.push_str(original);
                }
            }
            text.push('\n');
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LISTING: &str = ";\n; Archive created at 2026-10-26 10:00:00 CEST\n;     dbname: tablex\n;     TOC Entries: 6\n;\n;\n; Selected TOC Entries:\n;\n10; 2615 2200 SCHEMA - public tablex\n218; 1259 16385 TABLE public items tablex\n3352; 0 16385 TABLE DATA public items tablex\n3201; 2606 16390 CONSTRAINT public items items_pkey tablex\n77; 1255 16400 FUNCTION public add(integer, integer) tablex\n5; 0 0 ENCODING - ENCODING \n6; 0 0 SEQUENCE OWNED BY public items_id_seq tablex\n";

    #[test]
    fn the_entries_of_a_listing_are_read_with_their_kind_schema_name_and_owner() {
        let toc = Toc::parse(LISTING);
        let seen: Vec<(u32, &str, &str, &str, &str)> = toc.entries.iter().map(|e| (e.id, e.description.as_str(), e.schema.as_str(), e.name.as_str(), e.owner.as_str())).collect();
        assert_eq!(
            seen,
            [
                (10, "SCHEMA", "", "public", "tablex"),
                (218, "TABLE", "public", "items", "tablex"),
                (3352, "TABLE DATA", "public", "items", "tablex"),
                (3201, "CONSTRAINT", "public", "items items_pkey", "tablex"),
                (77, "FUNCTION", "public", "add(integer, integer)", "tablex"),
                (5, "ENCODING", "", "", "ENCODING"),
                (6, "SEQUENCE OWNED BY", "public", "items_id_seq", "tablex"),
            ]
        );
        assert_eq!(toc.entries[2].label(), "TABLE DATA public.items");
        assert_eq!(toc.entries[0].label(), "SCHEMA public");
    }

    #[test]
    fn the_use_list_keeps_the_wanted_entries_and_comments_out_the_rest() {
        let toc = Toc::parse(LISTING);
        let list = toc.use_list(&HashSet::from([218, 3352]));
        assert!(list.contains("\n218; 1259 16385 TABLE public items tablex\n"));
        assert!(list.contains("\n3352; 0 16385 TABLE DATA public items tablex\n"));
        assert!(list.contains("\n;10; 2615 2200 SCHEMA - public tablex\n"));
        assert!(list.contains("\n;77; 1255 16400 FUNCTION public add(integer, integer) tablex\n"));
        assert!(list.starts_with(";\n; Archive created at"), "the header is kept");
        // Read back, the commented lines are comments and the wanted ones are the entries.
        let again = Toc::parse(&list);
        assert_eq!(again.entries.iter().map(|e| e.id).collect::<Vec<_>>(), [218, 3352]);
    }

    #[test]
    fn archives_are_told_apart_by_what_they_start_with() {
        let dir = tempfile::tempdir().unwrap();
        let custom = dir.path().join("a.dump");
        std::fs::write(&custom, b"PGDMP\x01\x0e\x00").unwrap();
        let mut tar = vec![0u8; 512];
        tar[257..262].copy_from_slice(b"ustar");
        let tar_path = dir.path().join("a.tar");
        std::fs::write(&tar_path, tar).unwrap();
        let plain = dir.path().join("a.sql");
        std::fs::write(&plain, "-- PostgreSQL database dump\nCREATE TABLE t();\n").unwrap();
        let archive_dir = dir.path().join("d");
        std::fs::create_dir(&archive_dir).unwrap();
        assert!(detect_archive(&archive_dir).is_err(), "no toc.dat");
        std::fs::write(archive_dir.join("toc.dat"), b"PGDMP").unwrap();
        assert_eq!(
            [&custom, &tar_path, &plain, &archive_dir].map(|path| detect_archive(path).unwrap()),
            [ArchiveKind::Custom, ArchiveKind::Tar, ArchiveKind::Plain, ArchiveKind::Directory]
        );
        assert!(detect_archive(&dir.path().join("absent")).is_err());
    }

    #[test]
    fn a_gbak_backup_is_told_by_its_first_bytes_or_its_extension_and_is_not_a_script() {
        let dir = tempfile::tempdir().unwrap();
        // As Firebird 3 and 5 write them: the same three bytes, then the backup format.
        let (fb3, fb5) = (dir.path().join("a.fdb.bak"), dir.path().join("b.backup"));
        std::fs::write(&fb3, [0x00, 0x02, 0x04, 0x0a, 0, 0, 0, 4, 4, 1]).unwrap();
        std::fs::write(&fb5, [0x00, 0x02, 0x04, 0x0b, 0, 0, 0, 4, 4, 1]).unwrap();
        let named = dir.path().join("ledger.FBK");
        std::fs::write(&named, b"anything").unwrap();
        let script = dir.path().join("a.sql");
        std::fs::write(&script, "CREATE TABLE t (a INTEGER);\n").unwrap();
        let kinds = [&fb3, &fb5, &named, &script].map(|path| detect_archive(path).unwrap());
        assert_eq!(kinds, [ArchiveKind::Firebird, ArchiveKind::Firebird, ArchiveKind::Firebird, ArchiveKind::Plain]);
        assert!(kinds[0].is_firebird() && !kinds[0].is_postgres() && !kinds[0].is_mongo());
        assert_eq!(kinds[0].label(), "gbak backup");
    }

    #[test]
    fn mongodump_archives_and_folders_are_recognised_and_are_not_pg_restore_archives() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("shop.archive");
        std::fs::write(&archive, [0x6d, 0xe2, 0x99, 0x81, 0, 0, 0, 0]).unwrap();
        let big_endian = dir.path().join("other.archive");
        std::fs::write(&big_endian, [0x81, 0x99, 0xe2, 0x6d, 0, 0]).unwrap();
        let gzip = dir.path().join("shop.archive.gz");
        std::fs::write(&gzip, [0x1f, 0x8b, 8, 0]).unwrap();
        // A dump folder: one folder per database; a database's own folder; gzip files inside.
        let dump = dir.path().join("dump");
        std::fs::create_dir_all(dump.join("shop")).unwrap();
        assert!(detect_archive(&dump).is_err(), "no .bson file yet");
        std::fs::write(dump.join("shop").join("orders.bson"), b"").unwrap();
        let database = dir.path().join("shop");
        std::fs::create_dir(&database).unwrap();
        std::fs::write(database.join("orders.metadata.json.gz"), b"").unwrap();
        assert!(detect_archive(&database).is_err(), "a metadata file alone is no collection");
        std::fs::write(database.join("orders.bson.gz"), b"").unwrap();
        let kinds = [&archive, &big_endian, &gzip, &dump, &database].map(|path| detect_archive(path).unwrap());
        assert_eq!(kinds, [ArchiveKind::MongoArchive, ArchiveKind::MongoArchive, ArchiveKind::MongoGzipArchive, ArchiveKind::MongoDirectory, ArchiveKind::MongoDirectory]);
        assert!(kinds.iter().all(|kind| kind.is_mongo() && !kind.is_postgres()));
        assert!(ArchiveKind::Custom.is_postgres() && !ArchiveKind::Plain.is_postgres() && !ArchiveKind::Plain.is_mongo());
    }
}
