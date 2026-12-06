-- Videos /play serves although Tubarr never released them, each with the egresses it resolves
-- through, in order. Rows past expires_at are refused by /play and removed by housekeeping.
CREATE TABLE registered_videos (
    video_id TEXT PRIMARY KEY NOT NULL,
    -- JSON array of egress names, at least one, tried in order.
    egress TEXT NOT NULL CHECK (json_valid(egress) AND json_array_length(egress) > 0),
    label TEXT CHECK (label IS NULL OR length(label) <= 200),
    -- Unix seconds. NULL never expires.
    expires_at INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) WITHOUT ROWID;

CREATE INDEX registered_videos_expiry ON registered_videos (expires_at) WHERE expires_at IS NOT NULL;
