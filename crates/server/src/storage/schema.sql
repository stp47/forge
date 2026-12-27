CREATE TABLE sessions (
    id TEXT PRIMARY KEY,
    meta BLOB NOT NULL,
    seq INTEGER NOT NULL DEFAULT 0,
    turn INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;

CREATE TABLE events (
    session TEXT NOT NULL REFERENCES sessions ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    first INTEGER NOT NULL,
    kind INTEGER NOT NULL,
    payload BLOB NOT NULL,
    boundary INTEGER NOT NULL,
    PRIMARY KEY (session, seq)
) WITHOUT ROWID;
CREATE INDEX page_starts ON events(session, first) WHERE boundary = 1;

CREATE TABLE receipts (
    session TEXT NOT NULL,
    request_id TEXT NOT NULL,
    start INTEGER NOT NULL,
    PRIMARY KEY (session, request_id),
    UNIQUE (session, start),
    FOREIGN KEY (session, start) REFERENCES events(session, seq) ON DELETE CASCADE
) WITHOUT ROWID;

CREATE TABLE pending (
    session TEXT NOT NULL REFERENCES sessions ON DELETE CASCADE,
    kind TEXT NOT NULL,
    name TEXT NOT NULL,
    first INTEGER NOT NULL,
    PRIMARY KEY (session, kind, name)
) WITHOUT ROWID;

CREATE TABLE messages (
    id INTEGER PRIMARY KEY,
    session TEXT NOT NULL REFERENCES sessions ON DELETE CASCADE,
    turn INTEGER NOT NULL,
    position INTEGER,
    body BLOB NOT NULL
);
CREATE INDEX session_messages ON messages(session);
CREATE INDEX archived_messages ON messages(session, id) WHERE position IS NULL;
CREATE UNIQUE INDEX context_order ON messages(session, position) WHERE position IS NOT NULL;
CREATE TABLE images (
    message INTEGER NOT NULL REFERENCES messages ON DELETE CASCADE,
    slot INTEGER NOT NULL,
    mime TEXT NOT NULL,
    data BLOB NOT NULL,
    PRIMARY KEY (message, slot)
) WITHOUT ROWID;
CREATE TABLE staged_results (
    session TEXT NOT NULL REFERENCES sessions ON DELETE CASCADE,
    ordinal INTEGER NOT NULL,
    message INTEGER NOT NULL REFERENCES messages ON DELETE CASCADE,
    PRIMARY KEY (session, ordinal)
) WITHOUT ROWID;

CREATE UNIQUE INDEX staged_message ON staged_results(message);

CREATE TABLE image_groups (
    target INTEGER NOT NULL REFERENCES messages ON DELETE CASCADE,
    ordinal INTEGER NOT NULL,
    source INTEGER NOT NULL UNIQUE REFERENCES messages ON DELETE CASCADE,
    PRIMARY KEY (target, ordinal)
) WITHOUT ROWID;

CREATE TABLE model_preferences (
    name TEXT PRIMARY KEY CHECK(name IN ('model','reasoning_effort')),
    endpoint_id INTEGER NOT NULL,
    configured TEXT NOT NULL,
    value TEXT NOT NULL
) WITHOUT ROWID;
