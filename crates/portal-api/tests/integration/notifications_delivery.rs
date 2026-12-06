//! Durable Discord delivery: the outbox and its worker. Rate limits, dead
//! webhooks, restarts, expiry, retry, the kill switch, the test cooldown and
//! webhook encryption at rest.
//!
//! The worker is driven with `drain_deliveries(now)`, so time is the test's.

use crate::common::TestApp;
use crate::notifications::{Seen, discord_stub, hits};
use crate::tournaments::create_tournament_with_matches_and_opponent;
use axum::http::StatusCode;
use chrono::{DateTime, Duration, Utc};
use portal_api::notifications::{DeliveryConfig, Notifier};
use portal_api::state::AppState;
use portal_core::{TournamentId, TournamentMatchId, UserId};
use portal_db::{PgNotificationRepository, SecretBox};
use portal_domain::repositories::NotificationRepository;
use portal_domain::services::NotificationEvent;
use portal_test::prelude::*;
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

struct Fixture {
    app: TestApp,
    state: AppState,
    seen: Seen,
    stub: String,
    tid: String,
    mid: String,
}

async fn fixture(slug: &str, webhook: &str) -> Fixture {
    let (app, state) = TestApp::new_with_agent_dev_auth_and_state().await;
    let (stub, seen) = discord_stub().await;
    state.notifier.redirect_discord_for_tests(&stub);
    let (tid, mid, _r1, _r2, _opponent) =
        create_tournament_with_matches_and_opponent(&app, slug).await;
    connect(&app, &tid, webhook).await;
    Fixture {
        app,
        state,
        seen,
        stub,
        tid,
        mid,
    }
}

async fn connect(app: &TestApp, tid: &str, webhook: &str) {
    app.put_json(
        &settings_url(tid),
        &json!({
            "discord_enabled": true,
            "discord_webhook_url": format!("https://discord.com/api/webhooks/{webhook}"),
        }),
    )
    .await
    .assert_status(StatusCode::OK);
}

fn settings_url(tid: &str) -> String {
    format!("/v1/admin/tournaments/{tid}/notification-settings")
}

/// Queue one channel post: an organiser set the match time (`hours` from
/// now; each distinct time is a distinct post).
async fn queue_post(f: &Fixture, hours: i64) {
    f.state
        .notifier
        .emit(NotificationEvent::MatchTimeSet {
            match_id: f.mid.parse::<TournamentMatchId>().unwrap(),
            scheduled_at: Utc::now() + Duration::hours(hours),
        })
        .await;
}

async fn health(f: &Fixture) -> Value {
    let r = f.app.get_auth(&settings_url(&f.tid)).await;
    r.assert_status(StatusCode::OK);
    r.json::<Value>()["data"].clone()
}

async fn deliveries(f: &Fixture) -> Value {
    let r = f
        .app
        .get_auth(&format!(
            "/v1/admin/tournaments/{}/notification-deliveries",
            f.tid
        ))
        .await;
    r.assert_status(StatusCode::OK);
    r.json::<Value>()["data"]["items"].clone()
}

async fn next_attempt_at(f: &Fixture) -> DateTime<Utc> {
    sqlx::query_scalar::<_, DateTime<Utc>>(
        "SELECT next_attempt_at FROM notification_deliveries
         WHERE target_id = $1 AND status = 'pending' ORDER BY created_at LIMIT 1",
    )
    .bind(Uuid::parse_str(&f.tid).unwrap())
    .fetch_one(f.app.pool())
    .await
    .unwrap()
}

/// A 429 holds the channel for Discord's `retry_after`; it is not counted
/// as a failed attempt, and the post goes once the wait is over.
#[tokio::test]
async fn a_429_is_waited_out() {
    let f = fixture("dlv-429", "6/ratelimited-token").await;
    let path = "6/ratelimited-token";
    queue_post(&f, 30).await;
    let now = Utc::now();
    let first = f.state.notifier.drain_deliveries(now).await;
    assert_eq!((first.sent, first.retried), (0, 1), "{first:?}");
    assert_eq!(hits(&f.seen, path), 1);
    let due = next_attempt_at(&f).await;
    // Postgres keeps microseconds; `now` has nanoseconds.
    assert!(
        due >= now + Duration::seconds(30) - Duration::milliseconds(1),
        "{due} vs {now}"
    );
    assert!(due <= now + Duration::seconds(31), "{due} vs {now}");

    f.state
        .notifier
        .drain_deliveries(now + Duration::seconds(10))
        .await;
    assert_eq!(hits(&f.seen, path), 1, "sent inside retry_after");
    let done = f
        .state
        .notifier
        .drain_deliveries(now + Duration::seconds(31))
        .await;
    assert_eq!(done.sent, 1, "{done:?}");
    assert_eq!(hits(&f.seen, path), 2);
    let items = deliveries(&f).await;
    assert_eq!(items[0]["status"], "sent");
    assert_eq!(
        items[0]["attempts"], 0,
        "a rate-limit wait is not a failure"
    );
}

