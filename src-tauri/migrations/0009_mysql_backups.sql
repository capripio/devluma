-- 0009_mysql_backups: database_backups accepts MySQL (ADR 0008 amendment). SQLite can't change
-- a CHECK, so the table is rebuilt. Restore-point links are set aside first: dropping a table
-- that rows still refer to breaks their foreign key.
CREATE TABLE project_backup_databases_kept AS SELECT * FROM project_backup_databases;
DROP TABLE project_backup_databases;

CREATE TABLE database_backups_new (
  id                   TEXT PRIMARY KEY,
  service_instance_id  TEXT NULL,
  service_name         TEXT NOT NULL,
  engine               TEXT NOT NULL CHECK (engine IN ('mariadb', 'mysql', 'postgresql', 'mongodb')),
  kind                 TEXT NOT NULL CHECK (kind IN ('logical', 'snapshot')),
  database_name        TEXT NULL,
  path                 TEXT NOT NULL,
  size_bytes           INTEGER NOT NULL,
  sha256               TEXT NULL,
  note                 TEXT NULL,
  operation_id         TEXT NULL,
  created_at           TEXT NOT NULL
);
INSERT INTO database_backups_new
  (id, service_instance_id, service_name, engine, kind, database_name, path, size_bytes, sha256,
   note, operation_id, created_at)
  SELECT id, service_instance_id, service_name, engine, kind, database_name, path, size_bytes,
         sha256, note, operation_id, created_at
  FROM database_backups;
DROP TABLE database_backups;
ALTER TABLE database_backups_new RENAME TO database_backups;
CREATE INDEX idx_database_backups_service ON database_backups (service_instance_id, created_at);

CREATE TABLE project_backup_databases (
  project_backup_id   TEXT NOT NULL REFERENCES project_backups (id) ON DELETE CASCADE,
  database_backup_id  TEXT NOT NULL REFERENCES database_backups (id),
  PRIMARY KEY (project_backup_id, database_backup_id)
);
INSERT INTO project_backup_databases (project_backup_id, database_backup_id)
  SELECT project_backup_id, database_backup_id FROM project_backup_databases_kept;
DROP TABLE project_backup_databases_kept;
