-- 0013_service_versions: which data folder a database service used with each version line
-- (ADR 0038), and the version line a data folder snapshot was taken from.
CREATE TABLE service_data_folders (
  id                  TEXT PRIMARY KEY,
  service_instance_id TEXT NOT NULL REFERENCES service_instances (id) ON DELETE CASCADE,
  series              TEXT NOT NULL,
  data_path           TEXT NOT NULL,
  UNIQUE (service_instance_id, series)
);
-- NULL = taken before the service ever switched; filled in at its first switch.
ALTER TABLE database_backups ADD COLUMN data_series TEXT NULL;