/// An exhausted `X-RateLimit-*` bucket holds the next post back without
/// sending it (no 429 eaten), in order, until the bucket resets.
#[tokio::test]
async fn an_empty_bucket_defers_the_next_post_without_sending() {
    let f = fixture("dlv-bucket", "7/bucket-token").await;
    let path = "7/bucket-token";
    queue_post(&f, 30).await;
    queue_post(&f, 31).await;
    let now = Utc::now();
    let first = f.state.notifier.drain_deliveries(now).await;
    assert_eq!(first.sent, 1, "{first:?}");
    assert_eq!(first.retried, 1, "second deferred: {first:?}");
    assert_eq!(hits(&f.seen, path), 1, "the deferred post was not sent");
    let due = next_attempt_at(&f).await;
    assert!(
        due >= now + Duration::seconds(20) - Duration::milliseconds(1),
        "{due}"
    );

    let second = f
        .state
        .notifier
        .drain_deliveries(now + Duration::seconds(21))
        .await;
    assert_eq!(second.sent, 1, "{second:?}");
    assert_eq!(hits(&f.seen, path), 2);
    let items = deliveries(&f).await;
    assert_eq!(
        items[0]["attempts"], 0,
        "a deferral is not a failed attempt"
    );
}

/// A deleted webhook (404) is marked broken after one attempt: nothing more
/// is sent to it, the admin card says so, and the URL appears nowhere.
/// Saving a new URL lets the waiting posts go.
#[tokio::test]
async fn a_deleted_webhook_is_marked_broken_and_left_alone() {
    let f = fixture("dlv-404", "8/missing-secret-token").await;
    let path = "8/missing-secret-token";
    queue_post(&f, 30).await;
    queue_post(&f, 31).await;
    let now = Utc::now();
    let pass = f.state.notifier.drain_deliveries(now).await;
    assert_eq!((pass.failed, pass.webhooks_broken), (1, 1), "{pass:?}");
    assert_eq!(hits(&f.seen, path), 1);
    for later in [1, 10, 60] {
        f.state
            .notifier
            .drain_deliveries(now + Duration::minutes(later))
            .await;
    }
    assert_eq!(hits(&f.seen, path), 1, "kept sending to a dead webhook");

    let settings = health(&f).await;
    let delivery = &settings["delivery"];
    assert_eq!(delivery["state"], "broken", "{settings}");
    assert_eq!(delivery["webhook_broken"], true);
    assert_eq!(delivery["broken_reason"], "webhook_deleted");
    assert_eq!(delivery["pending_count"], 1, "the second post waits");
    let items = deliveries(&f).await;
    assert_eq!(items[1]["status"], "failed", "{items}");
    assert!(
        items[1]["last_error"].as_str().unwrap().contains("404"),
        "{items}"
    );
    for body in [settings.to_string(), items.to_string()] {
        assert!(!body.contains("missing-secret-token"), "{body}");
        assert!(!body.contains("discord.com/api"), "{body}");
    }
    let stored: Vec<Option<String>> =
        sqlx::query_scalar("SELECT last_error FROM notification_deliveries")
            .fetch_all(f.app.pool())
            .await
            .unwrap();
    assert!(
        stored.iter().flatten().all(|e| !e.contains("secret-token")),
        "{stored:?}"
    );

    // The organiser pastes a new webhook: the broken mark goes, and the
    // waiting post is delivered there.
    connect(&f.app, &f.tid, "9/good-token").await;
    let fixed = f.state.notifier.drain_deliveries(Utc::now()).await;
    assert_eq!(fixed.sent, 1, "{fixed:?}");
    assert_eq!(hits(&f.seen, "9/good-token"), 1);
    assert_eq!(health(&f).await["delivery"]["state"], "healthy");
}

/// A revoked webhook (401) is treated the same way.
#[tokio::test]
async fn a_revoked_webhook_is_marked_broken() {
    let f = fixture("dlv-401", "10/revoked-token").await;
    queue_post(&f, 30).await;
    f.state.notifier.drain_deliveries(Utc::now()).await;
    let delivery = health(&f).await["delivery"].clone();
    assert_eq!(
        delivery["broken_reason"], "webhook_unauthorized",
        "{delivery}"
    );
    assert_eq!(delivery["state"], "broken");
}

