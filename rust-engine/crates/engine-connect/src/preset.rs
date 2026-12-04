//! Connection presets: a database that speaks the protocol of one of the drivers (TiDB speaks
//! MySQL, CockroachDB speaks PostgreSQL, ...) is a **preset on top of that driver kind**, not a
//! driver of its own. A preset names the kind, the port and user a new connection starts with, and
//! the [`Quirk`]s of the engine: what the protocol's usual catalog queries or admin commands ask for
//! and the engine does not have, so the app turns that feature off instead of showing an error.
//!
//! The choice is saved as `"preset": "<id>"` at the top of the record's `network_settings_json`
//! (the record's `db_type` stays the driver kind). An older tablex reads such a record as a plain
//! connection of that kind: it ignores the key and keeps it when it saves the other settings, see
//! [`crate::tunnel::ssh::SshSettings::write_into`]. A newer tablex finding an id it does not know
//! reads the connection as the plain kind as well.

use crate::records::ConnectionKind;
use serde_json::Value;

/// Something the protocol's own tooling assumes and this engine lacks. A feature that needs it is
/// off for the preset (or goes another way), never an error message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quirk {
    /// No `Process List`: the engine has no session list the kind's query can read, or cannot end a statement it lists.
    NoProcessList,
    /// The server has no `pg_get_triggerdef`: the PostgreSQL driver lists triggers without their definition.
    NoTriggerDefinitions,
    /// The server has no `pg_attribute.attgenerated` (a PostgreSQL before 12 underneath): no column is a generated one.
    NoGeneratedColumns,
    /// `transaction_timestamp()` and `statement_timestamp()` differ outside a transaction block, so a PostgreSQL
    /// driver cannot tell with them whether one is open: it asks `SHOW transaction_status`.
    TransactionStatusVariable,
    /// The server rejects the `expireAfterSeconds` index option: the New Index form has no TTL field.
    NoTtlIndexes,
}

impl Quirk {
    /// The id the driver is told in the connect request (`quirks`), for a quirk a driver works around.
    pub const fn driver_id(self) -> Option<&'static str> {
        match self {
            Self::NoProcessList | Self::NoTtlIndexes => None,
            Self::NoTriggerDefinitions => Some("no-trigger-definitions"),
            Self::NoGeneratedColumns => Some("no-generated-columns"),
            Self::TransactionStatusVariable => Some("transaction-status-variable"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    /// What is persisted. Lowercase ASCII, never renamed once shipped.
    pub id: &'static str,
    pub label: &'static str,
    /// The driver that serves it.
    pub kind: ConnectionKind,
    /// The port of a new connection.
    pub port: u16,
    /// The user of a new connection (`""` = none suggested).
    pub user: &'static str,
    /// The database of a new connection (`""` = the driver's own default).
    pub database: &'static str,
    pub quirks: &'static [Quirk],
}

impl Preset {
    pub fn has(&self, quirk: Quirk) -> bool {
        self.quirks.contains(&quirk)
    }

    /// The quirks a driver is told about when it connects.
    pub fn driver_quirks(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.quirks.iter().filter_map(|quirk| quirk.driver_id())
    }
}

/// The key of `network_settings_json` that holds the preset id.
pub const KEY: &str = "preset";

/// Every preset that has been checked against a live server, in the order the New Connection
/// dialog lists them.
pub const PRESETS: &[Preset] = &[
    Preset {
        id: "tidb",
        label: "TiDB",
        kind: ConnectionKind::Mysql,
        port: 4000,
        user: "root",
        database: "",
        quirks: &[],
    },
    Preset {
        id: "yugabytedb",
        label: "YugabyteDB",
        kind: ConnectionKind::Postgres,
        port: 5433,
        user: "yugabyte",
        database: "yugabyte",
        quirks: &[Quirk::NoGeneratedColumns],
    },
    Preset {
        id: "cockroachdb",
        label: "CockroachDB",
        kind: ConnectionKind::Postgres,
        port: 26257,
        user: "root",
        database: "defaultdb",
        quirks: &[Quirk::NoProcessList, Quirk::NoTriggerDefinitions, Quirk::TransactionStatusVariable],
    },
    Preset {
        id: "valkey",
        label: "Valkey",
        kind: ConnectionKind::Redis,
        port: 6379,
        user: "",
        database: "",
        quirks: &[],
    },
    Preset {
        id: "ferretdb",
        label: "FerretDB",
        kind: ConnectionKind::Mongodb,
        port: 27017,
        user: "",
        database: "",
        quirks: &[Quirk::NoTtlIndexes],
    },
    Preset {
        id: "timescaledb",
        label: "TimescaleDB",
        kind: ConnectionKind::Postgres,
        port: 5432,
        user: "postgres",
        database: "",
        quirks: &[],
    },
    Preset {
        id: "dolt",
        label: "Dolt",
        kind: ConnectionKind::Mysql,
        port: 3306,
        user: "root",
        database: "",
        quirks: &[Quirk::NoProcessList],
    },
    Preset {
        id: "dragonfly",
        label: "Dragonfly",
        kind: ConnectionKind::Redis,
        port: 6379,
        user: "",
        database: "",
        quirks: &[],
    },
    Preset {
        id: "keydb",
        label: "KeyDB",
        kind: ConnectionKind::Redis,
        port: 6379,
        user: "",
        database: "",
        quirks: &[],
    },
];

/// The connect request a driver gets: the URI, and the preset's quirks the driver works around (`quirks`). A
/// driver that does not know a quirk, or any, ignores the key.
pub fn driver_connect_request(uri: &str, preset: Option<&Preset>) -> String {
    let quirks: Vec<&str> = preset.map(|preset| preset.driver_quirks().collect()).unwrap_or_default();
    if quirks.is_empty() {
        serde_json::json!({ "uri": uri }).to_string()
    } else {
        serde_json::json!({ "uri": uri, "quirks": quirks }).to_string()
    }
}

pub fn by_id(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|preset| preset.id == id)
}

/// The preset a connection's `network_settings_json` names, if it is one this version knows.
pub fn of_network_json(network_settings_json: &str) -> Option<&'static Preset> {
    let root: Value = serde_json::from_str(network_settings_json).ok()?;
    by_id(root.get(KEY)?.as_str()?)
}

