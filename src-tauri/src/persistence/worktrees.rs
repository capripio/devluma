//! Projects that are git worktrees of another project (ADR 0037).

use rusqlite::{Connection, OptionalExtension, params};

use super::{DbResult, now};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeRow {
    pub project_id: String,
    pub parent_project_id: String,
    /// The database Devluma made for it, if any.
    pub database_service_id: Option<String>,
    pub database_name: Option<String>,
}

pub fn insert(conn: &Connection, w: &WorktreeRow) -> DbResult<()> {
    conn.execute(
        "INSERT INTO project_worktrees
           (project_id, parent_project_id, database_service_id, database_name, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            w.project_id,
            w.parent_project_id,
            w.database_service_id,
            w.database_name,
            now()
        ],
    )?;
    Ok(())
}

pub fn find(conn: &Connection, project_id: &str) -> DbResult<Option<WorktreeRow>> {
    Ok(conn
        .query_row(
            "SELECT project_id, parent_project_id, database_service_id, database_name
             FROM project_worktrees WHERE project_id = ?1",
            [project_id],
            |r| {
                Ok(WorktreeRow {
                    project_id: r.get(0)?,
                    parent_project_id: r.get(1)?,
                    database_service_id: r.get(2)?,
                    database_name: r.get(3)?,
                })
            },
        )
        .optional()?)
}