/// Posts queued before a restart are sent by the next process; one left
/// mid-send by a process that died is released and sent.
#[tokio::test]
async fn queued_posts_survive_a_restart() {
    let f = fixture("dlv-restart", "11/good-token").await;
    queue_post(&f, 30).await;
    queue_post(&f, 31).await;
    // The first was being sent when the process died.
    sqlx::query(
        "UPDATE notification_deliveries SET status = 'sending', claimed_at = NOW() - INTERVAL '10 minutes'
         WHERE id = (SELECT id FROM notification_deliveries WHERE status = 'pending'
                     ORDER BY created_at LIMIT 1)",
    )
    .execute(f.app.pool())
    .await
    .unwrap();

    // A new process: a fresh notifier over the same database.
    let restarted = Notifier::new(
        Arc::new(PgNotificationRepository::new(f.app.pool().clone())),
        None,
        DeliveryConfig { enabled: true },
    );
    restarted.redirect_discord_for_tests(&f.stub);
    let pass = restarted.drain_deliveries(Utc::now()).await;
    assert_eq!((pass.released, pass.sent), (1, 2), "{pass:?}");
    assert_eq!(hits(&f.seen, "11/good-token"), 2);
}

/// A post not sent before its kind's time-to-live is dropped, not sent
/// late; an organiser can still send it with retry.
#[tokio::test]
async fn expired_posts_are_not_sent_until_retried() {
    let f = fixture("dlv-expire", "12/good-token").await;
    let path = "12/good-token";
    queue_post(&f, 30).await;
    let pass = f
        .state
        .notifier
        .drain_deliveries(Utc::now() + Duration::hours(25))
        .await;
    assert_eq!((pass.expired, pass.sent), (1, 0), "{pass:?}");
    assert_eq!(hits(&f.seen, path), 0);
    let items = deliveries(&f).await;
    assert_eq!(items[0]["status"], "expired", "{items}");
    assert_eq!(items[0]["retryable"], true);
    let id = items[0]["id"].as_str().unwrap().to_string();

    let retry_url = format!(
        "/v1/admin/tournaments/{}/notification-deliveries/{id}/retry",
        f.tid
    );
    let retried = f.app.post_auth(&retry_url).await;
    retried.assert_status(StatusCode::OK);
    assert_eq!(retried.json::<Value>()["data"]["status"], "pending");
    // Only finished deliveries can be retried.
    f.app
        .post_auth(&retry_url)
        .await
        .assert_status(StatusCode::CONFLICT);
    f.app
        .post_auth(&format!(
            "/v1/admin/tournaments/{}/notification-deliveries/{}/retry",
            f.tid,
            Uuid::now_v7()
        ))
        .await
        .assert_status(StatusCode::NOT_FOUND);

    f.state.notifier.drain_deliveries(Utc::now()).await;
    assert_eq!(hits(&f.seen, path), 1);
}

/// Posts queued while posting is on but sent after it was switched off are
/// skipped; the server-wide kill switch sends nothing at all.
#[tokio::test]
async fn switched_off_channels_and_the_kill_switch_send_nothing() {
    let f = fixture("dlv-off", "13/good-token").await;
    let path = "13/good-token";
    queue_post(&f, 30).await;

    let paused = Notifier::new(
        Arc::new(PgNotificationRepository::new(f.app.pool().clone())),
        None,
        DeliveryConfig { enabled: false },
    );
    paused.redirect_discord_for_tests(&f.stub);
    let pass = paused.drain_deliveries(Utc::now()).await;
    assert!(pass.paused, "{pass:?}");
    assert_eq!(hits(&f.seen, path), 0);

    f.app
        .put_json(&settings_url(&f.tid), &json!({ "discord_enabled": false }))
        .await
        .assert_status(StatusCode::OK);
    let pass = f.state.notifier.drain_deliveries(Utc::now()).await;
    assert_eq!(pass.skipped, 1, "{pass:?}");
    assert_eq!(hits(&f.seen, path), 0);
    // And nothing is queued while it is off.
    queue_post(&f, 32).await;
    assert_eq!(health(&f).await["delivery"]["pending_count"], 0);
    assert_eq!(health(&f).await["delivery"]["state"], "off");
}

/// The test button can be pressed once per 30 s per tournament (a new URL
/// resets that).
#[tokio::test]
async fn the_test_message_has_a_cooldown() {
    let f = fixture("dlv-cooldown", "14/good-token").await;
    let test = format!("{}/test", settings_url(&f.tid));
    let ok = f.app.post_auth(&test).await;
    ok.assert_status(StatusCode::OK);
    assert_eq!(ok.json::<Value>()["data"]["delivered"], true);
    let again = f.app.post_auth(&test).await;
    again.assert_status(StatusCode::TOO_MANY_REQUESTS);
    let wait: u64 = again.header("retry-after").unwrap().parse().unwrap();
    assert!((1..=30).contains(&wait), "{wait}");
    assert_eq!(hits(&f.seen, "14/good-token"), 1);
    assert_eq!(health(&f).await["delivery"]["state"], "healthy");

    connect(&f.app, &f.tid, "15/other-token").await;
    f.app.post_auth(&test).await.assert_status(StatusCode::OK);
    assert_eq!(hits(&f.seen, "15/other-token"), 1);
}

