-- F-04a: transcripts may hold provider-run tool blocks (kind 'server_tool').
CREATE TABLE transcript_blocks_v2 (
    agent_id TEXT NOT NULL REFERENCES agents(id),
    seq INTEGER NOT NULL CHECK(seq >= 0),
    block_index INTEGER NOT NULL CHECK(block_index >= 0),
    role TEXT NOT NULL CHECK(role IN ('user','assistant')),
    kind TEXT NOT NULL CHECK(kind IN ('text','tool_use','tool_result','server_tool')),
    json TEXT NOT NULL CHECK(json_valid(json)),
    bytes INTEGER NOT NULL CHECK(bytes >= 0),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    PRIMARY KEY(agent_id,seq,block_index)
) STRICT;
INSERT INTO transcript_blocks_v2(agent_id,seq,block_index,role,kind,json,bytes,created_at)
    SELECT agent_id,seq,block_index,role,kind,json,bytes,created_at FROM transcript_blocks;
DROP TABLE transcript_blocks;
ALTER TABLE transcript_blocks_v2 RENAME TO transcript_blocks;
CREATE TRIGGER transcript_no_update BEFORE UPDATE ON transcript_blocks BEGIN SELECT RAISE(ABORT,'transcripts are append-only'); END;
CREATE TRIGGER transcript_no_delete BEFORE DELETE ON transcript_blocks BEGIN SELECT RAISE(ABORT,'transcripts are append-only'); END;
