-- Projects with run history are archived rather than deleted: events and plans are
-- append-only audit records. Archived projects and their runs are hidden from clients.
ALTER TABLE projects ADD COLUMN archived_at TEXT;