/// Only the tournament's organisers see or retry its deliveries.
#[tokio::test]
async fn deliveries_need_the_settings_permission() {
    let f = fixture("dlv-perm", "16/good-token").await;
    let user = UserBuilder::new()
        .username(format!(
            "dlv_out_{}",
            &Uuid::new_v4().simple().to_string()[..8]
        ))
        .build_persisted(f.app.pool())
        .await;
    let token = create_test_token(user.id, user.id, &user.username, TEST_JWT_SECRET);
    let list = format!("/v1/admin/tournaments/{}/notification-deliveries", f.tid);
    f.app
        .get_with_token(&list, &token)
        .await
        .assert_status(StatusCode::FORBIDDEN);
    f.app
        .post_with_token(&format!("{list}/{}/retry", Uuid::now_v7()), &token)
        .await
        .assert_status(StatusCode::FORBIDDEN);
    f.app
        .get_auth(&format!("{list}?status=bogus"))
        .await
        .assert_status(StatusCode::BAD_REQUEST);
}

/// With `PORTAL_SECRETS_KEY` the URL is stored encrypted (bound to its
/// row); plaintext rows are encrypted by the startup backfill; without the
/// key an encrypted URL reads as unreadable, never as garbage.
#[tokio::test]
async fn webhook_urls_are_encrypted_at_rest() {
    let app = TestApp::new().await;
    let pool = app.pool().clone();
    let (tid, _mid, _r1, _r2, _opponent) =
        create_tournament_with_matches_and_opponent(&app, "dlv-crypto").await;
    let tid: TournamentId = tid.parse().unwrap();
    let admin: UserId = UserId::from_uuid(
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM users LIMIT 1")
            .fetch_one(&pool)
            .await
            .unwrap(),
    );
    let secrets = Some(Arc::new(SecretBox::from_base64(KEY).unwrap()));
    let plain = PgNotificationRepository::new(pool.clone());
    let keyed = PgNotificationRepository::new(pool.clone()).with_secrets(secrets);
    let url = "https://discord.com/api/webhooks/17/plaintext-token";

    // Saved before the key existed: plaintext.
    plain
        .upsert_settings(tid, true, Some(Some(url.to_string())), admin)
        .await
        .unwrap();
    let raw = || async {
        sqlx::query_as::<_, (Option<String>, Option<Vec<u8>>)>(
            "SELECT discord_webhook_url, discord_webhook_url_enc
             FROM tournament_notification_settings WHERE tournament_id = $1",
        )
        .bind(tid.as_uuid())
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    assert_eq!(raw().await.0.as_deref(), Some(url));

    // The startup backfill encrypts it and drops the plaintext.
    assert_eq!(keyed.encrypt_stored_webhooks().await.unwrap(), 1);
    let (text, sealed) = raw().await;
    assert_eq!(text, None);
    let sealed = sealed.unwrap();
    assert!(!String::from_utf8_lossy(&sealed).contains("plaintext-token"));
    let read = keyed.get_settings(tid).await.unwrap().unwrap();
    assert_eq!(read.discord_webhook_url.as_deref(), Some(url));
    assert!(!read.webhook_unreadable);
    assert_eq!(
        keyed.encrypt_stored_webhooks().await.unwrap(),
        0,
        "idempotent"
    );

    // New saves are encrypted straight away.
    let url2 = "https://discord.com/api/webhooks/18/second-token";
    keyed
        .upsert_settings(tid, true, Some(Some(url2.to_string())), admin)
        .await
        .unwrap();
    assert_eq!(raw().await.0, None);
    assert_eq!(
        keyed
            .get_settings(tid)
            .await
            .unwrap()
            .unwrap()
            .discord_webhook_url
            .as_deref(),
        Some(url2)
    );

    // Without the key (or with another one) it is unreadable, and the
    // API says so instead of sending to garbage.
    let unreadable = plain.get_settings(tid).await.unwrap().unwrap();
    assert_eq!(unreadable.discord_webhook_url, None);
    assert!(unreadable.webhook_unreadable);
    let body = app
        .get_auth(&format!(
            "/v1/admin/tournaments/{tid}/notification-settings"
        ))
        .await
        .json::<Value>()["data"]
        .clone();
    assert_eq!(body["discord_webhook_configured"], true, "{body}");
    assert_eq!(body["delivery"]["state"], "unreadable", "{body}");
}
