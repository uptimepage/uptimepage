//! Creating a monitor and changing its settings write an `org_audit_log` row in
//! the same transaction, naming who did it and which settings changed. A save
//! that changes nothing writes no row, and no row carries a setting's value.

use crate::common;

use std::time::Duration;

use uptimepage::domain::{
    ChannelConfig, CheckSpec, ExpectedStatus, NewEscalationPolicy, NewNotificationChannel,
    NewTarget, OrgId, PlacedTarget, SlackConfig, TargetUpdate, UserId, WriteCaps, WriteSource,
};
use uptimepage::storage::traits::ChannelEdit;
use uptimepage::storage::{
    EscalationPolicyStore, NotificationChannelStore, PgEscalationPolicyStore,
    PgNotificationChannelStore, PostgresTargetStore, TargetStore, create_org_with_owner,
};
use url::Url;
use uuid::Uuid;

use crate::common::MIGRATOR;

const SECRET: &str = "tok-do-not-log";

fn http_check(path: &str, bearer: Option<&str>) -> CheckSpec {
    let mut check = common::default_http_check(
        Url::parse(&format!("https://example.test/{path}")).unwrap(),
        ExpectedStatus::Exact(200),
    );
    check.bearer_token = bearer.map(str::to_string);
    CheckSpec::Http(check)
}

fn http_target(name: &str) -> NewTarget {
    NewTarget {
        name: name.into(),
        check: http_check("healthz", Some(SECRET)),
        interval: Duration::from_secs(60),
        enabled: true,
        tags: vec![],
        alerts: Default::default(),
        region_policy: Default::default(),
        alert_confirmations: 2,
        notify_recovery: true,
        renotify_interval_secs: 3600,
        recovery_period_secs: None,
        group_name: None,
        group_id: None,
        owner_user_id: None,
        regions: None,
    }
}

async fn channel(pool: &sqlx::PgPool, org: OrgId, name: &str) -> Uuid {
    let new = NewNotificationChannel {
        name: name.into(),
        config: ChannelConfig::Slack(SlackConfig {
            webhook_url: format!("https://hooks.slack.com/services/T/B/{name}"),
            mention: None,
        }),
        enabled: true,
        auto_bind_tags: Vec::new(),
        acknowledge_button: true,
        resolve_button: false,
    };
    PgNotificationChannelStore::new(pool.clone(), None)
        .create(org, new, WriteSource::Ui, i64::MAX, None)
        .await
        .unwrap()
        .id
}

