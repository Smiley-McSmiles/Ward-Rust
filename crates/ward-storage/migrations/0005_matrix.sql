-- Ward Matrix protocol & E2EE storage, per account.
-- Keeps all existing XMPP tables and data untouched.

ALTER TABLE accounts ADD COLUMN protocol TEXT NOT NULL DEFAULT 'xmpp';
ALTER TABLE accounts ADD COLUMN homeserver_url TEXT NOT NULL DEFAULT '';
ALTER TABLE accounts ADD COLUMN matrix_device_id TEXT NOT NULL DEFAULT '';
ALTER TABLE accounts ADD COLUMN sync_token TEXT NOT NULL DEFAULT '';
ALTER TABLE accounts ADD COLUMN sliding_sync_pos TEXT NOT NULL DEFAULT '';

CREATE TABLE IF NOT EXISTS matrix_rooms (
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    room_id TEXT NOT NULL,
    canonical_alias TEXT NOT NULL DEFAULT '',
    room_version TEXT NOT NULL DEFAULT '',
    room_type TEXT NOT NULL DEFAULT '',           -- '' | 'm.space'
    is_direct INTEGER NOT NULL DEFAULT 0,
    prev_batch TEXT NOT NULL DEFAULT '',
    encrypted INTEGER NOT NULL DEFAULT 0,
    encryption_algo TEXT NOT NULL DEFAULT '',
    rotation_ms INTEGER NOT NULL DEFAULT 604800000,
    rotation_msgs INTEGER NOT NULL DEFAULT 100,
    join_rule TEXT NOT NULL DEFAULT 'invite',
    history_visibility TEXT NOT NULL DEFAULT 'shared',
    power_levels_json TEXT NOT NULL DEFAULT '{}',
    tombstone_room_id TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (account_id, room_id)
);

CREATE TABLE IF NOT EXISTS matrix_space_children (
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    space_id TEXT NOT NULL,
    child_room_id TEXT NOT NULL,
    order_key TEXT NOT NULL DEFAULT '',
    suggested INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (account_id, space_id, child_room_id)
);

-- Matrix E2EE persistent crypto store
CREATE TABLE IF NOT EXISTS matrix_crypto_account (
    account_id INTEGER PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
    device_id TEXT NOT NULL,
    olm_account_pickle TEXT NOT NULL,            -- vodozemac Account encrypted pickle
    cross_signing_json TEXT NOT NULL DEFAULT '{}', -- MSK/SSK/USK public & encrypted private keys
    backup_version TEXT NOT NULL DEFAULT '',
    backup_key_b64 TEXT NOT NULL DEFAULT '',
    ssss_default_key_id TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS matrix_devices (
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL,
    device_id TEXT NOT NULL,
    display_name TEXT NOT NULL DEFAULT '',
    curve25519_key TEXT NOT NULL DEFAULT '',
    ed25519_key TEXT NOT NULL DEFAULT '',
    trust TEXT NOT NULL DEFAULT 'unverified',    -- unverified | verified | cross_signed | blacklisted
    algorithms_json TEXT NOT NULL DEFAULT '[]',
    signatures_json TEXT NOT NULL DEFAULT '{}',
    deleted INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (account_id, user_id, device_id)
);

CREATE INDEX IF NOT EXISTS matrix_devices_user ON matrix_devices (account_id, user_id);

CREATE TABLE IF NOT EXISTS matrix_olm_sessions (
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    sender_key TEXT NOT NULL,
    session_id TEXT NOT NULL,
    pickle TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    last_used INTEGER NOT NULL,
    PRIMARY KEY (account_id, sender_key, session_id)
);

CREATE TABLE IF NOT EXISTS matrix_megolm_inbound (
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    room_id TEXT NOT NULL,
    sender_key TEXT NOT NULL,
    session_id TEXT NOT NULL,
    pickle TEXT NOT NULL,
    forwarding_chain_json TEXT NOT NULL DEFAULT '[]',
    backed_up INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (account_id, room_id, sender_key, session_id)
);

CREATE TABLE IF NOT EXISTS matrix_megolm_outbound (
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    room_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    pickle TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    message_count INTEGER NOT NULL DEFAULT 0,
    shared_devices_json TEXT NOT NULL DEFAULT '{}',
    PRIMARY KEY (account_id, room_id)
);

CREATE TABLE IF NOT EXISTS matrix_account_data (
    account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    room_id TEXT NOT NULL DEFAULT '',            -- '' for global account data
    event_type TEXT NOT NULL,
    content_json TEXT NOT NULL,
    PRIMARY KEY (account_id, room_id, event_type)
);

-- Thread parent linking on messages
ALTER TABLE messages ADD COLUMN thread_root_id TEXT NOT NULL DEFAULT '';
CREATE INDEX IF NOT EXISTS messages_thread_root ON messages (chat_id, thread_root_id);
