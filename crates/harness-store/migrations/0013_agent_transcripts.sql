CREATE TABLE agents (
    id TEXT PRIMARY KEY NOT NULL,
    run_id TEXT NOT NULL REFERENCES runs(id),
    task_id TEXT,
    parent_id TEXT REFERENCES agents(id),
    type TEXT NOT NULL,
    tier TEXT NOT NULL,
    model TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'active' CHECK(state IN ('active','completed','blocked')),
    prefix_json TEXT,
    next_seq INTEGER NOT NULL DEFAULT 0 CHECK(next_seq >= 0),
    calls INTEGER NOT NULL DEFAULT 0 CHECK(calls >= 0),
    reserved_usd REAL NOT NULL DEFAULT 0 CHECK(reserved_usd >= 0),
    output_tokens INTEGER NOT NULL DEFAULT 0 CHECK(output_tokens >= 0),
    FOREIGN KEY(run_id,task_id) REFERENCES tasks(run_id,id)
) STRICT;
CREATE TABLE transcript_blocks (
    agent_id TEXT NOT NULL REFERENCES agents(id),
    seq INTEGER NOT NULL CHECK(seq >= 0),
    block_index INTEGER NOT NULL CHECK(block_index >= 0),
    role TEXT NOT NULL CHECK(role IN ('user','assistant')),
    kind TEXT NOT NULL CHECK(kind IN ('text','tool_use','tool_result')),
    json TEXT NOT NULL CHECK(json_valid(json)),
    bytes INTEGER NOT NULL CHECK(bytes >= 0),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    PRIMARY KEY(agent_id,seq,block_index)
) STRICT;
CREATE TABLE compactions (
    agent_id TEXT NOT NULL REFERENCES agents(id),
    upto_seq INTEGER NOT NULL,
    summary_seq INTEGER NOT NULL,
    summary_end_seq INTEGER NOT NULL,
    visible_sequences_json TEXT NOT NULL CHECK(json_valid(visible_sequences_json)),
    PRIMARY KEY(agent_id,summary_seq)
) STRICT;
CREATE TRIGGER transcript_no_update BEFORE UPDATE ON transcript_blocks BEGIN SELECT RAISE(ABORT,'transcripts are append-only'); END;
CREATE TRIGGER transcript_no_delete BEFORE DELETE ON transcript_blocks BEGIN SELECT RAISE(ABORT,'transcripts are append-only'); END;
CREATE TRIGGER compactions_no_update BEFORE UPDATE ON compactions BEGIN SELECT RAISE(ABORT,'compactions are append-only'); END;
CREATE TRIGGER compactions_no_delete BEFORE DELETE ON compactions BEGIN SELECT RAISE(ABORT,'compactions are append-only'); END;
