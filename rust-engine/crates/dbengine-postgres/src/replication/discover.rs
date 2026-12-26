//! The PostgreSQL discovery reads: constant SQL on system views and the pure
//! snapshot parse. Link detection over the snapshots stays with the front end
//! (engine-replication's `detect` module), which is the only caller that has every
//! node's snapshot at once.
//!
//! `subconninfo` can hold a plain-text password, so it is read on its own
//! ([`SUBSCRIPTION_CONNINFO_SQL`]) and only a superuser gets it: the password is
//! never parsed into [`Conninfo`] and never kept.

use super::checks::{bool_at, cell, num_at, ok, text};
pub use engine_driver_api::replication::discover::{Conninfo, DiscoverReply, DiscoverRequest, NodeSnapshot, SenderSnapshot, SubSnapshot};
use engine_driver_api::replication::model::NodeId;
use engine_driver_api::{ReadError, TextRows};
/// The subscriptions without the upstream connection string: PostgreSQL refuses only
/// `subconninfo` to non-superusers, so this read works for every account and feeds the
/// slot-name fallback.
pub const SUBSCRIPTIONS_SQL: &str =
    "SELECT subname, subenabled, suborigin, subslotname FROM pg_subscription ORDER BY subname";
/// The upstream connection strings, read on their own: `subconninfo` can hold a
/// plain-text password, so only a superuser gets this read. The password is never kept.
pub const SUBSCRIPTION_CONNINFO_SQL: &str =
    "SELECT subname, subconninfo FROM pg_subscription ORDER BY subname";
/// The active logical senders as publisher, joined to their slots: the subscriber's
/// address and the slot name, the fallback signals when `subconninfo` is not readable.
pub const SENDERS_SQL: &str = "SELECT s.slot_name, r.application_name, r.client_addr::text, r.client_port, r.state FROM pg_replication_slots s JOIN pg_stat_replication r ON r.pid = s.active_pid WHERE s.slot_type = 'logical' ORDER BY s.slot_name";
/// The active WAL receivers as subscriber: the upstream network address, which
/// correlates a conninfo hostname with the address this node's sender rows report
/// for the same full-mesh peer. The connection string itself is not read here.
pub const RECEIVERS_SQL: &str =
    "SELECT slot_name, sender_host::text, sender_port FROM pg_stat_wal_receiver ORDER BY slot_name";


/// Parse a libpq keyword/value connection string (`host=h port=5432 dbname=d`, values
/// single-quoted with backslash escapes, spaces around `=` allowed). Keys this module
/// does not match are read past and dropped.
pub fn parse_conninfo(text: &str) -> Conninfo {
    let mut result = Conninfo::default();
    for (key, value) in tokens(text) {
        match key.as_str() {
            "host" => result.host = Some(value),
            "port" => result.port = value.parse().ok(),
            "dbname" => result.dbname = Some(value),
            "user" => result.user = Some(value),
            _ => {}
        }
    }
    result
}

/// The `(key, value)` tokens of a conninfo, unquoted and unescaped.
fn tokens(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }
        let mut key = String::new();
        while chars.peek().is_some_and(|c| *c != '=' && !c.is_whitespace()) {
            key.push(chars.next().unwrap());
        }
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        if chars.peek() != Some(&'=') {
            while chars.peek().is_some_and(|c| !c.is_whitespace()) {
                chars.next();
            }
            continue;
        }
        chars.next();
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let mut value = String::new();
        if chars.peek() == Some(&'\'') {
            chars.next();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => {
                        if let Some(escaped) = chars.next() {
                            value.push(escaped);
                        }
                    }
                    '\'' => break,
                    _ => value.push(c),
                }
            }
        } else {
            while chars.peek().is_some_and(|c| !c.is_whitespace()) {
                value.push(chars.next().unwrap());
            }
        }
        out.push((key, value));
    }
    out
}

