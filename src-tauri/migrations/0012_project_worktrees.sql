-- 0012_project_worktrees: projects that are git worktrees of another project (ADR 0037).
-- `database_name` is set only when Devluma made a database for the worktree; it's dropped
-- (after a backup) when the worktree is removed. A shared database is never recorded.
CREATE TABLE project_worktrees (
  project_id          TEXT PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
  parent_project_id   TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
  database_service_id TEXT NULL REFERENCES service_instances (id) ON DELETE SET NULL,
  database_name       TEXT NULL,
  created_at          TEXT NOT NULL
);
CREATE INDEX idx_project_worktrees_parent ON project_worktrees (parent_project_id);
