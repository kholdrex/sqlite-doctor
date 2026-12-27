//! Checks SQLite migration SQL for table rebuilds that can delete or change
//! dependent rows, or drop indexes and triggers.
//!
//! [`check_sql`] is the entry point. [`scan_sql`] returns what the scanner
//! recognised, for callers that want to inspect it, and [`diagnose`] turns
//! that into findings.
//!
//! ```
//! use sqlite_doctor::{HazardId, check_sql};
//!
//! let sql = "\
//! PRAGMA foreign_keys = ON;
//! CREATE TABLE parents(id INTEGER PRIMARY KEY);
//! CREATE TABLE children(parent_id INTEGER REFERENCES parents(id) ON DELETE CASCADE);
//! BEGIN;
//! CREATE TABLE __new_parents(id INTEGER PRIMARY KEY, name TEXT);
//! INSERT INTO __new_parents(id) SELECT id FROM parents;
//! DROP TABLE parents;
//! ALTER TABLE __new_parents RENAME TO parents;
//! COMMIT;";
//!
//! let findings = check_sql(sql);
//! assert_eq!(findings[0].hazard, HazardId::DeleteActionOnRebuild);
//! assert_eq!(findings[0].line, 7);
//! ```
//!
//! Later versions may add hazards, enum variants without fields, and struct
//! fields, so matches on the enums need a wildcard arm. Identify a hazard by
//! [`HazardId::code`], not by casting it to an integer. Hazard codes stay
//! fixed; the `detail` and `remediation` texts may be reworded.

use std::cell::LazyCell;
use std::collections::{HashMap, HashSet};
use std::fmt;

#[doc(hidden)]
pub mod directives;
mod scanner;

use scanner::{ColumnChangeKind, ForeignKeyDeclaration, TableChangeKind};

pub use scanner::{
    DeleteAction, DeleteActionReference, DroppedSchemaObject, ForeignKeysPragmaInTransaction,
    RebuildKind, RebuildSequence, ScanReport, SchemaObject, SchemaObjectKind, scan_sql,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum HazardId {
    DeleteActionOnRebuild,
    ForeignKeysPragmaInsideTransaction,
    MissingSchemaObjectRestoration,
    DeleteActionChangedByRebuild,
}

impl HazardId {
    pub const ALL: &'static [Self] = &[
        Self::DeleteActionOnRebuild,
        Self::ForeignKeysPragmaInsideTransaction,
        Self::MissingSchemaObjectRestoration,
        Self::DeleteActionChangedByRebuild,
    ];

    pub fn code(self) -> &'static str {
        match self {
            Self::DeleteActionOnRebuild => "SQLD001",
            Self::ForeignKeysPragmaInsideTransaction => "SQLD002",
            Self::MissingSchemaObjectRestoration => "SQLD003",
            Self::DeleteActionChangedByRebuild => "SQLD004",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::DeleteActionOnRebuild => {
                "table rebuild may fire ON DELETE actions on dependent rows"
            }
            Self::ForeignKeysPragmaInsideTransaction => {
                "changing PRAGMA foreign_keys inside a transaction has no effect"
            }
            Self::MissingSchemaObjectRestoration => "table rebuild may drop an index or trigger",
            Self::DeleteActionChangedByRebuild => {
                "table rebuild may change a foreign key's ON DELETE action"
            }
        }
    }
}

impl fmt::Display for HazardId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code(), self.title())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Finding {
    pub hazard: HazardId,
    pub line: usize,
    pub related_line: Option<usize>,
    pub detail: String,
    pub remediation: String,
}

impl Finding {
    pub(crate) fn new(
        hazard: HazardId,
        line: usize,
        detail: impl Into<String>,
        remediation: impl Into<String>,
    ) -> Self {
        Self {
            hazard,
            line,
            related_line: None,
            detail: detail.into(),
            remediation: remediation.into(),
        }
    }

    pub(crate) fn with_related_line(mut self, line: usize) -> Self {
        self.related_line = Some(line);
        self
    }
}

/// Scans `sql` and returns its findings sorted by line. The order of findings
/// on the same line is unspecified.
pub fn check_sql(sql: &str) -> Vec<Finding> {
    diagnose(&scan_sql(sql))
}

