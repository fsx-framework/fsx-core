// SPDX-License-Identifier: GPL-3.0-only
//! Groups that no grade manages: `[groups.<id>]` without
//! `manager_min_grade`.
//!
//! `group_definitions` names one of the group's grades, so such a group's
//! row holds its highest grade and this connection's temporary table names
//! the group. Every read of a manager grade goes through [`column`], which
//! is NULL for a group in the table. Seeding fills the table from the
//! configuration on the connection the service then runs on, in the
//! transaction that applies the policy.

use fsx_domain::groups::GroupId;
use rusqlite::Connection;

/// Create the empty table; every connection [`crate::open`] returns has it.
pub(crate) fn prepare(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS unmanaged_groups (group_id TEXT PRIMARY KEY) \
         STRICT, WITHOUT ROWID",
    )
}

/// Make `groups` the groups that no grade manages.
pub(crate) fn set<'a>(
    conn: &Connection,
    groups: impl Iterator<Item = &'a GroupId>,
) -> rusqlite::Result<()> {
    prepare(conn)?;
    conn.execute("DELETE FROM temp.unmanaged_groups", [])?;
    let mut insert = conn.prepare("INSERT INTO temp.unmanaged_groups (group_id) VALUES (?1)")?;
    for group in groups {
        insert.execute([group.as_str()])?;
    }
    Ok(())
}

/// The manager grade of `group_definitions d`, NULL when no grade manages
/// the group.
macro_rules! column {
    () => {
        "iif(d.group_id IN (SELECT group_id FROM temp.unmanaged_groups), NULL, \
         d.manager_min_grade)"
    };
}
pub(crate) use column;
