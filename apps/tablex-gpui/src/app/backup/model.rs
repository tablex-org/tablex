//! What the wizard holds apart from its widgets: the options as flags, the checklists and the states of what is read off
//! the UI thread.

use std::collections::HashSet;

use gpui::SharedString;

use crate::backup::toc::ArchiveKind;
use crate::backup::tools::Found;
use crate::connections::ConnectionKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Mode {
    Backup,
    Restore,
}

impl Mode {
    pub(super) fn title(self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::Backup => t!("backup.backup"),
            Self::Restore => t!("backup.restore"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    Source,
    Settings,
    Run,
}

/// What of the database a backup holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    Whole,
    Schemas,
    Tables,
}

impl Scope {
    /// The choices of a `kind` server, in the order of the select.
    pub(super) fn choices(kind: ConnectionKind) -> &'static [Self] {
        // `gbak` backs up a database as a whole.
        if kind == ConnectionKind::Firebird {
            &[Self::Whole]
        } else if kind == ConnectionKind::Postgres {
            &[Self::Whole, Self::Schemas, Self::Tables]
        } else {
            &[Self::Whole, Self::Tables]
        }
    }

    /// What the choice is called for a `kind` server: MongoDB has collections, not tables.
    pub(super) fn label_for(self, kind: ConnectionKind) -> std::borrow::Cow<'static, str> {
        match self {
            Self::Whole => t!("backup.the_whole_database"),
            Self::Schemas => t!("backup.selected_schemas"),
            Self::Tables if kind == ConnectionKind::Mongodb => t!("backup.selected_collections"),
            Self::Tables => t!("backup.selected_tables"),
        }
    }
}

/// A yes/no option. The same list serves every kind of server and both directions; `Mode` and the format decide which
/// ones are drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Flag {
    NoOwner,
    NoPrivileges,
    Clean,
    Create,
    SingleTransaction,
    Routines,
    Triggers,
    Events,
    NoData,
    AddDropTable,
    ExtendedInsert,
    CreateDatabase,
    AddDropDatabase,
    RestoreClean,
    RestoreNoOwner,
    RestoreSingleTransaction,
    /// MongoDB: compress the backup (a dump) or read a compressed folder (a restore).
    Gzip,
    MongoDrop,
    NoIndexRestore,
    StopOnError,
    DryRun,
}

impl Flag {
    pub(super) const ALL: [Self; 21] = [
        Self::NoOwner,
        Self::NoPrivileges,
        Self::Clean,
        Self::Create,
        Self::SingleTransaction,
        Self::Routines,
        Self::Triggers,
        Self::Events,
        Self::NoData,
        Self::AddDropTable,
        Self::ExtendedInsert,
        Self::CreateDatabase,
        Self::AddDropDatabase,
        Self::RestoreClean,
        Self::RestoreNoOwner,
        Self::RestoreSingleTransaction,
        Self::Gzip,
        Self::MongoDrop,
        Self::NoIndexRestore,
        Self::StopOnError,
        Self::DryRun,
    ];