/// `SQLD001` requires a complete rebuild and a matching `ON DELETE CASCADE`,
/// `SET NULL` or `SET DEFAULT` reference in the input.
pub fn diagnose(report: &ScanReport) -> Vec<Finding> {
    let mut findings = Vec::new();

    for rebuild in &report.rebuilds {
        if rebuild.foreign_keys_enabled_at_drop == Some(false) {
            continue;
        }
        for reference in &report.delete_action_references {
            let Some((dependent_table, referenced_tables)) =
                reference_at(report, reference, rebuild.drop_statement_index)
            else {
                continue;
            };
            // A reference points at a table in the dependent's own schema.
            let same_schema = rebuild
                .original_schema
                .as_ref()
                .is_none_or(|schema| *schema == reference.dependent_identity.0);
            if !same_schema
                || !referenced_tables
                    .iter()
                    .any(|table| name_parts_match(table, rebuild.dropped_table_parts()))
            {
                continue;
            }
            findings.push(
                Finding::new(
                    HazardId::DeleteActionOnRebuild,
                    rebuild.drop_line,
                    format!(
                        "Dependent table `{}` references rebuilt table `{}` with {} on line {}; dropping the original table {} while foreign-key enforcement is active.",
                        dependent_table,
                        rebuild.original_table,
                        reference.action.sql(),
                        reference.line,
                        match reference.action {
                            DeleteAction::Cascade => "can delete dependent rows",
                            DeleteAction::SetNull => "can set dependent foreign keys to NULL",
                            DeleteAction::SetDefault =>
                                "can reset dependent foreign keys to their default",
                        }
                    ),
                    match rebuild.kind {
                        RebuildKind::RenameAway => "Do not rename the original table away: SQLite points the references of other tables at the new name, and they break when that table is dropped. Disable foreign-key enforcement before starting the transaction, create the replacement under a new name, copy the rows, drop the original, rename the replacement to the original name, and run PRAGMA foreign_key_check before COMMIT; roll back if it reports violations. Restore enforcement after the transaction ends.",
                        RebuildKind::Rename | RebuildKind::Recreate => "Disable foreign-key enforcement before starting the transaction, rebuild the table, and run PRAGMA foreign_key_check before COMMIT; roll back if it reports violations. Restore enforcement after the transaction ends.",
                    },
                )
                .with_related_line(reference.line),
            );
        }
    }

    // Decided only when a rebuild needs them.
    let created_if_gone = LazyCell::new(|| creations(report, true));
    let created_if_present = LazyCell::new(|| creations(report, false));
    for rebuild in &report.rebuilds {
        let at = rebuild.drop_statement_index;
        for (object_index, schema_object) in report.schema_objects.iter().enumerate() {
            let tables = tables_at(report, schema_object, at).names;
            if !exists_at(report, schema_object, at, false)
                || !in_schema_of(rebuild, &schema_object.table_schema)
                || !tables
                    .iter()
                    .any(|table| name_parts_match(table, rebuild.dropped_table_parts()))
            {
                continue;
            }
            let same_object = |other: &SchemaObject| {
                other.kind == schema_object.kind && other.identity == schema_object.identity
            };

            // Skipped only when the earlier object is certainly still there.
            if !created_if_gone[object_index] {
                continue;
            }

            let restored = report
                .schema_objects
                .iter()
                .enumerate()
                .any(|(index, candidate)| {
                    let restored_before_rename = rebuild.kind == RebuildKind::Rename
                        && candidate.statement_index > at
                        && candidate.statement_index < rebuild.replacement_statement_index
                        && name_parts_match(&candidate.table_parts, &rebuild.temporary_table_parts);
                    // Only while the replacement table exists: a later rebuild
                    // of the same table starts from a table without the object.
                    let restored_after_rename = candidate.statement_index
                        > rebuild.replacement_statement_index
                        && replacement_names_at(report, rebuild, candidate.statement_index)
                            .iter()
                            .any(|table| {
                                name_parts_match(
                                    effective_table_parts(candidate, &report.rebuilds),
                                    table,
                                )
                            })
                        && !dropped_between(report, rebuild, candidate.statement_index);
                    // A rollback that takes the restoration with it leaves the
                    // object missing, unless it also undoes the drop.
                    let kept = candidate
                        .undone_at
                        .is_none_or(|undone| drop_undone_at(report, rebuild) == Some(undone));
                    same_object(candidate)
                        && kept
                        && !candidate.table_shadowed
                        && (restored_before_rename || restored_after_rename)
                        && created_if_present[index]
                });
            if restored {
                continue;
            }

            // Skip a plain-column index if the replacement omits one of its
            // keys under every name the key has had.
            let column_removed = schema_object.columns.as_ref().is_some_and(|columns| {
                replacement_columns(report, rebuild).is_some_and(|kept| {
                    columns.iter().any(|column| {
                        !column_names(report, schema_object, column, at)
                            .iter()
                            .any(|name| kept.contains(name))
                    })
                })
            });
            if column_removed {
                continue;
            }

            findings.push(
                Finding::new(
                    HazardId::MissingSchemaObjectRestoration,
                    rebuild.drop_line,
                    format!(
                        "Dropping `{}` removes {} `{}` from line {}. The input does not recreate it.",
                        rebuild.dropped_table(),
                        schema_object.kind.label(),
                        schema_object.name,
                        schema_object.line
                    ),
                    format!(
                        "Recreate {} `{}` on the replacement table after dropping the original, or remove it explicitly before the rebuild if the omission is intentional.",
                        schema_object.kind.label(),
                        schema_object.name
                    ),
                )
                .with_related_line(schema_object.line),
            );
        }
    }

    findings.extend(changed_delete_actions(report));

    for pragma in &report.foreign_keys_pragmas_in_transactions {
        findings.push(Finding::new(
            HazardId::ForeignKeysPragmaInsideTransaction,
            pragma.line,
            format!(
                "SQLite ignores attempts to turn PRAGMA foreign_keys {} while a transaction is active.",
                if pragma.requested_enabled { "ON" } else { "OFF" }
            ),
            if pragma.requested_enabled {
                "Move PRAGMA foreign_keys=ON outside the transaction: before BEGIN or after COMMIT."
            } else {
                "Set PRAGMA foreign_keys=OFF before BEGIN, run PRAGMA foreign_key_check before COMMIT, and restore the previous setting after the transaction ends."
            },
        ));
    }

    findings.sort_by_key(|finding| finding.line);
    findings
}

