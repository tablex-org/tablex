// Every kind of connection either has each server tool (Server Dashboard, Process List) or is named here with the reason it does not:
// a kind added later does not compile until it is placed, and a kind that gets a tool fails until its entry is taken out.

use crate::app::dashboard::Family;
use crate::app::process_list::ProcessEngine;

#[derive(Debug, Clone, Copy)]
enum Cover {
    Has,
    /// Not yet: somebody is on it. The test fails when the tool arrives, so the entry goes.
    Pending(&'static str),
    NotApplicable(&'static str),
}

const EVERY_KIND: [ConnectionKind; 11] = [
    ConnectionKind::Postgres,
    ConnectionKind::Mysql,
    ConnectionKind::Mariadb,
    ConnectionKind::Sqlite,
    ConnectionKind::Duckdb,
    ConnectionKind::Mssql,
    ConnectionKind::Oracle,
    ConnectionKind::Db2,
    ConnectionKind::Clickhouse,
    ConnectionKind::Mongodb,
    ConnectionKind::Redis,
];

fn dashboard_cover(kind: ConnectionKind) -> Cover {
    match kind {
        ConnectionKind::Postgres
        | ConnectionKind::Mysql
        | ConnectionKind::Mariadb
        | ConnectionKind::Clickhouse
        | ConnectionKind::Redis
        | ConnectionKind::Mongodb
        | ConnectionKind::Mssql
        | ConnectionKind::Oracle => Cover::Has,
        ConnectionKind::Db2 => Cover::Pending("TODO(db2): another change adds its dashboard"),
        ConnectionKind::Sqlite | ConnectionKind::Duckdb => Cover::NotApplicable("an embedded file: nothing it could chart moves unless this app writes"),
    }
}

fn process_list_cover(kind: ConnectionKind) -> Cover {
    match kind {
        ConnectionKind::Postgres
        | ConnectionKind::Mysql
        | ConnectionKind::Mariadb
        | ConnectionKind::Clickhouse
        | ConnectionKind::Redis
        | ConnectionKind::Mongodb
        | ConnectionKind::Mssql
        | ConnectionKind::Oracle => Cover::Has,
        ConnectionKind::Db2 => Cover::Pending("TODO(db2): another change adds its process list"),
        ConnectionKind::Sqlite | ConnectionKind::Duckdb => Cover::NotApplicable("runs inside this app: no other session to list or end"),
    }
}

#[test]
fn every_kind_has_a_dashboard_and_a_process_list_or_says_why_not() {
    for kind in EVERY_KIND {
        for (tool, cover, present) in [("Server Dashboard", dashboard_cover(kind), Family::of_kind(kind).is_some()), ("Process List", process_list_cover(kind), ProcessEngine::of(kind).is_some())] {
            match cover {
                Cover::Has => assert!(present, "{kind:?} has no {tool}"),
                Cover::Pending(reason) | Cover::NotApplicable(reason) => {
                    assert!(!reason.is_empty());
                    assert!(!present, "{kind:?} has a {tool} now: take its entry out ({reason})");
                }
            }
        }
    }
    // Each kind is listed once.
    for (at, kind) in EVERY_KIND.iter().enumerate() {
        assert!(!EVERY_KIND[..at].contains(kind), "{kind:?} twice");
    }
}
