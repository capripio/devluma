//! Project restore points (ADR 0022): a copy of the project folder plus the database backups
//! taken with it. Files live under `<root>/backups/projects/<project>/<stamp>/`.

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;

use super::backups::{self, BackupRecord};
use super::{DbError, DbResult, new_id, now};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectBackup {
    pub id: String,
    pub project_id: String,
    pub project_name: String,
    /// The label the user gave it.
    pub name: String,
    /// Folder holding the copy of the project folder (`files\`).
    pub path: String,
    pub file_count: i64,
    pub size_bytes: i64,
    /// `node_modules` and `vendor` were left out of the copy.
    pub skipped_dependencies: bool,
    pub operation_id: Option<String>,
    pub created_at: String,
    /// The database backups taken with it.
    pub databases: Vec<BackupRecord>,
}

pub struct NewProjectBackup<'a> {
    pub project_id: &'a str,
    pub project_name: &'a str,
    pub name: &'a str,
    pub path: &'a str,
    pub file_count: u64,
    pub size_bytes: u64,
    pub skipped_dependencies: bool,
    pub operation_id: Option<&'a str>,
    pub database_backup_ids: &'a [String],
}

const COLUMNS: &str = "id, project_id, project_name, name, path, file_count, size_bytes, \
                       skipped_dependencies, operation_id, created_at";

fn from_row(r: &Row<'_>) -> rusqlite::Result<ProjectBackup> {
    Ok(ProjectBackup {
        id: r.get(0)?,
        project_id: r.get(1)?,
        project_name: r.get(2)?,
        name: r.get(3)?,
        path: r.get(4)?,
        file_count: r.get(5)?,
        size_bytes: r.get(6)?,
        skipped_dependencies: r.get(7)?,
        operation_id: r.get(8)?,
        created_at: r.get(9)?,
        databases: Vec::new(),
    })
}

fn with_databases(conn: &Connection, mut b: ProjectBackup) -> DbResult<ProjectBackup> {
    let ids: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT database_backup_id FROM project_backup_databases WHERE project_backup_id = ?1",
        )?;
        stmt.query_map([&b.id], |r| r.get(0))?
            .collect::<Result<_, _>>()?
    };
    b.databases = ids
        .iter()
        .map(|id| backups::get(conn, id))
        .collect::<DbResult<_>>()?;
    b.databases.sort_by(|a, b| {
        (&a.service_name, &a.database_name).cmp(&(&b.service_name, &b.database_name))
    });
    Ok(b)
}

pub fn insert(conn: &Connection, b: &NewProjectBackup<'_>) -> DbResult<ProjectBackup> {
    let id = new_id();
    conn.execute(
        &format!("INSERT INTO project_backups ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)"),
        params![
            id,
            b.project_id,
            b.project_name,
            b.name,
            b.path,
            i64::try_from(b.file_count).unwrap_or(i64::MAX),
            i64::try_from(b.size_bytes).unwrap_or(i64::MAX),
            b.skipped_dependencies,
            b.operation_id,
            now()
        ],
    )?;
    for db_id in b.database_backup_ids {
        conn.execute(
            "INSERT INTO project_backup_databases (project_backup_id, database_backup_id) VALUES (?1, ?2)",
            params![id, db_id],
        )?;
    }
    get(conn, &id)
}

pub fn get(conn: &Connection, id: &str) -> DbResult<ProjectBackup> {
    let b = conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM project_backups WHERE id = ?1"),
            [id],
            from_row,
        )
        .optional()?
        .ok_or(DbError::NotFound {
            entity: "restore point",
        })?;
    with_databases(conn, b)
}

/// A project's restore points, newest first.
pub fn list_for_project(conn: &Connection, project_id: &str) -> DbResult<Vec<ProjectBackup>> {
    let rows: Vec<ProjectBackup> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM project_backups WHERE project_id = ?1 ORDER BY created_at DESC, id DESC"
        ))?;
        stmt.query_map([project_id], from_row)?
            .collect::<Result<_, _>>()?
    };
    rows.into_iter().map(|b| with_databases(conn, b)).collect()
}

/// Removes the restore point and the database backup rows that belong only to it.
pub fn delete(conn: &Connection, id: &str) -> DbResult<Vec<BackupRecord>> {
    let b = get(conn, id)?;
    conn.execute(
        "DELETE FROM project_backup_databases WHERE project_backup_id = ?1",
        [id],
    )?;
    conn.execute("DELETE FROM project_backups WHERE id = ?1", [id])?;
    let mut removed = Vec::new();
    for d in b.databases {
        let still_used: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM project_backup_databases WHERE database_backup_id = ?1)",
            [&d.id],
            |r| r.get(0),
        )?;
        if !still_used {
            conn.execute("DELETE FROM database_backups WHERE id = ?1", [&d.id])?;
            removed.push(d);
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::backups::NewBackup;
    use crate::persistence::test_support::db;

    #[test]
    fn records_and_deletes_restore_points_with_their_databases() {
        let db = db();
        let (point, other) = db
            .write(|c| {
                let dump = backups::insert(
                    c,
                    &NewBackup {
                        service_name: "MariaDB",
                        engine: "mariadb",
                        kind: "logical",
                        database_name: Some("shop"),
                        path: r"C:\Devluma\backups\databases\s1\shop.sql",
                        ..Default::default()
                    },
                )?;
                let point = insert(
                    c,
                    &NewProjectBackup {
                        project_id: "p1",
                        project_name: "Shop",
                        name: "Before upgrade",
                        path: r"C:\Devluma\backups\projects\p1\x",
                        file_count: 3,
                        size_bytes: 10,
                        skipped_dependencies: true,
                        operation_id: None,
                        database_backup_ids: std::slice::from_ref(&dump.id),
                    },
                )?;
                let other = insert(
                    c,
                    &NewProjectBackup {
                        project_id: "p2",
                        project_name: "Blog",
                        name: "x",
                        path: r"C:\Devluma\backups\projects\p2\x",
                        file_count: 0,
                        size_bytes: 0,
                        skipped_dependencies: false,
                        operation_id: None,
                        database_backup_ids: &[],
                    },
                )?;
                Ok((point, other))
            })
            .unwrap();
        assert_eq!(point.databases.len(), 1);
        assert!(point.skipped_dependencies);
        let listed = db.read(|c| list_for_project(c, "p1")).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0].databases[0].database_name.as_deref(),
            Some("shop")
        );

        let removed = db.write(|c| delete(c, &point.id)).unwrap();
        assert_eq!(removed.len(), 1);
        assert!(db.read(backups::list).unwrap().is_empty());
        assert!(db.read(|c| get(c, &point.id)).is_err());
        assert!(db.read(|c| get(c, &other.id)).is_ok());
    }
}