/// Whether a change made by statement `statement_index` is in effect when
/// statement `at` runs.
fn holds_at(statement_index: usize, undone_at: Option<usize>, at: usize) -> bool {
    statement_index < at && undone_at.is_none_or(|undone| undone > at)
}

/// `SQLD004`: the rebuilt table referenced another table with an `ON DELETE`
/// action, and the table that replaces it declares the same foreign key, on
/// the same columns and to the same table, with another action. Both sides
/// are followed through renames, column drops and rollbacks. Only a match
/// that is not in doubt is reported: not a replacement that leaves the
/// foreign key out or whose foreign keys are not known, a rebuild where
/// `CREATE TABLE IF NOT EXISTS`, which may have done nothing, declares either
/// table, a parent renamed during the rebuild or one whose columns were
/// renamed, or a foreign key a `DROP COLUMN` may have removed.
fn changed_delete_actions(report: &ScanReport) -> Vec<Finding> {
    // Every name a table declared under a name may get through renames, so
    // each rebuild looks only at the foreign keys that can belong to it.
    let mut renames: HashMap<&str, Vec<&str>> = HashMap::new();
    for change in &report.table_changes {
        if let TableChangeKind::RenamedTo { name, .. } = &change.kind {
            renames
                .entry(change.table.1.as_str())
                .or_default()
                .push(name.as_str());
        }
    }
    let mut reachable: HashMap<&str, HashSet<&str>> = HashMap::new();
    let declared_names = report
        .delete_action_references
        .iter()
        .map(|reference| reference.dependent_identity.1.as_str())
        .chain(
            report
                .foreign_keys
                .iter()
                .map(|key| key.dependent_identity.1.as_str()),
        );
    for declared in declared_names {
        if reachable.contains_key(declared) {
            continue;
        }
        let mut names = HashSet::from([declared]);
        let mut pending = vec![declared];
        while let Some(name) = pending.pop() {
            for &next in renames.get(name).into_iter().flatten() {
                if names.insert(next) {
                    pending.push(next);
                }
            }
        }
        reachable.insert(declared, names);
    }
    let may_be = |declared: &str, name: &str| {
        reachable
            .get(declared)
            .is_some_and(|names| names.contains(name))
    };

    let mut findings = Vec::new();
    for rebuild in &report.rebuilds {
        let at = rebuild.drop_statement_index;
        let (after, before) = rebuild.replacement_changes;
        let Some(dropped) = rebuild.dropped_table_parts().last() else {
            continue;
        };
        let replacement = match rebuild.kind {
            RebuildKind::Rename => &rebuild.temporary_table_parts,
            RebuildKind::Recreate | RebuildKind::RenameAway => &rebuild.original_table_parts,
        };
        let Some(replacement_name) = replacement.last() else {
            continue;
        };
        // A drop a rollback undid before the replacement took its place,
        // or names an attached database or a temp table may share, leave
        // which tables the declarations belong to in doubt.
        let shared_with_temp = |name: &String| report.temp_names.iter().any(|temp| temp == name);
        if drop_undone_at(report, rebuild).is_some_and(|undone| undone < before)
            || report.attaches
            || shared_with_temp(dropped)
            || shared_with_temp(replacement_name)
        {
            continue;
        }

        let originals: Vec<_> = report
            .delete_action_references
            .iter()
            .filter(|reference| {
                may_be(&reference.dependent_identity.1, dropped)
                    && in_schema_of(rebuild, &reference.dependent_identity.0)
                    && rebuild
                        .replacement_schema
                        .as_ref()
                        .is_none_or(|schema| *schema == reference.dependent_identity.0)
            })
            .filter_map(|reference| {
                reference_state(report, reference, at).map(|state| (reference, state))
            })
            .filter(|(reference, state)| {
                state.dependent_known
                    && state.dependent_name == *dropped
                    && reference.statement_index < after
            })
            .collect();
        if originals.is_empty() {
            continue;
        }
        let is_original = |key: &ForeignKeyDeclaration| {
            originals.iter().any(|(reference, _)| {
                reference.statement_index == key.statement_index && reference.line == key.line
            })
        };
        let keys: Vec<_> = report
            .foreign_keys
            .iter()
            .filter(|key| {
                key.statement_index >= after
                    && key.statement_index < before
                    && may_be(&key.dependent_identity.1, replacement_name)
                    && !is_original(key)
                    && rebuild
                        .replacement_schema
                        .as_ref()
                        .is_none_or(|schema| *schema == key.dependent_identity.0)
            })
            .filter_map(|key| {
                reference_state(report, &key.as_reference(DeleteAction::Cascade), before)
                    .map(|state| (key, state))
            })
            .filter(|(_, state)| state.dependent_known && state.dependent_name == *replacement_name)
            .collect();
        // CREATE TABLE IF NOT EXISTS may have done nothing, so neither side
        // of such a rebuild is known.
        if keys.iter().any(|(key, _)| key.if_not_exists)
            || originals
                .iter()
                .any(|(reference, _)| reference.if_not_exists)
        {
            continue;
        }

        // A DROP COLUMN of any name a referencing column had may have
        // taken the foreign key with it, which this check does not follow.
        let column_names = |declared: &[String]| {
            let mut names: Vec<String> = declared.to_vec();
            for change in &report.column_changes {
                if let ColumnChangeKind::RenamedTo(to) = &change.kind
                    && names.contains(&change.column)
                    && !names.contains(to)
                {
                    names.push(to.clone());
                }
            }
            names
        };
        let dropped_column = |declared: &DeleteActionReference, until: usize| {
            let Some(columns) = &declared.columns else {
                return true;
            };
            let names = column_names(columns);
            report.column_changes.iter().any(|change| {
                change.kind == ColumnChangeKind::Dropped
                    && change.statement_index > declared.statement_index
                    && holds_at(change.statement_index, change.undone_at, until)
                    && names.contains(&change.column)
                    && change
                        .table_parts
                        .last()
                        .is_some_and(|table| may_be(&declared.dependent_identity.1, table))
            })
        };
        let keys: Vec<_> = keys
            .into_iter()
            .filter(|(key, _)| !dropped_column(&key.as_reference(DeleteAction::Cascade), before))
            .collect();

        for (reference, state) in &originals {
            let Some(columns) = &state.columns else {
                continue;
            };
            if dropped_column(reference, at) {
                continue;
            }
            // The parent must have one name, and keep it between the drop and
            // the completion.
            let parents: Vec<&String> = state
                .referenced
                .iter()
                .filter_map(|parts| parts.last())
                .collect();
            if parents.is_empty()
                || parents.iter().any(|parent| *parent != parents[0])
                || report.table_changes.iter().any(|change| {
                    change.statement_index >= at
                        && holds_at(change.statement_index, change.undone_at, before)
                        && matches!(&change.kind, TableChangeKind::RenamedTo { name, .. }
                            if parents.contains(&&change.table.1) || parents.contains(&name))
                })
            {
                continue;
            }
            let signature = |key: &ForeignKeyDeclaration, columns: &Option<Vec<String>>| {
                (
                    key.dependent_identity.0.clone(),
                    columns.clone(),
                    key.referenced_columns.clone(),
                )
            };
            // Every foreign key the original has, with an ON DELETE action or
            // not: two with the same columns and parent cannot be told apart.
            let twins = report
                .foreign_keys
                .iter()
                .filter(|key| {
                    key.columns.is_some()
                        && key.dependent_identity == reference.dependent_identity
                        && key.referenced_columns == reference.referenced_columns
                        && key.statement_index < after
                })
                .filter_map(|key| {
                    reference_state(report, &key.as_reference(DeleteAction::Cascade), at)
                })
                .filter(|other| {
                    other.dependent_known
                        && other.dependent_name == *dropped
                        && other.columns == state.columns
                        && other.referenced.last() == state.referenced.last()
                })
                .count();
            if twins > 1 {
                continue;
            }
            let same_key: Vec<_> =
                keys.iter()
                    .filter(|(key, key_state)| {
                        signature(key, &key_state.columns)
                            == (
                                reference.dependent_identity.0.clone(),
                                Some(columns.clone()),
                                reference.referenced_columns.clone(),
                            )
                            && key_state.referenced.iter().any(|table| {
                                table.last().is_some_and(|name| parents.contains(&name))
                            })
                    })
                    .collect();
            let wanted = action_name(reference.action);
            if same_key
                .iter()
                .any(|(key, _)| key.on_delete.as_deref() == Some(wanted))
            {
                continue;
            }
            // One replacement key, with one parent name, whose parent's
            // columns no RENAME COLUMN touched since either declaration.
            let [(key, key_state)] = same_key.as_slice() else {
                continue;
            };
            let mut parent_names: Vec<&String> = parents.clone();
            parent_names.extend(key_state.referenced.iter().filter_map(|parts| parts.last()));
            parent_names.extend(reference.referenced_table_parts.last());
            parent_names.extend(key.referenced_table_parts.last());
            let since = reference.statement_index.min(key.statement_index);
            if key_state
                .referenced
                .iter()
                .filter_map(|parts| parts.last())
                .any(|name| name != parents[0])
                || report.column_changes.iter().any(|change| {
                    matches!(change.kind, ColumnChangeKind::RenamedTo(_))
                        && change.statement_index > since
                        && holds_at(change.statement_index, change.undone_at, before)
                        && change
                            .table_parts
                            .last()
                            .is_some_and(|table| parent_names.contains(&table))
                })
            {
                continue;
            }
            let parent = key_state.referenced.last().map_or_else(
                || reference.referenced_table.clone(),
                |parts| parts.join("."),
            );
            let now = key.on_delete.as_deref().unwrap_or("NO ACTION");
            findings.push(
                Finding::new(
                    HazardId::DeleteActionChangedByRebuild,
                    key.line,
                    format!(
                        "`{}` ({}) referenced `{}` with {} on line {}; the table that replaces it declares that foreign key on line {} with {}. With foreign keys on, deleting a `{}` row then {}.",
                        rebuild.original_table,
                        columns.join(", "),
                        parent,
                        reference.action.sql(),
                        reference.line,
                        key.line,
                        key.on_delete
                            .as_deref()
                            .map_or("no ON DELETE clause, which is NO ACTION".to_string(), |action| format!("ON DELETE {action}")),
                        parent,
                        match now {
                            "CASCADE" => "deletes the rows that point at it",
                            "SET NULL" => "sets their reference to NULL, or fails if the column is NOT NULL",
                            "SET DEFAULT" => "resets their reference to its default",
                            "RESTRICT" => "fails at once while rows point at it",
                            _ => "can fail with a foreign key violation while rows point at it, at the end of the statement or, for a deferred constraint, at COMMIT",
                        }
                    ),
                    format!(
                        "Declare the foreign key with {} on the replacement table. If the new action is intended, check what deleting a `{}` row now does; this finding stays for that rebuild.",
                        reference.action.sql(),
                        parent
                    ),
                )
                .with_related_line(reference.line),
            );
        }
    }
    findings
}

