//! SQL fragments for status page queries, and the [`PageRow`] they select.

use uuid::Uuid;

use crate::domain::SubscriberChannel;

/// A literal, so `page_served!` can build on it with `concat!`.
macro_rules! page_not_held {
    () => {
        "sp.plan_hold_at IS NULL"
    };
}

/// A literal, so [`PAGE_CUSTOM_DOMAIN_PUBLISHED`] can build on it with `concat!`.
macro_rules! page_served {
    () => {
        concat!(
            "(sp.enabled AND ",
            page_not_held!(),
            " AND sp_org.deleted_at IS NULL)"
        )
    };
}

/// The plan a page's account is on, for a query that aliases the page `sp`.
pub(crate) const PAGE_PLAN_JOIN: &str = "JOIN organizations sp_org ON sp_org.id = sp.org_id \
     JOIN accounts sp_acct ON sp_acct.id = sp_org.account_id \
     JOIN plans sp_plan ON sp_plan.id = sp_acct.plan_id";

/// A page's public name as [`crate::domain::page_display_name`] resolves it,
/// for a query that aliases the page `sp` and joins [`PAGE_PLAN_JOIN`].
pub(crate) const PAGE_PUBLIC_NAME: &str =
    "COALESCE(NULLIF(btrim(sp.public_display_name), ''), sp_org.name)";

/// Verified plus a plan that sells one. Permits routing and certificate
/// issuance; it does not move a published URL.
pub(crate) const PAGE_CUSTOM_DOMAIN_SERVED: &str =
    "(sp.custom_domain_verified_at IS NOT NULL AND sp_plan.custom_domain_enabled)";

/// Activated, for the addresses a page publishes: subscriber mail, the feed
/// self link, `og:url`, the canonical tag. A host that has completed no TLS
/// handshake would hand every one of those a connection failure, and mail
/// cannot be recalled.
///
/// Carries [`PAGE_SERVED`] itself because callers differ: `subscribe.rs` reads
/// a page by id and filters nothing.
pub(crate) const PAGE_CUSTOM_DOMAIN_PUBLISHED: &str = concat!(
    "(sp.custom_domain_activated_at IS NOT NULL AND sp_plan.custom_domain_enabled AND ",
    page_served!(),
    ")"
);

/// Whether the plan still covers this page. Over cap, the excess pages carry a
/// `plan_hold_at`: they 404 publicly and their subscribers hear nothing, while
/// the console keeps them whole so the operator can see what is waiting and
/// choose differently. For a query that aliases the page `sp`.
pub(crate) const PAGE_NOT_HELD: &str = page_not_held!();

/// Served at its URL: on, not held, its org not deleted. Anything else 404s,
/// so its subscribers hear nothing either. For a query that aliases the page
/// `sp` and joins [`PAGE_PLAN_JOIN`].
pub(crate) const PAGE_SERVED: &str = page_served!();

/// Someone the page's mail goes to: a confirmed email subscriber. For a query
/// that aliases the page `sp`.
pub(crate) fn page_has_email_subscriber() -> String {
    format!(
        "EXISTS (SELECT 1 FROM status_page_subscribers b \
                 WHERE b.status_page_id = sp.id AND b.org_id = sp.org_id \
                   AND b.channel = '{email}' AND b.verified_at IS NOT NULL)",
        email = SubscriberChannel::Email.as_db_str(),
    )
}

/// The name a page gives a monitor in public, for a query that aliases the
/// page row `row` and its monitor `target`: the row's own, or its section's
/// heading when the section hides its members. NULL when either is missing.
pub(crate) fn public_name_sql(row: &str, target: &str) -> String {
    public_name_under_sql(row, target, &format!("{target}.group_id"))
}

/// [`public_name_sql`] for a monitor shown under `group`, an expression, which
/// a monitor that has just left its group is no longer in.
pub(crate) fn public_name_under_sql(row: &str, target: &str, group: &str) -> String {
    format!(
        "COALESCE((SELECT COALESCE(hs.heading, hg.name) \
                   FROM status_page_sections hs \
                   JOIN monitor_groups hg ON hg.id = hs.group_id AND hg.org_id = hs.org_id \
                   WHERE hs.status_page_id = {row}.status_page_id \
                     AND hs.org_id = {target}.org_id AND hs.group_id = {group} \
                     AND hs.member_display = 'hidden'), \
                  NULLIF({row}.public_name, ''), {target}.name)"
    )
}

/// Where a page lives, as `page_row_columns` reads it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PageRow {
    pub page_id: Uuid,
    pub org_id: Uuid,
    pub page_name: String,
    pub public_locale: String,
    pub public_timezone: String,
    pub slug: String,
    pub custom_domain: Option<String>,
    pub custom_domain_published: bool,
    /// The page's stored badge preference; `None` follows the deploy default.
    pub show_powered_by: Option<bool>,
    pub white_label: bool,
}

/// Each [`PageRow`] field: the expression that reads it, and its name.
const PAGE_ROW: [(&str, &str); 10] = [
    ("sp.id", "page_id"),
    ("sp.org_id", "org_id"),
    (PAGE_PUBLIC_NAME, "page_name"),
    ("sp.public_locale", "public_locale"),
    ("sp.public_timezone", "public_timezone"),
    ("sp.slug::text", "slug"),
    ("sp.custom_domain::text", "custom_domain"),
    (PAGE_CUSTOM_DOMAIN_PUBLISHED, "custom_domain_published"),
    ("sp.public_show_powered_by", "show_powered_by"),
    ("sp_plan.white_label_enabled", "white_label"),
];

/// The columns of a [`PageRow`], for a query that aliases the page `sp` and
/// joins [`PAGE_PLAN_JOIN`].
pub(crate) fn page_row_columns() -> String {
    PAGE_ROW
        .iter()
        .map(|(expr, name)| format!("{expr} AS {name}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The names [`page_row_columns`] gives its columns, for a query that reads
/// them back out of a subquery.
pub(crate) fn page_row_names() -> String {
    PAGE_ROW.map(|(_, name)| name).join(", ")
}
