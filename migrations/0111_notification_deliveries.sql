-- Durable delivery of notifications to outside channels (Discord).
--
-- Posts used to be sent from a fire-and-forget task (later an in-memory
-- queue), so a restart or deploy lost whatever was waiting, and a failed send
-- was gone. Now an event writes a row here and the delivery worker sends it:
-- at least once, in order per target, with retries, backoff and Discord's
-- rate limits respected.
--
-- The unique key is the idempotency key: an event that fires again (the
-- lifecycle pass re-checks every tick) queues nothing new. Discord webhooks
-- have no idempotency key of their own, so a crash between Discord taking a
-- post and the row being marked sent can repeat that one post.

CREATE TABLE notification_deliveries (
    id UUID PRIMARY KEY,                          -- UUID v7, ordered
    target_kind VARCHAR(24) NOT NULL
        CHECK (target_kind IN ('tournament_channel', 'staff_channel', 'team_channel', 'dm')),
    -- tournament / site / team-season / user, by target_kind
    target_id UUID NOT NULL,
    kind VARCHAR(48) NOT NULL,                    -- NotificationKind wire name
    payload JSONB NOT NULL,                       -- structured; rendered at send time
    dedupe_key VARCHAR(160) NOT NULL,
    status VARCHAR(16) NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'sending', 'sent', 'failed', 'expired', 'skipped')),
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    -- A post this late is noise ("check-in is open" two hours on).
    expires_at TIMESTAMPTZ NOT NULL,
    claimed_at TIMESTAMPTZ,
    sent_at TIMESTAMPTZ,
    last_error VARCHAR(256),                      -- status/reason only, never URLs
    discord_message_id BIGINT,                    -- for later edits
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (target_kind, target_id, dedupe_key)
);

-- The worker's scan: the oldest pending row of each target.
CREATE INDEX idx_notification_deliveries_pending
    ON notification_deliveries (target_kind, target_id, created_at, id)
    WHERE status IN ('pending', 'sending');

-- Admin listing, newest first.
CREATE INDEX idx_notification_deliveries_target_recent
    ON notification_deliveries (target_kind, target_id, created_at DESC);

-- Retention sweep.
CREATE INDEX idx_notification_deliveries_created
    ON notification_deliveries (created_at);

ALTER TABLE tournament_notification_settings
    -- AES-256-GCM (version || nonce || ciphertext || tag) under
    -- PORTAL_SECRETS_KEY. The application encrypts any plaintext URL at
    -- startup and clears discord_webhook_url; without the key (development)
    -- the URL stays in discord_webhook_url.
    ADD COLUMN discord_webhook_url_enc BYTEA,
    -- Discord answered 401/403/404: the webhook was deleted or its token
    -- revoked. Nothing is sent to it until an organiser saves a new URL.
    ADD COLUMN webhook_broken_at TIMESTAMPTZ,
    ADD COLUMN webhook_broken_reason VARCHAR(64),
    ADD COLUMN last_delivered_at TIMESTAMPTZ,
    ADD COLUMN last_failed_at TIMESTAMPTZ,
    ADD COLUMN last_error VARCHAR(256);

-- What the channels were already sent, so nothing is posted twice across the
-- deploy. The outbox's unique key takes over from this table.
INSERT INTO notification_deliveries
    (id, target_kind, target_id, kind, payload, dedupe_key, status, attempts,
     next_attempt_at, expires_at, sent_at, created_at)
SELECT gen_random_uuid(), 'tournament_channel', p.tournament_id, 'legacy', '{}'::jsonb,
       p.dedupe_key, 'sent', 1, p.created_at, p.created_at, p.created_at, p.created_at
FROM notification_channel_posts p
ON CONFLICT DO NOTHING;

DROP TABLE notification_channel_posts;