fn action_name(action: DeleteAction) -> &'static str {
    match action {
        DeleteAction::Cascade => "CASCADE",
        DeleteAction::SetNull => "SET NULL",
        DeleteAction::SetDefault => "SET DEFAULT",
    }
}

/// Whether `rebuild` dropped a table in `schema`, as far as the drop tells.
fn in_schema_of(rebuild: &RebuildSequence, schema: &str) -> bool {
    rebuild
        .original_schema
        .as_ref()
        .is_none_or(|original| original == schema)
}

/// The dependent's name and the names its parent may have when statement `at`
/// runs. A renamed dependent keeps its references, and SQLite rewrites a
/// reference when its parent is renamed, unless `legacy_alter_table` is on
/// and foreign keys are off. `None` if the dependent was dropped, lost the
/// referencing column, or its creation was rolled back by then.
fn reference_at(
    report: &ScanReport,
    reference: &DeleteActionReference,
    at: usize,
) -> Option<(String, Vec<Vec<String>>)> {
    reference_state(report, reference, at).map(|state| (state.dependent_table, state.referenced))
}

/// Where a reference stands when statement `at` runs, as `reference_at`
/// follows it.
struct ReferenceState {
    dependent_table: String,
    /// The dependent's name then, without its schema.
    dependent_name: String,
    /// False after a rename that may have hit another table of its name.
    dependent_known: bool,
    /// The referencing columns under the names `RENAME COLUMN` gave them,
    /// or `None` when a rename may have hit another table.
    columns: Option<Vec<String>>,
    referenced: Vec<Vec<String>>,
}

