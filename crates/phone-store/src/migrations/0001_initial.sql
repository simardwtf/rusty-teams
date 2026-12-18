-- Phone database, schema 0001 (spec 7.5). No secret columns: passwords live in the keyring.
-- Timestamps are UTC, TEXT, fixed format YYYY-MM-DDTHH:MM:SS.mmmZ (sorts as text).

CREATE TABLE phone_accounts (
    id         TEXT PRIMARY KEY,
    provider   TEXT NOT NULL,
    label      TEXT NOT NULL,
    api_user   TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE phone_numbers (
    account_id   TEXT NOT NULL REFERENCES phone_accounts(id) ON DELETE CASCADE,
    e164         TEXT NOT NULL,
    provider_ref TEXT NOT NULL,
    sms_enabled  INTEGER NOT NULL DEFAULT 0 CHECK (sms_enabled IN (0, 1)),
    sip_username TEXT,
    PRIMARY KEY (account_id, e164)
);

CREATE TABLE phone_conversations (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id      TEXT NOT NULL,
    own_e164        TEXT NOT NULL,
    peer_e164       TEXT NOT NULL,
    last_message_at TEXT NOT NULL,
    unread          INTEGER NOT NULL DEFAULT 0 CHECK (unread >= 0),
    UNIQUE (account_id, own_e164, peer_e164)
);

CREATE TABLE phone_messages (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation_id INTEGER NOT NULL REFERENCES phone_conversations(id) ON DELETE CASCADE,
    direction       TEXT NOT NULL CHECK (direction IN ('incoming', 'outgoing')),
    body            TEXT NOT NULL,
    provider_id     TEXT UNIQUE,
    status          TEXT NOT NULL
        CHECK (status IN ('queued', 'sending', 'sent', 'rejected', 'unknown', 'received')),
    reject_reason   TEXT,
    sent_at         TEXT,
    created_at      TEXT NOT NULL
);

CREATE INDEX phone_messages_conversation_created
    ON phone_messages (conversation_id, created_at);
CREATE INDEX phone_messages_status ON phone_messages (status);

CREATE TABLE phone_calls (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id TEXT NOT NULL,
    own_e164   TEXT NOT NULL,
    peer_e164  TEXT NOT NULL,
    direction  TEXT NOT NULL CHECK (direction IN ('incoming', 'outgoing')),
    started_at TEXT NOT NULL,
    duration_s INTEGER,
    result     TEXT CHECK (result IN ('answered', 'missed', 'declined', 'failed'))
);

CREATE INDEX phone_calls_started ON phone_calls (started_at);

CREATE TABLE phone_contacts (
    peer_e164    TEXT PRIMARY KEY,
    display_name TEXT NOT NULL
);

CREATE TABLE phone_settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
