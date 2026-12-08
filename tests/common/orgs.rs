//! Fixtures for organizations, their accounts and memberships, and the
//! session's active org.

use sqlx::{PgConnection, PgExecutor, PgPool};
use uptimepage::domain::{AccountId, OrgId, Role, UserId};
use uuid::Uuid;

/// An org named `name` on an account of its own, nobody in it yet.
pub async fn insert_org(pool: &PgPool, name: &str) -> OrgId {
    insert_org_on_new_account(pool, None, &org_slug(), name).await
}

/// [`insert_org`] with a slug the test chooses.
pub async fn insert_org_with_slug(pool: &PgPool, slug: &str, name: &str) -> OrgId {
    insert_org_on_new_account(pool, None, slug, name).await
}

/// [`insert_org`] on an account of its own on `plan`.
pub async fn insert_org_on_plan(pool: &PgPool, plan: &str, name: &str) -> OrgId {
    insert_org_on_new_account(pool, Some(plan), &org_slug(), name).await
}

/// One more org on `account`, sharing its plan and pool.
pub async fn insert_org_in(pool: &PgPool, account: AccountId, name: &str) -> OrgId {
    insert_org_row(pool, account, &org_slug(), name).await
}

/// `owner`'s account, opened if they have none, now on `plan`.
pub async fn account_on_plan(pool: &PgPool, owner: UserId, plan: &str) -> AccountId {
    let account = owner_account(pool, owner).await;
    sqlx::query("UPDATE accounts SET plan_id = $2 WHERE id = $1")
        .bind(account.0)
        .bind(plan)
        .execute(pool)
        .await
        .expect("account on plan");
    account
}

/// `owner`'s account, opened if they have none.
pub async fn owner_account(pool: &PgPool, owner: UserId) -> AccountId {
    let id = sqlx::query_scalar(
        "INSERT INTO accounts (owner_user_id) VALUES ($1) \
         ON CONFLICT (owner_user_id) WHERE owner_user_id IS NOT NULL \
         DO UPDATE SET owner_user_id = EXCLUDED.owner_user_id RETURNING id",
    )
    .bind(owner.0)
    .fetch_one(pool)
    .await
    .expect("owner account");
    AccountId(id)
}

pub async fn account_of(pool: &PgPool, org: OrgId) -> AccountId {
    let id = sqlx::query_scalar("SELECT account_id FROM organizations WHERE id = $1")
        .bind(org.0)
        .fetch_one(pool)
        .await
        .expect("account of org");
    AccountId(id)
}

/// Hangs `org` off `owner`'s account, as signup does.
pub async fn move_to_account_of(pool: &PgPool, org: OrgId, owner: UserId) {
    let moved = sqlx::query(
        "UPDATE organizations SET account_id = a.id FROM accounts a \
         WHERE organizations.id = $1 AND a.owner_user_id = $2",
    )
    .bind(org.0)
    .bind(owner.0)
    .execute(pool)
    .await
    .expect("move org to the owner's account");
    assert_eq!(
        moved.rows_affected(),
        1,
        "{owner:?} has no account to move to"
    );
}

/// Makes `user` a member of `org` with `role`, past every cap.
pub async fn insert_membership(pool: &PgPool, user: UserId, org: OrgId, role: Role) {
    sqlx::query("INSERT INTO memberships (user_id, org_id, role) VALUES ($1, $2, $3)")
        .bind(user.0)
        .bind(org.0)
        .bind(role.as_db_str())
        .execute(pool)
        .await
        .expect("membership");
}

/// The org the session `id_hash` is working in, as stored.
pub async fn session_active_org(pool: &PgPool, id_hash: &str) -> Option<Uuid> {
    sqlx::query_scalar("SELECT active_org_id FROM sessions WHERE id_hash = $1")
        .bind(id_hash)
        .fetch_one(pool)
        .await
        .expect("session row")
}

/// [`session_active_org`] for `user`'s newest session, for a flow whose
/// cookie the test never sees.
pub async fn latest_session_active_org(pool: &PgPool, user: UserId) -> Option<Uuid> {
    sqlx::query_scalar(
        "SELECT active_org_id FROM sessions WHERE user_id = $1 ORDER BY created_at DESC LIMIT 1",
    )
    .bind(user.0)
    .fetch_one(pool)
    .await
    .expect("session row")
}

/// `org-` and the last 24 hex digits of a v4 UUID, so orgs piling up in a
/// shared test database never collide on the active-slug index.
fn org_slug() -> String {
    let id = Uuid::new_v4().simple().to_string();
    format!("org-{}", &id[8..])
}

/// One transaction: an ownerless account with no org yet is what the retention
/// sweep reaps, and a test running it beside this one would take the account
/// before the org lands.
async fn insert_org_on_new_account(
    pool: &PgPool,
    plan: Option<&str>,
    slug: &str,
    name: &str,
) -> OrgId {
    let mut tx = pool.begin().await.expect("begin");
    let account = new_account(&mut tx, plan).await;
    let org = insert_org_row(&mut *tx, account, slug, name).await;
    tx.commit().await.expect("commit");
    org
}

/// An ownerless account on `plan`, or on the schema's default plan.
async fn new_account(conn: &mut PgConnection, plan: Option<&str>) -> AccountId {
    let insert = match plan {
        Some(plan) => {
            sqlx::query_scalar("INSERT INTO accounts (plan_id) VALUES ($1) RETURNING id").bind(plan)
        }
        None => sqlx::query_scalar("INSERT INTO accounts DEFAULT VALUES RETURNING id"),
    };
    AccountId(insert.fetch_one(conn).await.expect("account"))
}

async fn insert_org_row(
    db: impl PgExecutor<'_>,
    account: AccountId,
    slug: &str,
    name: &str,
) -> OrgId {
    let id = sqlx::query_scalar(
        "INSERT INTO organizations (slug, name, account_id) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(slug)
    .bind(name)
    .bind(account.0)
    .fetch_one(db)
    .await
    .expect("org");
    OrgId(id)
}