fn reference_state(
    report: &ScanReport,
    reference: &DeleteActionReference,
    at: usize,
) -> Option<ReferenceState> {
    if !holds_at(reference.statement_index, reference.undone_at, at) {
        return None;
    }
    let (schema, declared) = &reference.dependent_identity;
    // The dependent's names and the statement that gave it each.
    let mut names = vec![(reference.statement_index, declared.clone())];
    // After a rename that may have hit another table of the dependent's
    // name, a drop cannot be matched to the dependent, so the reference
    // stays.
    let mut dependent_known = true;
    // The first such rename: a column drop after it may be on another table.
    let mut unknown_since = None;
    let mut referenced = vec![reference.referenced_table_parts.clone()];

    for change in &report.table_changes {
        if change.statement_index <= reference.statement_index
            || !holds_at(change.statement_index, change.undone_at, at)
        {
            continue;
        }
        let (changed_schema, table) = &change.table;
        let dependent = &names.last().expect("the declared name").1;
        match &change.kind {
            TableChangeKind::Dropped => {
                if dependent_known && changed_schema == schema && table == dependent {
                    return None;
                }
            }
            TableChangeKind::RenamedTo {
                name,
                rewrites_references,
                unqualified,
                shadowed,
            } => {
                let unsure = *shadowed || (*unqualified && changed_schema != schema);
                let renames_parent = |parent: &Vec<String>| parent.last() == Some(table);
                if unsure || rewrites_references.is_none() {
                    if referenced.iter().any(renames_parent) {
                        referenced.push(vec![name.clone()]);
                    }
                } else if changed_schema == schema && *rewrites_references == Some(true) {
                    for parent in referenced
                        .iter_mut()
                        .filter(|parent| renames_parent(parent))
                    {
                        *parent = vec![name.clone()];
                    }
                }
                if table == dependent {
                    if unsure {
                        dependent_known = false;
                        unknown_since.get_or_insert(change.statement_index);
                    } else if changed_schema == schema {
                        names.push((change.statement_index, name.clone()));
                    }
                }
            }
        }
    }

    // A DROP COLUMN of the referencing column, under the name it was declared
    // with, on the dependent, removes the reference. Not one a rollback undid,
    // one that may have hit a temp or attached table of that name or that
    // follows a table rename that may have hit another table, or one after a
    // RENAME COLUMN took the reference to another name.
    let name_at = |statement: usize| {
        names
            .iter()
            .rev()
            .find(|(since, _)| *since < statement)
            .map(|(_, name)| name)
    };
    let on_dependent = |change: &scanner::ColumnChange| {
        change.table_parts.last() == name_at(change.statement_index)
            && (change.table_parts.len() == 1 || change.table_parts[0] == *schema)
    };
    let column_dropped = report.column_changes.iter().any(|change| {
        change.kind == ColumnChangeKind::Dropped
            && Some(&change.column) == reference.column.as_ref()
            && change.statement_index > reference.statement_index
            && holds_at(change.statement_index, change.undone_at, at)
            && !change.uncertain
            && unknown_since.is_none_or(|since| change.statement_index < since)
            && on_dependent(change)
            && !report.column_changes.iter().any(|rename| {
                matches!(&rename.kind, ColumnChangeKind::RenamedTo(to) if *to != rename.column)
                    && rename.column == change.column
                    && rename.statement_index > reference.statement_index
                    && holds_at(
                        rename.statement_index,
                        rename.undone_at,
                        change.statement_index,
                    )
                    && (rename.uncertain || rename.table.0 == *schema)
                    && on_dependent(rename)
            })
    });
    if column_dropped {
        return None;
    }
    let mut columns = reference.columns.clone();
    for change in &report.column_changes {
        let ColumnChangeKind::RenamedTo(to) = &change.kind else {
            continue;
        };
        if change.statement_index <= reference.statement_index
            || !holds_at(change.statement_index, change.undone_at, at)
            || !on_dependent(change)
        {
            continue;
        }
        let Some(list) = columns.as_mut() else {
            break;
        };
        if !list.contains(&change.column) {
            continue;
        }
        if change.uncertain
            || change.table.0 != *schema
            || unknown_since.is_some_and(|since| change.statement_index >= since)
        {
            columns = None;
            continue;
        }
        for column in list.iter_mut().filter(|column| **column == change.column) {
            *column = to.clone();
        }
    }

    let dependent = &names.last().expect("the declared name").1;
    let dependent_table = if dependent == declared {
        reference.dependent_table.clone()
    } else if schema == "main" {
        dependent.clone()
    } else {
        format!("{schema}.{dependent}")
    };
    Some(ReferenceState {
        dependent_table,
        dependent_name: dependent.clone(),
        dependent_known,
        columns,
        referenced,
    })
}

