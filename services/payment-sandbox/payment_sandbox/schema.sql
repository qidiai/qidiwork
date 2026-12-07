-- QIDI payment sandbox schema.
-- Conventions: money is integer cents, credits are integers, timestamps are
-- integer epoch seconds (UTC). All credit mutations happen inside
-- BEGIN IMMEDIATE transactions (see db.Database.transaction).

CREATE TABLE IF NOT EXISTS wallets (
    user_id         TEXT PRIMARY KEY,
    usage_credits   INTEGER NOT NULL DEFAULT 0 CHECK (usage_credits >= 0),
    project_credits INTEGER NOT NULL DEFAULT 0 CHECK (project_credits >= 0),
    version         INTEGER NOT NULL DEFAULT 0,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS recharge_orders (
    id               TEXT PRIMARY KEY,
    user_id          TEXT NOT NULL,
    package_id       TEXT NOT NULL,
    amount_cents     INTEGER NOT NULL CHECK (amount_cents > 0),
    currency         TEXT NOT NULL,
    usage_credits    INTEGER NOT NULL CHECK (usage_credits >= 0),
    project_credits  INTEGER NOT NULL CHECK (project_credits >= 0),
    plan             TEXT,
    plan_days        INTEGER,
    provider         TEXT NOT NULL,
    provider_order_id TEXT,
    checkout_payload TEXT,
    idempotency_key  TEXT,
    status           TEXT NOT NULL CHECK (
        status IN ('created', 'pending', 'paid', 'failed', 'cancelled', 'expired')
    ),
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL,
    expires_at       INTEGER NOT NULL,
    paid_at          INTEGER
);

CREATE UNIQUE INDEX IF NOT EXISTS ux_orders_idempotency
    ON recharge_orders (user_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS ix_orders_user_created
    ON recharge_orders (user_id, created_at DESC);
CREATE INDEX IF NOT EXISTS ix_orders_status_expiry
    ON recharge_orders (status, expires_at);

CREATE TABLE IF NOT EXISTS payment_events (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    provider      TEXT NOT NULL,
    event_id      TEXT NOT NULL,
    order_id      TEXT,
    status        TEXT,
    amount_cents  INTEGER,
    currency      TEXT,
    signature_ok  INTEGER NOT NULL DEFAULT 0,
    processed     INTEGER NOT NULL DEFAULT 0,
    outcome       TEXT,
    raw_payload   TEXT NOT NULL,
    created_at    INTEGER NOT NULL,
    UNIQUE (provider, event_id)
);

CREATE TABLE IF NOT EXISTS credit_transactions (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id         TEXT NOT NULL,
    order_id        TEXT,
    reservation_id  TEXT,
    kind            TEXT NOT NULL CHECK (
        kind IN ('recharge', 'reservation_debit', 'reservation_release')
    ),
    usage_delta     INTEGER NOT NULL DEFAULT 0,
    project_delta   INTEGER NOT NULL DEFAULT 0,
    balance_usage   INTEGER NOT NULL,
    balance_project INTEGER NOT NULL,
    created_at      INTEGER NOT NULL
);

-- One recharge ledger row per order, and one debit/release row per
-- reservation: the unique indexes are the last line of defence against
-- double crediting under concurrent callbacks.
CREATE UNIQUE INDEX IF NOT EXISTS ux_tx_order
    ON credit_transactions (order_id)
    WHERE order_id IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS ux_tx_reservation
    ON credit_transactions (reservation_id, kind)
    WHERE reservation_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS project_credit_reservations (
    id          TEXT PRIMARY KEY,
    user_id     TEXT NOT NULL,
    request_key TEXT NOT NULL,
    status      TEXT NOT NULL CHECK (status IN ('reserved', 'confirmed', 'released')),
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    UNIQUE (user_id, request_key)
);

CREATE TABLE IF NOT EXISTS auth_tickets (
    ticket_hash TEXT PRIMARY KEY,
    user_id     TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    expires_at  INTEGER NOT NULL,
    used_at     INTEGER
);

CREATE TABLE IF NOT EXISTS sessions (
    id          TEXT PRIMARY KEY,
    user_id     TEXT NOT NULL,
    csrf_token  TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    expires_at  INTEGER NOT NULL,
    revoked_at  INTEGER
);