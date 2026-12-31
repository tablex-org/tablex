//! PostgreSQL's read-only snapshot of one explicitly selected database.
//!
//! Every statement is a constant `SELECT` on system views. `subconninfo` can hold a
//! plain-text password, so it is read on its own and parsed inside the driver; only
//! non-secret display fields leave in [`Conninfo`]. This module does not match peers
//! to saved connections and does not infer a topology.

use super::checks::{cell, num_at, ok, subscription_row, text};
pub use super::checks::SUBSCRIPTIONS_SQL;
pub use engine_driver_api::replication::discover::{
    Conninfo, DiscoverReply, DiscoverRequest, NodeSnapshot, SenderSnapshot, SubSnapshot,
};
use engine_driver_api::replication::model::NodeId;
use engine_driver_api::{ReadError, TextRows};

/// Upstream connection strings of the current database, read separately because
/// `subconninfo` can contain a password and is visible only to privileged accounts.
pub const SUBSCRIPTION_CONNINFO_SQL: &str =
    "SELECT subname, subconninfo FROM pg_subscription WHERE subdbid = (SELECT d.oid FROM pg_database d WHERE d.datname = current_database()) ORDER BY subname";
/// Active logical senders for the current database, joined to their slots. This is
/// logical replication only; `pg_stat_wal_receiver` is physical replication and is
/// deliberately not read.
pub const SENDERS_SQL: &str = "SELECT s.slot_name, r.application_name, r.client_addr::text, r.client_port, r.state FROM pg_replication_slots s JOIN pg_stat_replication r ON r.pid = s.active_pid WHERE s.slot_type = 'logical' AND s.database = current_database() ORDER BY s.slot_name";

/// Parses libpq keyword/value or URI form with PostgreSQL's own config parser.
/// Ambiguous multi-host, multi-port, mixed host/hostaddr, and Unix-socket forms are
/// rejected rather than guessed. Errors are static and never quote the input.
pub fn parse_conninfo(text: &str) -> Result<Conninfo, &'static str> {
    let config = text
        .parse::<tokio_postgres::Config>()
        .map_err(|_| "the upstream conninfo is not valid libpq keyword/value or URI form")?;
    let hosts = config.get_hosts();
    let addresses = config.get_hostaddrs();
    let host = match (hosts.len(), addresses.len()) {
        (0, 0) => None,
        (1, 0) => match &hosts[0] {
            tokio_postgres::config::Host::Tcp(host) => Some(host.clone()),
            #[cfg(unix)]
            tokio_postgres::config::Host::Unix(_) => {
                return Err("the upstream conninfo names a Unix socket, not a TCP host")
            }
            #[cfg(not(unix))]
            _ => return Err("the upstream conninfo names an unsupported host form"),
        },
        (0, 1) => Some(addresses[0].to_string()),
        _ => return Err("the upstream conninfo names multiple or mixed hosts and addresses"),
    };
    let ports = config.get_ports();
    if ports.len() > 1 {
        return Err("the upstream conninfo names multiple ports");
    }
    Ok(Conninfo {
        host,
        port: ports.first().copied(),
        dbname: config.get_dbname().map(str::to_owned),
        user: config.get_user().map(str::to_owned),
    })
}

/// Rows of the discovery reads on one node. No `Debug` implementation: the raw
/// subscription conninfo rows can contain passwords.
pub struct DiscoverRows {
    pub identity: Result<TextRows, ReadError>,
    pub subscriptions: Result<TextRows, ReadError>,
    pub subscription_conninfo: Result<TextRows, ReadError>,
    pub senders: Result<TextRows, ReadError>,
    pub publications: Result<TextRows, ReadError>,
}

