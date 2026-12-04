pub mod accounts;
pub mod admin;
pub mod alert_delivery;
pub mod alert_ingest;
pub mod alert_sources;
pub mod app_secrets;
pub mod billing_events;
pub mod capability_token;
pub mod channel_bindings;
pub mod channel_link_codes;
pub mod channel_verification;
pub mod clickhouse;
pub mod contacts;
pub mod count_sql;
pub mod credential_events;
pub mod disposable_domains;
pub mod domain_expiry_state;
pub mod escalation_policies;
pub mod flow_runs;
pub mod group_incidents;
pub mod heartbeats;
pub mod incident_ops;
pub mod incidents;
pub mod linked_apps;
pub mod locks;
pub mod long_down;
pub mod maintenance;
pub mod manual;
pub mod memory;
pub mod monitor_groups;
pub mod monitor_shares;
pub mod notification_channels;
pub mod oauth_identities;
pub mod on_call;
pub mod on_call_feeds;
pub mod operator;
pub mod org_ttl;
pub mod orgs;
pub mod page_access;
pub mod page_assets;
pub mod page_sections;
pub mod page_sql;
pub mod partitions;
pub mod passkeys;
pub mod postgres;
pub mod postgres_secrets;
pub mod postmortems;
pub mod sign_in_methods;
pub mod silence;
pub mod status_pages;
pub mod subscriber_deliveries;
pub mod subscriber_maintenance;
pub mod subscriber_notices;
pub mod subscriber_outages;
pub mod subscribers;
pub mod subscriptions;
pub mod traits;
pub mod users;
pub mod variables;

pub use admin::AdminRepo;
pub use channel_link_codes::{
    ChannelLinkCodeStore, ConsumedLink, DelegateRow, InMemoryChannelLinkCodeStore, LinkCode,
    LinkCodeStatus, LinkPurpose, MintOutcome, PgChannelLinkCodeStore,
};
pub use clickhouse::{
    ClickhouseAlertEventSink, ClickhouseFlowRunSink, ClickhouseHeartbeatPingSink,
    ClickhouseResultSink, ClickhouseResultsStore, build_client, migrate,
};
pub use contacts::{ContactStore, InMemoryContactStore, PgContactStore};
pub use domain_expiry_state::{
    DomainExpiryState, DomainExpiryStateStore, InMemoryDomainExpiryStateStore,
    PgDomainExpiryStateStore,
};
pub use escalation_policies::{
    EscalationPolicyStore, InMemoryEscalationPolicyStore, PgEscalationPolicyStore,
};
pub use flow_runs::ScrubbedFlowRunSink;
pub use heartbeats::{
    HeartbeatMonitor, HeartbeatStore, InMemoryHeartbeatStore, PgHeartbeatStore, PingAccepted,
};
pub use incident_ops::{
    Acknowledged, Actor, AppPress, Arming, Attach, BelowRule, ClaimedEscalation, ClosingNotice,
    DueClosingNotices, DueDigest, DueIncident, EmergencyAck, FanOut, FanOutKind, GroupChange,
    InMemoryIncidentOpsStore, IncidentOpsFilter, IncidentOpsStore, IncidentSort, LifecycleOutcome,
    MEMBER_NOTICE_WINDOW_SECS, OwedPage, PendingNotification, PgIncidentOpsStore,
    QUEUED_TAKEOVER_SECS, auto_resolve_in_tx,
};
pub use incidents::{
    InMemoryIncidentNarrationStore, IncidentBrief, IncidentBriefFilter, IncidentNarrationStore,
    IncidentSpan, PgIncidentNarrationStore, downtime_by_target, weighted_downtime_by_target,
};
pub use linked_apps::{InMemoryLinkedAppStore, LinkedAppStore, PgLinkedAppStore};
pub use maintenance::suppressing_window_sql;
pub use maintenance::{
    InMemoryMaintenanceStore, MaintenanceListQuery, MaintenanceStore, PgMaintenanceStore,
    PostedUpdate,
};
pub use manual::{InMemoryManualStore, ManualChange, ManualStore, PgManualStore};
pub use memory::{InMemorySink, InMemoryTargetStore};
pub use monitor_groups::{
    DeletedGroup, GroupUsage, InMemoryMonitorGroupStore, MonitorGroupStore, OpenGroupIncident,
    PgMonitorGroupStore,
};
pub use monitor_shares::{
    CreateShareOutcome, InMemoryMonitorShareStore, MonitorShareStore, PgMonitorShareStore,
};
pub use notification_channels::{
    ChannelHealth, InMemoryNotificationChannelStore, NotificationChannelStore,
    PgNotificationChannelStore,
};
pub use on_call::{InMemoryOnCallStore, OnCallStore, PgOnCallStore};
pub use operator::{AgentAuth, AgentRow, DeleteRegion, OperatorRepo, RegionRow};
pub use org_ttl::OrgTtlDays;
pub use orgs::{
    DeleteOutcome, MemberView, MembershipStatus, OrgBranding, OrgWithRole, RemoveOutcome,
    ResolvedPublicPage, RestoreOutcome, UpdateOrgOutcome, create_org_with_owner,
    find_lone_active_org, find_public_status_page_by_slug, get_org, is_active_member, is_owner,
    list_deleted_orgs_deleted_by, list_members, list_orgs_for_user, load_page_branding,
    membership_status, oldest_membership_for_user, remove_member,
    resolve_default_page_for_lone_org, restore_org, slug_is_available, soft_delete_org,
    soft_delete_org_for_user, update_org_fields,
};
pub use page_assets::{
    AssetContent, AssetMeta, InMemoryPageAssetStore, PageAssetStore, PgPageAssetStore,
};
pub use postgres::PostgresTargetStore;
pub use postmortems::{InMemoryPostmortemStore, PgPostmortemStore, PostmortemStore};
pub use silence::{
    GroupSilence, InMemorySilenceStore, OpenSilence, PgSilenceStore, Resolved, SilenceGroup,
    SilenceStore, Unmonitored,
};
pub use status_pages::{
    AddComponentOutcome, InMemoryStatusPageStore, PgStatusPageStore, StatusPageStore,
};
pub use traits::{
    ClampedRange, FailingServer, RecentOutcomes, RegionOption, RegionOutcome, ResultSink,
    ResultsStore, TargetFilter, TargetSort, TargetStore, TimeRange, UptimeStats,
    rollup_bucket_secs,
};
pub use variables::{CreateVariableOutcome, InMemoryVariableStore, PgVariableStore, VariableStore};

/// Turns a database error into an [`crate::error::AppError`] naming what was
/// being done.
pub(crate) fn db(context: &'static str) -> impl FnOnce(sqlx::Error) -> crate::error::AppError {
    move |e| crate::error::AppError::Other(anyhow::anyhow!("{context}: {e}"))
}
