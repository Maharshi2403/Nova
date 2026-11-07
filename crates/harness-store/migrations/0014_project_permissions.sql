CREATE TABLE project_permissions (
    project_id TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
    mode TEXT NOT NULL CHECK(mode IN ('default', 'acceptEdits', 'plan', 'trusted')),
    revision INTEGER NOT NULL DEFAULT 1 CHECK(revision > 0)
);

CREATE TABLE permission_events (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
CREATE TRIGGER permission_events_no_update BEFORE UPDATE ON permission_events BEGIN
    SELECT RAISE(ABORT, 'permission events are append-only');
END;
CREATE TRIGGER permission_events_no_delete BEFORE DELETE ON permission_events BEGIN
    SELECT RAISE(ABORT, 'permission events are append-only');
END;