/// The `ROLLBACK` that undid the drop of a rebuild, if one did.
fn drop_undone_at(report: &ScanReport, rebuild: &RebuildSequence) -> Option<usize> {
    report
        .table_changes
        .iter()
        .find(|change| change.statement_index == rebuild.drop_statement_index)
        .and_then(|change| change.undone_at)
}

/// Whether each declaration in `report.schema_objects` created its object.
/// IF NOT EXISTS does nothing while an object of that name exists, and SQLite
/// keeps the first definition. Where the scanner cannot tell whether the
/// earlier object is still there, `assume_gone` decides. Declarations are
/// decided in statement order, so each earlier one is decided once.
fn creations(report: &ScanReport, assume_gone: bool) -> Vec<bool> {
    let objects = &report.schema_objects;
    let mut order: Vec<usize> = (0..objects.len()).collect();
    order.sort_by_key(|&index| objects[index].statement_index);
    let mut created = vec![false; objects.len()];
    for &index in &order {
        let schema_object = &objects[index];
        created[index] = !schema_object.if_not_exists
            || !objects.iter().enumerate().any(|(earlier_index, earlier)| {
                earlier.kind == schema_object.kind
                    && earlier.identity == schema_object.identity
                    && earlier.statement_index < schema_object.statement_index
                    && created[earlier_index]
                    && exists_at(report, earlier, schema_object.statement_index, assume_gone)
            });
    }
    created
}

/// Whether an index or trigger is there when statement `at` runs: created and
/// not rolled back, not dropped, not gone with its table, and not followed by
/// a plain CREATE of the same name on the same table, which succeeds only
/// once the object is gone and then stands for it. Where a rename leaves the
/// object's table uncertain, `assume_gone` says whether a drop of any name
/// the table may have ends the object.
fn exists_at(
    report: &ScanReport,
    schema_object: &SchemaObject,
    at: usize,
    assume_gone: bool,
) -> bool {
    let tables_then = |statement: usize| {
        let tables = tables_at(report, schema_object, statement);
        match (tables.certain, assume_gone) {
            (true, _) => vec![tables.current],
            (false, true) => tables.names,
            (false, false) => Vec::new(),
        }
    };
    let created_again = report.schema_objects.iter().any(|later| {
        later.kind == schema_object.kind
            && later.identity == schema_object.identity
            && later.statement_index > schema_object.statement_index
            && !later.if_not_exists
            && holds_at(later.statement_index, later.undone_at, at)
            && tables_then(later.statement_index).iter().any(|table| {
                name_parts_match(table, effective_table_parts(later, &report.rebuilds))
            })
    });
    let dropped = report.dropped_schema_objects.iter().any(|dropped| {
        dropped.kind == schema_object.kind
            && dropped.identity == schema_object.identity
            && dropped.statement_index > schema_object.statement_index
            && holds_at(dropped.statement_index, dropped.undone_at, at)
    });
    let table_dropped = report.table_changes.iter().any(|change| {
        change.kind == TableChangeKind::Dropped
            && change.statement_index > schema_object.statement_index
            && holds_at(change.statement_index, change.undone_at, at)
            && change.table.0 == schema_object.table_schema
            && tables_then(change.statement_index)
                .iter()
                .any(|table| table.last() == Some(&change.table.1))
    });
    let lost_in_rebuild = report.rebuilds.iter().any(|rebuild| {
        rebuild.drop_statement_index > schema_object.statement_index
            && holds_at(
                rebuild.drop_statement_index,
                drop_undone_at(report, rebuild),
                at,
            )
            && in_schema_of(rebuild, &schema_object.table_schema)
            && tables_then(rebuild.drop_statement_index)
                .iter()
                .any(|table| name_parts_match(table, rebuild.dropped_table_parts()))
    });
    holds_at(schema_object.statement_index, schema_object.undone_at, at)
        && !dropped
        && !table_dropped
        && !lost_in_rebuild
        && !created_again
}

