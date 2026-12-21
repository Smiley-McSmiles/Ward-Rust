-- Matrix parity columns on matrix_rooms and new tables for read receipts,
-- poll votes, UTD event retries, and room widgets.

ALTER TABLE matrix_rooms ADD COLUMN pinned_event_ids_json TEXT NOT NULL DEFAULT '[]';
ALTER TABLE matrix_rooms ADD COLUMN fully_read_event_id TEXT NOT NULL DEFAULT '';
ALTER TABLE matrix_rooms ADD COLUMN marked_unread INTEGER NOT NULL DEFAULT 0;
ALTER TABLE matrix_rooms ADD COLUMN guest_access TEXT NOT NULL DEFAULT 'forbidden';
ALTER TABLE matrix_rooms ADD COLUMN server_acl_json TEXT NOT NULL DEFAULT '{}';
ALTER TABLE matrix_rooms ADD COLUMN alt_aliases_json TEXT NOT NULL DEFAULT '[]';
ALTER TABLE matrix_rooms ADD COLUMN predecessor_room_id TEXT NOT NULL DEFAULT '';

CREATE TABLE IF NOT EXISTS matrix_read_receipts (
    chat_id INTEGER NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL,
    thread_id TEXT NOT NULL DEFAULT '',
    event_id TEXT NOT NULL,
    receipt_type TEXT NOT NULL DEFAULT 'm.read',
    timestamp INTEGER NOT NULL,
    PRIMARY KEY (chat_id, user_id, thread_id)
);

CREATE TABLE IF NOT EXISTS matrix_poll_votes (
    chat_id INTEGER NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    poll_event_id TEXT NOT NULL,
    sender TEXT NOT NULL,
    answers_json TEXT NOT NULL,
    timestamp INTEGER NOT NULL,
    PRIMARY KEY (chat_id, poll_event_id, sender)
);

CREATE TABLE IF NOT EXISTS matrix_utd_events (
    chat_id INTEGER NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    event_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    sender_key TEXT NOT NULL,
    raw_event_json TEXT NOT NULL,
    PRIMARY KEY (chat_id, event_id)
);

CREATE INDEX IF NOT EXISTS matrix_utd_events_session
    ON matrix_utd_events (chat_id, session_id);

CREATE TABLE IF NOT EXISTS matrix_widgets (
    chat_id INTEGER NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    state_key TEXT NOT NULL,
    widget_id TEXT NOT NULL,
    widget_type TEXT NOT NULL,
    name TEXT NOT NULL,
    url TEXT NOT NULL,
    creator TEXT NOT NULL DEFAULT '',
    raw_json TEXT NOT NULL DEFAULT '{}',
    PRIMARY KEY (chat_id, state_key)
);
