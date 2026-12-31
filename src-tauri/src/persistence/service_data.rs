//! The data folder a service used with each version line of its package (ADR 0038).

use rusqlite::{Connection, OptionalExtension, params};

use super::{DbResult, new_id};

pub fn get(conn: &Connection, service_id: &str, series: &str) -> DbResult<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT data_path FROM service_data_folders
             WHERE service_instance_id = ?1 AND series = ?2",
            [service_id, series],
            |r| r.get(0),
        )
        .optional()?)
}

pub fn list(conn: &Connection, service_id: &str) -> DbResult<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT data_path FROM service_data_folders WHERE service_instance_id = ?1 ORDER BY series",
    )?;
    Ok(stmt
        .query_map([service_id], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}

pub fn set(conn: &Connection, service_id: &str, series: &str, data_path: &str) -> DbResult<()> {
    conn.execute(
        "INSERT INTO service_data_folders (id, service_instance_id, series, data_path)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (service_instance_id, series) DO UPDATE SET data_path = excluded.data_path",
        params![new_id(), service_id, series, data_path],
    )?;
    Ok(())
}

pub fn remove(conn: &Connection, service_id: &str, series: &str) -> DbResult<()> {
    conn.execute(
        "DELETE FROM service_data_folders WHERE service_instance_id = ?1 AND series = ?2",
        [service_id, series],
    )?;
    Ok(())
}

/// Labels the service's snapshots that don't say yet which version line they're from.
pub fn label_snapshots(conn: &Connection, service_id: &str, series: &str) -> DbResult<()> {
    conn.execute(
        "UPDATE database_backups SET data_series = ?2
         WHERE service_instance_id = ?1 AND kind = 'snapshot' AND data_series IS NULL",
        [service_id, series],
    )?;
    Ok(())
}

pub fn snapshot_series(conn: &Connection, backup_id: &str) -> DbResult<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT data_series FROM database_backups WHERE id = ?1",
            [backup_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten())
}
