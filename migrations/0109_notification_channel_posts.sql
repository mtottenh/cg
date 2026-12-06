-- What has been posted to a tournament's Discord channel.
--
-- A channel post used to be sent only when the event also wrote a new in-app
-- notification for somebody, so that row doubled as the "already posted"
-- marker. Events that are for the channel alone (a map going live, a map
-- result, the server reporting the series over) notify nobody in the app and
-- need a marker of their own; so does an event whose teams have no members
-- to notify.

CREATE TABLE notification_channel_posts (
    tournament_id UUID NOT NULL REFERENCES tournaments(id) ON DELETE CASCADE,
    dedupe_key VARCHAR(160) NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (tournament_id, dedupe_key)
);

CREATE INDEX idx_notification_channel_posts_created
    ON notification_channel_posts (created_at);
