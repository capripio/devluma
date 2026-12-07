-- 0007 — Project restore points (ADR 0022): a copy of the project folder under
-- <root>/backups/projects/, plus logical backups of the databases chosen with it (rows in
-- database_backups). Rows outlive the project (no foreign key), like database backups.
CREATE TABLE project_backups (
  id                    TEXT PRIMARY KEY,
  project_id            TEXT NOT NULL,
  project_name          TEXT NOT NULL,
  name                  TEXT NOT NULL,
  path                  TEXT NOT NULL,
  file_count            INTEGER NOT NULL,
  size_bytes            INTEGER NOT NULL,
  skipped_dependencies  INTEGER NOT NULL CHECK (skipped_dependencies IN (0, 1)),
  operation_id          TEXT NULL,
  created_at            TEXT NOT NULL
);
CREATE INDEX idx_project_backups_project ON project_backups (project_id, created_at);

CREATE TABLE project_backup_databases (
  project_backup_id   TEXT NOT NULL REFERENCES project_backups (id) ON DELETE CASCADE,
  database_backup_id  TEXT NOT NULL REFERENCES database_backups (id),
  PRIMARY KEY (project_backup_id, database_backup_id)
);