/// `network_settings_json` with the preset set (`None` removes it); every other key stays. A text
/// that is not a JSON object is returned as it is: the caller repairs it elsewhere.
pub fn write_into(network_settings_json: &str, preset: Option<&Preset>) -> String {
    let mut root = match serde_json::from_str::<Value>(network_settings_json) {
        Ok(Value::Object(root)) => root,
        _ if network_settings_json.trim().is_empty() => serde_json::Map::new(),
        _ => return network_settings_json.to_owned(),
    };
    match preset {
        Some(preset) => root.insert(KEY.into(), Value::String(preset.id.into())),
        None => root.remove(KEY),
    };
    Value::Object(root).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_lowercase_and_each_names_a_supported_kind() {
        for (index, preset) in PRESETS.iter().enumerate() {
            assert!(preset.id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()), "{}", preset.id);
            assert!(preset.kind.is_supported() && !preset.kind.is_file_database());
            assert!(PRESETS[index + 1..].iter().all(|other| other.id != preset.id), "{} twice", preset.id);
        }
    }

    #[test]
    fn the_id_round_trips_through_the_network_settings_and_keeps_other_keys() {
        let preset = by_id("tidb").unwrap();
        let written = write_into(r#"{"ssh":{"isEnabled":true},"future":1}"#, Some(preset));
        assert_eq!(of_network_json(&written), Some(preset));
        let value: Value = serde_json::from_str(&written).unwrap();
        assert_eq!(value["ssh"]["isEnabled"], true);
        assert_eq!(value["future"], 1);
        let cleared: Value = serde_json::from_str(&write_into(&written, None)).unwrap();
        assert!(cleared.get(KEY).is_none() && cleared["future"] == 1);
        assert_eq!(of_network_json(&write_into("", Some(preset))), Some(preset));
    }

    #[test]
    fn the_driver_is_told_only_the_quirks_it_works_around() {
        let cockroach = by_id("cockroachdb").unwrap();
        assert!(cockroach.has(Quirk::NoProcessList) && cockroach.has(Quirk::NoTriggerDefinitions));
        assert_eq!(cockroach.driver_quirks().collect::<Vec<_>>(), ["no-trigger-definitions", "transaction-status-variable"]);
        assert_eq!(by_id("yugabytedb").unwrap().driver_quirks().collect::<Vec<_>>(), ["no-generated-columns"]);
        assert_eq!(by_id("tidb").unwrap().driver_quirks().count(), 0);
        let request = |preset| serde_json::from_str::<Value>(&driver_connect_request("postgresql://h", preset)).unwrap();
        assert_eq!(request(None), serde_json::json!({ "uri": "postgresql://h" }));
        assert_eq!(
            request(Some(cockroach)),
            serde_json::json!({ "uri": "postgresql://h", "quirks": ["no-trigger-definitions", "transaction-status-variable"] })
        );
    }

    #[test]
    fn an_unknown_id_or_damaged_text_reads_as_no_preset() {
        assert_eq!(of_network_json(r#"{"preset":"from-the-future"}"#), None);
        assert_eq!(of_network_json(r#"{"preset":5}"#), None);
        assert_eq!(of_network_json("not json"), None);
        assert_eq!(of_network_json("{}"), None);
        assert_eq!(write_into("not json", by_id("tidb")), "not json");
    }
}