async fn rows(
    pool: &sqlx::PgPool,
    org: OrgId,
    action: &str,
) -> Vec<(Option<Uuid>, serde_json::Value)> {
    sqlx::query_as(
        "SELECT actor_id, metadata FROM org_audit_log \
         WHERE org_id = $1 AND action = $2 ORDER BY occurred_at, id",
    )
    .bind(org.0)
    .bind(action)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn last(pool: &sqlx::PgPool, org: OrgId, action: &str) -> serde_json::Value {
    rows(pool, org, action).await.pop().expect(action).1
}

fn named(metadata: &serde_json::Value) -> Vec<String> {
    let mut names: Vec<String> = metadata["targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    names
}

struct Fixture {
    db: String,
    pool: sqlx::PgPool,
    org: OrgId,
    user: UserId,
    store: PostgresTargetStore,
}

async fn fixture(prefix: &str) -> Option<Fixture> {
    let (db, name) = common::fresh_test_db(prefix).await?;
    let pool = common::open_test_pool(&db).await;
    MIGRATOR.run(&pool).await.unwrap();
    let user = common::make_user(&pool, prefix).await;
    let org = create_org_with_owner(&pool, user, &common::unique_slug("audit"), "Co")
        .await
        .unwrap()
        .unwrap();
    let store = PostgresTargetStore::from_pool(pool.clone(), Some(common::test_cipher()));
    Some(Fixture {
        db: name,
        pool,
        org: org.id,
        user,
        store,
    })
}

impl Fixture {
    async fn seed(&self, name: &str) -> Uuid {
        self.store
            .create(
                self.org,
                http_target(name),
                WriteSource::Ui,
                Some(self.user),
                WriteCaps::UNLIMITED,
            )
            .await
            .unwrap()
            .id
    }

    async fn update(&self, id: Uuid, update: TargetUpdate) {
        self.store
            .update(
                self.org,
                id,
                update,
                Some(WriteSource::Api),
                Some(self.user),
                WriteCaps::UNLIMITED,
            )
            .await
            .unwrap()
            .unwrap();
    }

    async fn count(&self, action: &str) -> usize {
        rows(&self.pool, self.org, action).await.len()
    }

    async fn no_secret_logged(&self) {
        let leaked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM org_audit_log WHERE org_id = $1 AND metadata::text LIKE $2",
        )
        .bind(self.org.0)
        .bind(format!("%{SECRET}%"))
        .fetch_one(&self.pool)
        .await
        .unwrap();
        assert_eq!(leaked, 0, "a credential reached the audit log");
    }
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn create_and_bulk_create_write_audit_rows() {
    let Some(f) = fixture("tgt_create_audit").await else {
        return;
    };
    let id = f.seed("api-edge").await;

    let created = rows(&f.pool, f.org, "target.created").await;
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].0, Some(f.user.0), "actor recorded");
    assert_eq!(created[0].1["target_id"], serde_json::json!(id));
    assert_eq!(created[0].1["name"], "api-edge");
    assert_eq!(created[0].1["kind"], "http");

    let placed = |name: &str| PlacedTarget {
        target: http_target(name),
        regions: Vec::new(),
        escalation_policy_id: None,
    };
    f.store
        .bulk_create(
            f.org,
            vec![placed("bulk-a"), placed("bulk-b")],
            WriteSource::Api,
            Some(f.user),
            WriteCaps::UNLIMITED,
        )
        .await
        .unwrap();
    let bulk = last(&f.pool, f.org, "target.bulk_created").await;
    assert_eq!(bulk["count"], serde_json::json!(2));
    assert_eq!(named(&bulk), ["bulk-a", "bulk-b"]);
    f.no_secret_logged().await;

    common::drop_test_db(&f.db).await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn an_edit_names_only_the_settings_it_changed() {
    let Some(f) = fixture("tgt_update_audit").await else {
        return;
    };
    let id = f.seed("checkout").await;

    f.update(
        id,
        TargetUpdate {
            name: Some("checkout-v2".into()),
            interval: Some(Duration::from_secs(120)),
            ..Default::default()
        },
    )
    .await;
    let updated = rows(&f.pool, f.org, "target.updated").await;
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].0, Some(f.user.0));
    assert_eq!(updated[0].1["target_id"], serde_json::json!(id));
    assert_eq!(updated[0].1["name"], "checkout-v2");
    assert_eq!(
        updated[0].1["changed"],
        serde_json::json!(["name", "interval"])
    );

    // A full re-send of what is stored, as a Terraform apply does, re-seals
    // the credential under a fresh nonce but changes nothing.
    f.update(
        id,
        TargetUpdate {
            name: Some("checkout-v2".into()),
            check: Some(http_check("healthz", Some(SECRET))),
            interval: Some(Duration::from_secs(120)),
            tags: Some(vec![]),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        f.count("target.updated").await,
        1,
        "a no-op save adds no row"
    );

    f.update(
        id,
        TargetUpdate {
            check: Some(http_check("healthz", Some("rotated-token"))),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        last(&f.pool, f.org, "target.updated").await["changed"],
        serde_json::json!(["check"])
    );

    let slack = channel(&f.pool, f.org, "slack").await;
    let alerts = serde_json::from_value(serde_json::json!([{ "channel_id": slack }])).unwrap();
    f.update(
        id,
        TargetUpdate {
            alerts: Some(alerts),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        last(&f.pool, f.org, "target.updated").await["changed"],
        serde_json::json!(["alerts"])
    );

    // A pause is its own row, not a settings change.
    f.update(
        id,
        TargetUpdate {
            enabled: Some(false),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(f.count("target.paused").await, 1);
    assert_eq!(f.count("target.updated").await, 3);
    f.no_secret_logged().await;

    common::drop_test_db(&f.db).await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn bulk_edits_name_only_the_monitors_they_changed() {
    let Some(f) = fixture("tgt_bulk_edit_audit").await else {
        return;
    };
    let a = f.seed("edge-a").await;
    let b = f.seed("edge-b").await;
    let ids = [a, b];

    f.store
        .add_tags(f.org, &[a], &["prod".into()], Some(f.user))
        .await
        .unwrap();
    f.store
        .add_tags(f.org, &ids, &["prod".into()], Some(f.user))
        .await
        .unwrap();
    let tagged = rows(&f.pool, f.org, "target.bulk_updated").await;
    assert_eq!(tagged.len(), 2);
    assert_eq!(tagged[1].0, Some(f.user.0));
    assert_eq!(
        named(&tagged[1].1),
        ["edge-b"],
        "edge-a already had the tag"
    );
    assert_eq!(tagged[1].1["changed"], serde_json::json!(["tags"]));

    f.store
        .remove_tags(f.org, &ids, &["prod".into()], Some(f.user))
        .await
        .unwrap();
    f.store
        .remove_tags(f.org, &ids, &["prod".into()], Some(f.user))
        .await
        .unwrap();
    assert_eq!(
        f.count("target.bulk_updated").await,
        3,
        "removing a missing tag adds no row"
    );

    f.store
        .set_interval(f.org, &ids, Duration::from_secs(60), &[], Some(f.user))
        .await
        .unwrap();
    assert_eq!(
        f.count("target.bulk_updated").await,
        3,
        "interval already 60 s"
    );
    f.store
        .set_interval(f.org, &ids, Duration::from_secs(300), &[], Some(f.user))
        .await
        .unwrap();
    let moved = last(&f.pool, f.org, "target.bulk_updated").await;
    assert_eq!(named(&moved), ["edge-a", "edge-b"]);
    assert_eq!(moved["changed"], serde_json::json!(["interval"]));

    let slack = channel(&f.pool, f.org, "slack").await;
    f.store
        .edit_channels(f.org, &ids, ChannelEdit::Add(&[slack]), Some(f.user))
        .await
        .unwrap();
    f.store
        .edit_channels(f.org, &ids, ChannelEdit::Add(&[slack]), Some(f.user))
        .await
        .unwrap();
    assert_eq!(
        f.count("target.bulk_updated").await,
        5,
        "re-adding a bound channel adds no row"
    );
    assert_eq!(
        last(&f.pool, f.org, "target.bulk_updated").await["changed"],
        serde_json::json!(["alerts"])
    );
    f.store
        .edit_channels(f.org, &[a], ChannelEdit::Replace(&[]), Some(f.user))
        .await
        .unwrap();
    assert_eq!(
        named(&last(&f.pool, f.org, "target.bulk_updated").await),
        ["edge-a"]
    );

    common::drop_test_db(&f.db).await;
}

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn region_and_escalation_changes_write_audit_rows() {
    let Some(f) = fixture("tgt_region_audit").await else {
        return;
    };
    let id = f.seed("edge").await;
    for region in ["eu-audit", "us-audit"] {
        sqlx::query("INSERT INTO regions (id, name, city) VALUES ($1, $1, '')")
            .bind(region)
            .execute(&f.pool)
            .await
            .unwrap();
    }
    let narrowed = ["eu-audit".to_string()];

    assert!(
        f.store
            .set_target_regions(f.org, id, &narrowed, Some(f.user))
            .await
            .unwrap()
    );
    let changed = last(&f.pool, f.org, "target.updated").await;
    assert_eq!(changed["changed"], serde_json::json!(["regions"]));
    assert_eq!(changed["name"], "edge");
    f.store
        .set_target_regions(f.org, id, &narrowed, Some(f.user))
        .await
        .unwrap();
    assert_eq!(
        f.count("target.updated").await,
        1,
        "the same set adds no row"
    );

    let policies = PgEscalationPolicyStore::new(f.pool.clone());
    let policy = policies
        .create(
            f.org,
            NewEscalationPolicy {
                name: "ladder".into(),
                description: None,
                repeat_count: 1,
                steps: vec![],
            },
            10,
        )
        .await
        .unwrap();
    for _ in 0..2 {
        assert!(
            policies
                .set_target_policy(f.org, id, Some(policy.id), Some(f.user))
                .await
                .unwrap()
        );
    }
    let set = rows(&f.pool, f.org, "target.escalation_policy_set").await;
    assert_eq!(set.len(), 1, "re-binding the same policy adds no row");
    assert_eq!(set[0].0, Some(f.user.0));
    assert_eq!(set[0].1["from"], serde_json::Value::Null);
    assert_eq!(set[0].1["to"], serde_json::json!(policy.id));

    common::drop_test_db(&f.db).await;
}
