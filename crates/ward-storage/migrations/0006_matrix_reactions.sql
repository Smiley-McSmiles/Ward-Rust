-- Store Matrix m.reaction event IDs so reactions can be retracted via m.room.redaction
-- and inbound redactions can remove the corresponding reaction cleanly.

CREATE TABLE IF NOT EXISTS matrix_reaction_events (
    chat_id INTEGER NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    reaction_event_id TEXT NOT NULL,
    sender TEXT NOT NULL,
    emoji TEXT NOT NULL,
    timestamp INTEGER NOT NULL,
    PRIMARY KEY (chat_id, reaction_event_id)
);

CREATE INDEX IF NOT EXISTS matrix_reaction_events_lookup
    ON matrix_reaction_events (message_id, sender, emoji);