/// The rows of the discovery reads on one node, each read on its own.
#[derive(Debug)]
pub struct DiscoverRows {
    pub identity: Result<TextRows, ReadError>,
    pub cluster: Result<TextRows, ReadError>,
    pub subscriptions: Result<TextRows, ReadError>,
    /// The upstream connection strings, on their own read: superuser only.
    pub subscription_conninfo: Result<TextRows, ReadError>,
    pub senders: Result<TextRows, ReadError>,
    /// The upstream addresses of the active WAL receivers.
    pub receivers: Result<TextRows, ReadError>,
    /// The publications this node serves, for the listings of a found mesh.
    pub publications: Result<TextRows, ReadError>,
}

/// The snapshot of one node from its discovery rows. Failed reads leave that part
/// empty and say so in `notes`.
pub fn snapshot(
    node: NodeId,
    configured_host: Option<String>,
    configured_port: Option<u16>,
    rows: &DiscoverRows,
    notes: &mut Vec<String>,
) -> NodeSnapshot {
    let mut snap = NodeSnapshot { node, configured_host, configured_port, ..Default::default() };
    if let Some(identity) = ok(&rows.identity, "identity", notes) {
        if let Some(row) = identity.first() {
            snap.server_addr = cell(row, 3).map(str::to_owned);
            snap.server_port = num_at(row, 4);
        }
    }
    if let Some(cluster) = ok(&rows.cluster, "cluster id (superuser only)", notes) {
        snap.cluster = cluster.first().and_then(|row| cell(row, 0).map(str::to_owned));
    }
    if let Some(subscriptions) = ok(&rows.subscriptions, "subscriptions", notes) {
        snap.subscriptions = subscriptions
            .iter()
            .map(|row| SubSnapshot {
                name: text(row, 0),
                enabled: bool_at(row, 1),
                origin: text(row, 2),
                slot_name: cell(row, 3).map(str::to_owned),
                upstream: None,
                sender_host: None,
                sender_port: None,
            })
            .collect();
    }
    // The connection strings come on their own read: a non-superuser is refused
    // `subconninfo` (it can hold the publisher's password), and the fallbacks still
    // have the slot names and the sender addresses.
    if let Some(conninfo_rows) = ok(&rows.subscription_conninfo, "subscription conninfo (superuser only)", notes) {
        for row in conninfo_rows {
            if let Some(sub) = snap.subscriptions.iter_mut().find(|sub| sub.name == text(row, 0)) {
                sub.upstream = cell(row, 1).map(parse_conninfo);
            }
        }
    }
    if let Some(receivers) = ok(&rows.receivers, "WAL receivers", notes) {
        for row in receivers {
            let Some(slot) = cell(row, 0) else {
                continue;
            };
            if let Some(sub) = snap.subscriptions.iter_mut().find(|sub| sub.slot_name.as_deref() == Some(slot)) {
                if sub.sender_host.is_none() && sub.sender_port.is_none() {
                    sub.sender_host = cell(row, 1).map(str::to_owned);
                    sub.sender_port = num_at(row, 2);
                }
            }
        }
    }
    if let Some(senders) = ok(&rows.senders, "logical senders", notes) {
        snap.senders = senders
            .iter()
            .map(|row| SenderSnapshot {
                slot_name: cell(row, 0).map(str::to_owned),
                application_name: cell(row, 1).map(str::to_owned),
                client_addr: cell(row, 2).map(str::to_owned),
                client_port: num_at(row, 3),
                state: text(row, 4),
            })
            .collect();
    }
    snap.publications = super::checks::parse_publications(&rows.publications, notes);
    snap
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_discovery_read_is_one_constant_select() {
        for sql in [SUBSCRIPTIONS_SQL, SUBSCRIPTION_CONNINFO_SQL, SENDERS_SQL, RECEIVERS_SQL] {
            assert!(sql.starts_with("SELECT"), "{sql}");
            assert!(!sql.contains(';'), "one statement, no stacking: {sql}");
        }
    }

    #[test]
    fn conninfo_parses_quotes_escapes_and_spaces() {
        let parsed = parse_conninfo("host=db1.example.com port=5432 dbname=shop user=repl password=secret");
        assert_eq!(parsed.host.as_deref(), Some("db1.example.com"));
        assert_eq!(parsed.port, Some(5432));
        assert_eq!(parsed.dbname.as_deref(), Some("shop"));
        assert_eq!(parsed.user.as_deref(), Some("repl"));
        let quoted = parse_conninfo("host = 'my host' dbname='it\\'s' port=6432");
        assert_eq!(quoted.host.as_deref(), Some("my host"));
        assert_eq!(quoted.dbname.as_deref(), Some("it's"));
        assert_eq!(quoted.port, Some(6432));
        assert_eq!(parse_conninfo("").host, None);
        assert_eq!(parse_conninfo("password=secret").host, None, "a password is never kept");
    }

    #[test]
    fn a_snapshot_parse_reads_the_discovery_rows() {
        let rows = DiscoverRows {
            identity: Ok(vec![vec![
                Some("shop".into()),
                Some("db_owner".into()),
                Some("PostgreSQL 16.4".into()),
                Some("10.0.0.1".into()),
                Some("5432".into()),
            ]]),
            cluster: Ok(vec![vec![Some("7123".into())]]),
            subscriptions: Ok(vec![vec![
                Some("sub_b".into()),
                Some("t".into()),
                Some("none".into()),
                Some("slot_b".into()),
            ]]),
            subscription_conninfo: Ok(vec![vec![
                Some("sub_b".into()),
                Some("host=h2.example.com port=5432 dbname=shop user=repl".into()),
            ]]),
            senders: Ok(vec![vec![Some("slot_a".into()), None, Some("10.0.0.2".into()), Some("5432".into()), Some("streaming".into())]]),
            receivers: Ok(vec![vec![Some("slot_b".into()), Some("10.0.0.2".into()), Some("5432".into())]]),
            publications: Ok(vec![vec![Some("pub_a".into()), Some("t".into()), Some("3".into())]]),
        };
        let mut notes = Vec::new();
        let snap = snapshot(NodeId { connection_id: "a".into(), database: "shop".into() }, Some("h1.example.com".into()), Some(5432), &rows, &mut notes);
        assert!(notes.is_empty(), "{:?}", notes);
        assert_eq!(snap.server_addr.as_deref(), Some("10.0.0.1"));
        assert_eq!(snap.cluster.as_deref(), Some("7123"));
        assert_eq!(snap.subscriptions.len(), 1);
        let upstream = snap.subscriptions[0].upstream.as_ref().unwrap();
        assert_eq!(upstream.host.as_deref(), Some("h2.example.com"));
        assert_eq!(snap.subscriptions[0].sender_host.as_deref(), Some("10.0.0.2"));
        assert_eq!(snap.subscriptions[0].sender_port, Some(5432));
        assert_eq!(snap.senders[0].client_addr.as_deref(), Some("10.0.0.2"));
        assert_eq!(snap.senders[0].application_name, None);
        assert_eq!(snap.publications.len(), 1);
        assert_eq!(snap.publications[0].name, "pub_a");
        assert!(snap.publications[0].all_tables);
        assert_eq!(snap.publications[0].tables, Some(3));
    }

    #[test]
    fn a_denied_conninfo_read_keeps_the_subscriptions_for_the_fallbacks() {
        // PostgreSQL refuses subconninfo to a non-superuser (it can hold the
        // publisher's password) but leaves the rest of pg_subscription readable: the
        // subscription rows survive, only the upstream is missing, and the note says why.
        let rows = DiscoverRows {
            identity: Ok(vec![]),
            cluster: Ok(vec![]),
            subscriptions: Ok(vec![vec![
                Some("sub_b".into()),
                Some("t".into()),
                Some("none".into()),
                Some("slot_b".into()),
            ]]),
            subscription_conninfo: Err(ReadError::Denied("permission denied for table pg_subscription".into())),
            senders: Ok(vec![]),
            receivers: Ok(vec![]),
            publications: Ok(vec![]),
        };
        let mut notes = Vec::new();
        let snap = snapshot(NodeId { connection_id: "a".into(), database: "shop".into() }, None, None, &rows, &mut notes);
        assert_eq!(snap.subscriptions.len(), 1);
        assert_eq!(snap.subscriptions[0].slot_name.as_deref(), Some("slot_b"));
        assert!(snap.subscriptions[0].upstream.is_none(), "no upstream without the conninfo read");
        assert!(notes.iter().any(|note| note.contains("superuser")), "{notes:?}");
    }

}