/// Builds one display snapshot. Essential failures set `read_failed`; optional
/// denials leave the remaining reported objects usable and add a note.
pub fn snapshot(node: NodeId, rows: &DiscoverRows, notes: &mut Vec<String>) -> NodeSnapshot {
    let mut snap = NodeSnapshot {
        node,
        read_failed: rows.identity.is_err()
            || rows.subscriptions.is_err()
            || rows.senders.is_err()
            || rows.publications.is_err(),
        ..Default::default()
    };
    if let Some(identity) = ok(&rows.identity, "identity", notes) {
        if let Some(row) = identity.first() {
            snap.server_addr = cell(row, 3).map(str::to_owned);
            snap.server_port = num_at(row, 4);
        }
    }
    if let Some(subscriptions) = ok(&rows.subscriptions, "subscriptions", notes) {
        for row in subscriptions {
            match subscription_row(row) {
                Ok(subscription) => snap.subscriptions.push(SubSnapshot {
                    name: subscription.name,
                    enabled: subscription.enabled,
                    slot_name: subscription.slot,
                    publications: subscription.publications,
                    upstream: None,
                    upstream_error: None,
                }),
                Err(error) => {
                    notes.push(format!("subscriptions could not be parsed: {error}"));
                    snap.read_failed = true;
                }
            }
        }
    }
    // A non-superuser can be refused `subconninfo`; that optional denial does not
    // erase the subscription names, slots, publications, or sender sightings.
    if let Some(conninfo_rows) = ok(&rows.subscription_conninfo, "subscription conninfo (superuser only)", notes) {
        for row in conninfo_rows {
            if let Some(sub) = snap.subscriptions.iter_mut().find(|sub| sub.name == text(row, 0)) {
                if let Some(raw) = cell(row, 1) {
                    match parse_conninfo(raw) {
                        Ok(upstream) => sub.upstream = Some(upstream),
                        Err(error) => {
                            sub.upstream_error = Some(error.to_string());
                            notes.push(format!("subscription {} upstream: {error}", sub.name));
                        }
                    }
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
    let (publications, publications_parse_failed) = super::checks::parse_publications(&rows.publications, notes);
    snap.publications = publications;
    snap.read_failed |= publications_parse_failed;
    snap
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subscription(name: &str, slot: &str) -> Vec<Option<String>> {
        vec![Some(
            serde_json::json!({
                "subname": name,
                "subenabled": true,
                "suborigin": "none",
                "subslotname": slot,
                "subdisableonerr": false,
                "subpublications": ["pub_a"]
            })
            .to_string(),
        )]
    }

    fn empty_rows() -> DiscoverRows {
        DiscoverRows {
            identity: Ok(vec![]),
            subscriptions: Ok(vec![]),
            subscription_conninfo: Ok(vec![]),
            senders: Ok(vec![]),
            publications: Ok(vec![]),
        }
    }

    #[test]
    fn every_discovery_read_is_one_constant_database_scoped_select() {
        for sql in [SUBSCRIPTIONS_SQL, SUBSCRIPTION_CONNINFO_SQL, SENDERS_SQL] {
            assert!(sql.starts_with("SELECT"), "{sql}");
            assert!(!sql.contains(';'), "one statement, no stacking: {sql}");
            assert!(sql.contains("current_database()"), "the read is database-scoped: {sql}");
            assert!(!sql.contains("pg_stat_wal_receiver"), "physical WAL receiver state is not logical health: {sql}");
        }
    }

    #[test]
    fn conninfo_parses_keyword_value_and_uri_without_keeping_secrets() {
        let parsed = parse_conninfo("host=db1.example.com port=5432 dbname=shop user=repl password=secret").unwrap();
        assert_eq!(parsed.host.as_deref(), Some("db1.example.com"));
        assert_eq!(parsed.port, Some(5432));
        assert_eq!(parsed.dbname.as_deref(), Some("shop"));
        assert_eq!(parsed.user.as_deref(), Some("repl"));
        let quoted = parse_conninfo("host = 'my host' dbname='it\\'s' port=6432").unwrap();
        assert_eq!(quoted.host.as_deref(), Some("my host"));
        assert_eq!(quoted.dbname.as_deref(), Some("it's"));
        assert_eq!(quoted.port, Some(6432));
        let uri = parse_conninfo("postgresql://repl@db2.example.com:6543/shop?password=secret").unwrap();
        assert_eq!(uri.host.as_deref(), Some("db2.example.com"));
        assert_eq!(uri.port, Some(6543));
        assert_eq!(uri.dbname.as_deref(), Some("shop"));
        assert_eq!(uri.user.as_deref(), Some("repl"));
        assert_eq!(parse_conninfo("").unwrap().host, None);
        assert_eq!(parse_conninfo("password=secret").unwrap().host, None);
        assert!(parse_conninfo("host=h1 host=h2 dbname=shop").is_err());
        assert!(parse_conninfo("host=h1 port=5432 port=5433 dbname=shop").is_err());
        let error = parse_conninfo("postgresql://u:secret@h1:5432,h2:5433/shop").unwrap_err();
        assert!(!error.contains("secret"), "the error never quotes the input: {error}");
        assert!(!serde_json::to_string(&uri).unwrap().contains("secret"));
    }

    #[test]
    fn a_snapshot_parse_reads_the_five_column_identity_and_discovery_rows() {
        let rows = DiscoverRows {
            identity: Ok(vec![vec![
                Some("shop".into()),
                Some("db_owner".into()),
                Some("PostgreSQL 16.4".into()),
                Some("10.0.0.1".into()),
                Some("5432".into()),
            ]]),
            subscriptions: Ok(vec![subscription("sub_b", "slot_b")]),
            subscription_conninfo: Ok(vec![vec![
                Some("sub_b".into()),
                Some("postgresql://repl@h2.example.com:6543/shop?password=secret".into()),
            ]]),
            senders: Ok(vec![vec![
                Some("slot_a".into()),
                None,
                Some("10.0.0.2".into()),
                Some("5432".into()),
                Some("streaming".into()),
            ]]),
            publications: Ok(vec![vec![Some("pub_a".into()), Some("t".into()), Some("3".into())]]),
        };
        let mut notes = Vec::new();
        let snap = snapshot(NodeId { connection_id: "a".into(), database: "shop".into() }, &rows, &mut notes);
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(snap.server_addr.as_deref(), Some("10.0.0.1"));
        assert_eq!(snap.server_port, Some(5432));
        assert_eq!(snap.subscriptions.len(), 1);
        assert_eq!(snap.subscriptions[0].publications, ["pub_a"]);
        let upstream = snap.subscriptions[0].upstream.as_ref().unwrap();
        assert_eq!(upstream.host.as_deref(), Some("h2.example.com"));
        assert_eq!(upstream.port, Some(6543));
        assert!(!snap.read_failed);
        assert_eq!(snap.senders[0].client_addr.as_deref(), Some("10.0.0.2"));
        assert_eq!(snap.publications.len(), 1);
        assert!(!serde_json::to_string(&snap).unwrap().contains("secret"));
        assert!(!format!("{notes:?}").contains("secret"));
    }

    #[test]
    fn an_ambiguous_upstream_stays_unbound_without_leaking_its_password() {
        let rows = DiscoverRows {
            subscriptions: Ok(vec![subscription("sub_b", "slot_b")]),
            subscription_conninfo: Ok(vec![vec![
                Some("sub_b".into()),
                Some("host=h1 host=h2 dbname=shop user=repl password=secret".into()),
            ]]),
            ..empty_rows()
        };
        let mut notes = Vec::new();
        let snap = snapshot(NodeId::default(), &rows, &mut notes);
        assert!(!snap.read_failed, "one bad upstream does not invalidate the other reads");
        assert!(snap.subscriptions[0].upstream.is_none());
        assert!(snap.subscriptions[0].upstream_error.is_some());
        assert!(notes.iter().any(|note| note.contains("multiple")));
        assert!(!notes.iter().any(|note| note.contains("secret")), "{notes:?}");
    }

    #[test]
    fn a_denied_conninfo_read_keeps_the_other_reported_objects() {
        let rows = DiscoverRows {
            subscriptions: Ok(vec![subscription("sub_b", "slot_b")]),
            subscription_conninfo: Err(ReadError::Denied("permission denied for table pg_subscription".into())),
            ..empty_rows()
        };
        let mut notes = Vec::new();
        let snap = snapshot(NodeId::default(), &rows, &mut notes);
        assert_eq!(snap.subscriptions.len(), 1);
        assert_eq!(snap.subscriptions[0].slot_name.as_deref(), Some("slot_b"));
        assert!(snap.subscriptions[0].upstream.is_none());
        assert!(!snap.read_failed);
        assert!(notes.iter().any(|note| note.contains("superuser")), "{notes:?}");
    }

    #[test]
    fn an_essential_read_failure_marks_the_snapshot_incomplete() {
        let rows = DiscoverRows {
            subscriptions: Err(ReadError::Failed("permission denied".into())),
            ..empty_rows()
        };
        let mut notes = Vec::new();
        let snap = snapshot(NodeId::default(), &rows, &mut notes);
        assert!(snap.read_failed);
        assert!(snap.subscriptions.is_empty());
        assert!(notes.iter().any(|note| note.contains("subscriptions")));
    }

    #[test]
    fn a_publication_failure_marks_the_snapshot_incomplete() {
        let rows = DiscoverRows {
            publications: Err(ReadError::Failed("permission denied".into())),
            ..empty_rows()
        };
        let mut notes = Vec::new();
        let snap = snapshot(NodeId::default(), &rows, &mut notes);
        assert!(snap.read_failed);
        assert!(snap.publications.is_empty());
        assert!(notes.iter().any(|note| note.contains("publications")));
    }
}