    pub(super) fn label(self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::NoOwner => t!("backup.do_not_set_owners_no_owner"),
            Self::NoPrivileges => t!("backup.do_not_dump_privileges_no_privileges"),
            Self::Clean => t!("backup.drop_objects_first_clean_if_exists"),
            Self::Create => t!("backup.include_create_database_create"),
            Self::SingleTransaction => t!("backup.one_consistent_transaction_single"),
            Self::Routines => t!("backup.stored_procedures_and_functions"),
            Self::Triggers => t!("backup.triggers_triggers"),
            Self::Events => t!("backup.events_events"),
            Self::NoData => t!("backup.structure_only_no_rows_no_data"),
            Self::AddDropTable => "DROP TABLE before each CREATE (--add-drop-table)".into(),
            Self::ExtendedInsert => t!("backup.several_rows_per_insert_extended"),
            Self::CreateDatabase => t!("backup.include_create_database_and_use"),
            Self::AddDropDatabase => "DROP DATABASE first (--add-drop-database)".into(),
            Self::RestoreClean => t!("backup.drop_objects_before_restoring_them"),
            Self::RestoreNoOwner => t!("backup.do_not_set_owners_no_owner"),
            Self::RestoreSingleTransaction => t!("backup.all_or_nothing_one_transaction_single"),
            Self::Gzip => t!("backup.compress_with_gzip_gzip"),
            Self::MongoDrop => t!("backup.drop_each_collection_first_drop"),
            Self::NoIndexRestore => t!("backup.do_not_restore_indexes_no_index_restore"),
            Self::StopOnError => t!("backup.stop_at_the_first_error_stop_on_error"),
            Self::DryRun => t!("backup.only_read_the_backup_dry_run"),
        }
    }

    pub(super) fn selector(self) -> &'static str {
        match self {
            Self::NoOwner => "backup-flag-no-owner",
            Self::NoPrivileges => "backup-flag-no-privileges",
            Self::Clean => "backup-flag-clean",
            Self::Create => "backup-flag-create",
            Self::SingleTransaction => "backup-flag-single-transaction",
            Self::Routines => "backup-flag-routines",
            Self::Triggers => "backup-flag-triggers",
            Self::Events => "backup-flag-events",
            Self::NoData => "backup-flag-no-data",
            Self::AddDropTable => "backup-flag-add-drop-table",
            Self::ExtendedInsert => "backup-flag-extended-insert",
            Self::CreateDatabase => "backup-flag-create-database",
            Self::AddDropDatabase => "backup-flag-add-drop-database",
            Self::RestoreClean => "backup-flag-restore-clean",
            Self::RestoreNoOwner => "backup-flag-restore-no-owner",
            Self::RestoreSingleTransaction => "backup-flag-restore-single-transaction",
            Self::Gzip => "backup-flag-gzip",
            Self::MongoDrop => "backup-flag-mongo-drop",
            Self::NoIndexRestore => "backup-flag-no-index-restore",
            Self::StopOnError => "backup-flag-stop-on-error",
            Self::DryRun => "backup-flag-dry-run",
        }
    }

    /// Whether it is on when the wizard opens.
    pub(super) fn default_on(self) -> bool {
        matches!(self, Self::SingleTransaction | Self::Routines | Self::Triggers | Self::Events | Self::AddDropTable | Self::ExtendedInsert | Self::CreateDatabase)
    }

    pub(super) fn defaults() -> HashSet<Self> {
        Self::ALL.into_iter().filter(|flag| flag.default_on()).collect()
    }
}

/// One row of a checklist.
#[derive(Debug, Clone)]
pub(super) struct CheckItem {
    pub(super) label: SharedString,
    /// The archive's number of a table-of-contents entry; the position for the others.
    pub(super) id: u32,
    pub(super) selected: bool,
}

/// A list of things to choose from, with the filter applied: only the rows shown are drawn.
#[derive(Debug, Default)]
pub(super) struct Checklist {
    pub(super) items: Vec<CheckItem>,
    /// Indices into `items` that match the filter.
    pub(super) shown: Vec<usize>,
}

impl Checklist {
    pub(super) fn replace(&mut self, items: Vec<CheckItem>, needle: &str) {
        self.items = items;
        self.refilter(needle);
    }

    pub(super) fn refilter(&mut self, needle: &str) {
        let needle = needle.trim().to_lowercase();
        self.shown = self.items.iter().enumerate().filter(|(_, item)| needle.is_empty() || item.label.to_lowercase().contains(&needle)).map(|(index, _)| index).collect();
    }

    pub(super) fn set(&mut self, index: usize, selected: bool) {
        if let Some(item) = self.items.get_mut(index) {
            item.selected = selected;
        }
    }

    /// Selects or clears the rows the filter shows.
    pub(super) fn set_shown(&mut self, selected: bool) {
        for index in &self.shown {
            self.items[*index].selected = selected;
        }
    }

    pub(super) fn selected(&self) -> usize {
        self.items.iter().filter(|item| item.selected).count()
    }

    pub(super) fn selected_ids(&self) -> HashSet<u32> {
        self.items.iter().filter(|item| item.selected).map(|item| item.id).collect()
    }

    pub(super) fn selected_labels(&self) -> Vec<&str> {
        self.items.iter().filter(|item| item.selected).map(|item| item.label.as_ref()).collect()
    }
}

/// A list read off the UI thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Loading {
    Idle,
    Pending,
    Ready,
    Failed(String),
}

/// What is known of the file chosen to restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ArchiveState {
    Detecting,
    Ready(ArchiveKind),
    Failed(String),
}

/// The tool a run would use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ToolState {
    Unknown,
    Checking,
    Found(Found),
    Failed(String),
}