/// The columns of the table that takes the original's place, under every name
/// a `RENAME COLUMN` gave them: on the replacement before a rename swap, or on
/// the recreated table before the rows are copied back. In a rename-away
/// rebuild every such rename under the original name counts, since the
/// rebuild does not record where the replacement was created. A column that
/// `ADD COLUMN` gave the replacement after its CREATE counts too, unless a
/// later `DROP COLUMN` took it away again under its name then.
fn replacement_columns(report: &ScanReport, rebuild: &RebuildSequence) -> Option<Vec<String>> {
    let mut columns = rebuild.replacement_columns.clone()?;
    let replacement = match rebuild.kind {
        RebuildKind::Rename => &rebuild.temporary_table_parts,
        RebuildKind::Recreate | RebuildKind::RenameAway => &rebuild.original_table_parts,
    };
    for change in &report.column_changes {
        let on_replacement = match rebuild.kind {
            RebuildKind::Rename => {
                change.statement_index < rebuild.replacement_statement_index
                    && name_parts_match(&change.table_parts, &rebuild.temporary_table_parts)
            }
            RebuildKind::Recreate => {
                change.statement_index > rebuild.replacement_statement_index
                    && name_parts_match(&change.table_parts, &rebuild.original_table_parts)
            }
            RebuildKind::RenameAway => {
                name_parts_match(&change.table_parts, &rebuild.original_table_parts)
            }
        };
        if let ColumnChangeKind::RenamedTo(to) = &change.kind
            && on_replacement
            && columns.contains(&change.column)
        {
            columns.push(to.clone());
        }
    }
    let (after, before) = rebuild.replacement_changes;
    let in_window = |change: &scanner::ColumnChange| {
        change.statement_index > after
            && change.statement_index < before
            && holds_at(change.statement_index, change.undone_at, before)
            && name_parts_match(&change.table_parts, replacement)
    };
    for added in report
        .column_changes
        .iter()
        .filter(|change| change.kind == ColumnChangeKind::Added && in_window(change))
    {
        // An addition that may have reached the replacement leaves its
        // columns unknown.
        let schema = rebuild
            .replacement_schema
            .as_ref()
            .filter(|_| !added.uncertain)?;
        if added.table.0 != *schema {
            continue;
        }
        // Gone again if the table it reached was dropped before the
        // replacement was put in place.
        let table_dropped = report.table_changes.iter().any(|change| {
            change.kind == TableChangeKind::Dropped
                && change.statement_index > added.statement_index
                && holds_at(change.statement_index, change.undone_at, before)
                && change.table == added.table
        });
        if table_dropped {
            continue;
        }
        let mut name = added.column.clone();
        let mut dropped = false;
        for change in report.column_changes.iter().filter(|change| {
            change.statement_index > added.statement_index
                && in_window(change)
                && !change.uncertain
                && change.table == added.table
        }) {
            if change.column != name {
                continue;
            }
            match &change.kind {
                ColumnChangeKind::RenamedTo(to) => name = to.clone(),
                ColumnChangeKind::Dropped => dropped = true,
                ColumnChangeKind::Added => {}
            }
        }
        if !dropped {
            columns.push(name);
        }
    }
    Some(columns)
}

/// Every name an indexed column may have when statement `at` runs, following
/// `ALTER TABLE ... RENAME COLUMN` on the index's table under the name the
/// table has at that statement.
fn column_names(
    report: &ScanReport,
    schema_object: &SchemaObject,
    column: &str,
    at: usize,
) -> Vec<String> {
    let mut names = vec![column.to_string()];
    for change in &report.column_changes {
        if let ColumnChangeKind::RenamedTo(to) = &change.kind
            && change.statement_index > schema_object.statement_index
            && change.statement_index < at
            && names.contains(&change.column)
            && tables_at(report, schema_object, change.statement_index)
                .names
                .iter()
                .any(|table| name_parts_match(table, &change.table_parts))
        {
            names.push(to.clone());
        }
    }
    names
}

