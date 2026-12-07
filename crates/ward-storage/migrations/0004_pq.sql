-- Ward Post-Quantum (PQXDH + SPQR, urn:ward:pq:0) storage, per account.
-- Keeps existing OMEMO and OpenPGP tables untouched.

CREATE TABLE IF NOT EXISTS pq_store (
    account_id  INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    key         TEXT NOT NULL,
    value       TEXT NOT NULL,
    PRIMARY KEY (account_id, key)
);

CREATE TABLE IF NOT EXISTS pq_devices (
    account_id    INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    jid           TEXT NOT NULL,
    device_id     INTEGER NOT NULL,
    label         TEXT NOT NULL DEFAULT '',
    trust         TEXT NOT NULL DEFAULT 'undecided',   -- verified | trusted | blind | undecided | distrusted
    fingerprint   TEXT NOT NULL DEFAULT '',
    active        INTEGER NOT NULL DEFAULT 1,
    first_seen    INTEGER NOT NULL,
    last_message  INTEGER,
    verified_at   INTEGER,
    PRIMARY KEY (account_id, jid, device_id)
);

CREATE INDEX IF NOT EXISTS pq_devices_jid ON pq_devices (account_id, jid);