/// The names the table that took the original's place may have when statement
/// `at` runs, following renames after the rebuild.
fn replacement_names_at(
    report: &ScanReport,
    rebuild: &RebuildSequence,
    at: usize,
) -> Vec<Vec<String>> {
    let mut names = vec![rebuild.original_table_parts.clone()];
    for change in &report.table_changes {
        let TableChangeKind::RenamedTo { name, shadowed, .. } = &change.kind else {
            continue;
        };
        if change.statement_index <= rebuild.replacement_statement_index
            || !holds_at(change.statement_index, change.undone_at, at)
            || !in_schema_of(rebuild, &change.table.0)
        {
            continue;
        }
        let renamed = |table: &Vec<String>| table.last() == Some(&change.table.1);
        if *shadowed {
            if names.iter().any(renamed) {
                names.push(vec![name.clone()]);
            }
        } else {
            for table in names.iter_mut().filter(|table| renamed(table)) {
                *table = vec![name.clone()];
            }
        }
    }
    names
}

/// Whether the table that took the original's place is dropped again before
/// statement `to`, by a plain drop or by a later rebuild.
fn dropped_between(report: &ScanReport, rebuild: &RebuildSequence, to: usize) -> bool {
    let from = rebuild.replacement_statement_index;
    let dropped = report.table_changes.iter().any(|change| {
        let (schema, name) = &change.table;
        change.kind == TableChangeKind::Dropped
            && change.statement_index > from
            && holds_at(change.statement_index, change.undone_at, to)
            && in_schema_of(rebuild, schema)
            && replacement_names_at(report, rebuild, change.statement_index)
                .iter()
                .any(|table| table.last() == Some(name))
    });
    dropped
        || report.rebuilds.iter().any(|later| {
            later.drop_statement_index > from
                && holds_at(
                    later.drop_statement_index,
                    drop_undone_at(report, later),
                    to,
                )
                && replacement_names_at(report, rebuild, later.drop_statement_index)
                    .iter()
                    .any(|table| name_parts_match(later.dropped_table_parts(), table))
        })
}

/// Where an index or trigger is when a statement runs.
struct ObjectTables {
    /// Its table, following renames in order.
    current: Vec<String>,
    /// Every name the table may have: a rename that may have hit another
    /// table of that name adds one instead of replacing the old one.
    names: Vec<Vec<String>>,
    /// No such rename applied, so `current` is the table.
    certain: bool,
}

/// The table of an index or trigger when statement `at` runs: the object stays
/// on its table through `ALTER TABLE ... RENAME TO`.
fn tables_at(report: &ScanReport, schema_object: &SchemaObject, at: usize) -> ObjectTables {
    let current = effective_table_parts(schema_object, &report.rebuilds).to_vec();
    let mut tables = ObjectTables {
        names: vec![current.clone()],
        current,
        certain: true,
    };
    for change in &report.table_changes {
        let TableChangeKind::RenamedTo {
            name,
            unqualified,
            shadowed,
            ..
        } = &change.kind
        else {
            continue;
        };
        if change.statement_index <= schema_object.statement_index
            || !holds_at(change.statement_index, change.undone_at, at)
        {
            continue;
        }
        let (schema, table) = &change.table;
        let renamed = |candidate: &Vec<String>| candidate.last() == Some(table);
        if *schema == schema_object.table_schema && !shadowed {
            for candidate in tables.names.iter_mut().filter(|name| renamed(name)) {
                *candidate = vec![name.clone()];
            }
            if renamed(&tables.current) {
                tables.current = vec![name.clone()];
            }
        } else if *unqualified && tables.names.iter().any(renamed) {
            // The rename may have hit a temp table of that name, or the
            // object's table in another schema than the one resolved.
            tables.names.push(vec![name.clone()]);
            tables.certain = false;
        }
    }
    tables
}

fn effective_table_parts<'a>(
    schema_object: &'a SchemaObject,
    rebuilds: &'a [RebuildSequence],
) -> &'a [String] {
    rebuilds
        .iter()
        .rev()
        .find(|rebuild| {
            rebuild.kind == RebuildKind::Rename
                && schema_object.statement_index > rebuild.drop_statement_index
                && schema_object.statement_index < rebuild.replacement_statement_index
                && name_parts_match(&schema_object.table_parts, &rebuild.temporary_table_parts)
        })
        .map_or(&schema_object.table_parts, |rebuild| {
            rebuild.original_table_parts.as_slice()
        })
}

fn name_parts_match(left: &[String], right: &[String]) -> bool {
    left == right
        || ((left.len() == 1 || right.len() == 1)
            && left.last().is_some_and(|left_leaf| {
                right
                    .last()
                    .is_some_and(|right_leaf| left_leaf == right_leaf)
            }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hazard_codes_are_stable() {
        assert_eq!(
            HazardId::ALL
                .iter()
                .map(|hazard| hazard.code())
                .collect::<Vec<_>>(),
            ["SQLD001", "SQLD002", "SQLD003", "SQLD004"]
        );
    }

    #[test]
    fn display_includes_code_and_title() {
        assert_eq!(
            HazardId::ForeignKeysPragmaInsideTransaction.to_string(),
            "SQLD002: changing PRAGMA foreign_keys inside a transaction has no effect"
        );
    }

    #[test]
    fn a_finding_has_no_related_line_until_one_is_set() {
        let finding = Finding::new(HazardId::DeleteActionOnRebuild, 12, "detail", "help");
        assert_eq!(finding.related_line, None);
        assert_eq!(finding.with_related_line(3).related_line, Some(3));
    }
}
