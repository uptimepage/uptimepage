//! What the control plane runs beside the API server, and the list shutdown
//! waits on. Probing is not here: it stops in its own order, see
//! [`crate::scheduler::stop_probing`].

use std::sync::Arc;
use std::time::Duration;

use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::app::AppState;
use crate::channels::email_delivery;
use crate::escalation::{EngineDeps, EscalationEngine, IncidentSignal};
use crate::jobs::owner_mail::OwnerMail;
use crate::jobs::periodic::{run_purge_loop, run_purge_loop_from_boot};
use crate::jobs::silence::SilenceNotifier;
use crate::jobs::{heartbeat_nudge, long_down, retention, silence};
use crate::notifier::CentralBotDelivery;
use crate::observability::{agent_health, channel_health, error_classes, inventory, region_health};
use crate::public_status::subscriber_dispatch::{SubscriberDispatchConfig, SubscriberDispatcher};
use crate::public_status::subscriber_notice::PageLinks;
use crate::public_status::{
    IncidentWriter, IncidentWriterConfig, OrgPublicSource, PgIncidentStore,
};
use crate::quotas::{self, PlanGoverned};
use crate::storage::admin::AdminRepo;
use crate::storage::operator::OperatorRepo;
use crate::storage::orgs::{OrgDirectory, PgOrgDirectory};
use crate::storage::{
    channel_verification, heartbeats, page_access, passkeys, subscriber_deliveries,
    subscriber_notices, subscriber_outages, subscribers,
};
use crate::{auth, templates};

/// Every task shutdown waits for.
#[derive(Default)]
pub struct Tasks(Vec<JoinHandle<()>>);

impl Tasks {
    pub fn spawn(&mut self, task: impl Future<Output = ()> + Send + 'static) {
        self.track(tokio::spawn(task));
    }

    /// For a task its own module spawns. `None` is one this deployment does
    /// not run.
    pub fn track(&mut self, task: impl Into<Option<JoinHandle<()>>>) {
        self.0.extend(task.into());
    }

    /// Waits for all of them. One that panicked counts as finished.
    pub async fn finished(self) {
        for task in self.0 {
            let _ = task.await;
        }
    }
}

pub struct Background<'a> {
    pub state: &'a AppState,
    pub pool: PgPool,
    pub clickhouse: clickhouse::Client,
    pub pages: Arc<OrgPublicSource>,
    pub signals_tx: mpsc::Sender<IncidentSignal>,
    pub signals_rx: mpsc::Receiver<IncidentSignal>,
    pub shutdown: CancellationToken,
}

impl Background<'_> {
    pub fn spawn(self, tasks: &mut Tasks) {
        let orgs: Arc<dyn OrgDirectory> = Arc::new(PgOrgDirectory::new(self.pool.clone()));
        self.incident_writer(tasks);
        self.health_gauges(tasks);
        self.silence(tasks, orgs.clone());
        self.subscriber_dispatch(tasks);
        self.plans_and_monitors(tasks);
        self.expired_rows(tasks);
        self.escalation(tasks, orgs);
    }

    fn incident_writer(&self, tasks: &mut Tasks) {
        // Governed like the scheduler: the writer sizes its lookback from the
        // interval, so it must see the rate the monitor actually runs at.
        let targets = Arc::new(PlanGoverned::new(
            Arc::new(AdminRepo::new(
                self.pool.clone(),
                self.state.cipher.clone(),
                "incident_writer",
            )),
            Arc::clone(&self.state.quotas),
        ));
        let writer = Arc::new(
            IncidentWriter::new(
                targets,
                self.state.results_store.clone(),
                Arc::new(PgIncidentStore::new(self.pool.clone())),
                IncidentWriterConfig::default(),
            )
            .with_signals(self.signals_tx.clone()),
        );
        let shutdown = self.shutdown.clone();
        tasks.spawn(async move { writer.run(shutdown).await });
    }

    fn health_gauges(&self, tasks: &mut Tasks) {
        let cfg = &self.state.cfg;
        // Dead-man's-switch for regional agents: gauges + a warn log when one goes
        // dark. Cheap periodic DB read; harmless in a single-region deployment.
        tasks.spawn(agent_health::run(
            OperatorRepo::new(self.pool.clone()),
            Duration::from_secs(cfg.operator.agent_stale_after_secs),
            self.shutdown.clone(),
        ));
        // Inventory gauges from Postgres on a slow cadence — correct on a brain
        // where the scheduler registry is empty because agents do the probing.
        tasks.spawn(inventory::run(self.pool.clone(), self.shutdown.clone()));
        // Delivery health of the channels themselves — a dead endpoint nothing has
        // tried to page is invisible to the dispatch counters.
        tasks.spawn(channel_health::run(
            self.pool.clone(),
            cfg.escalation.channel_failure_limit,
            self.shutdown.clone(),
        ));
        // Per-region probe quality from ClickHouse — brain-side, so it covers the
        // remote agents Alloy can't scrape and scales with regions, not customers.
        tasks.spawn(region_health::run(
            self.clickhouse.clone(),
            self.shutdown.clone(),
        ));
        tasks.spawn(error_classes::run(
            self.clickhouse.clone(),
            self.shutdown.clone(),
        ));
    }

    /// Incident paging worker: the single notification path. Always running — it
    /// pages a monitor's bound channels on open/resolve (region-aware) and walks
    /// an escalation policy when one is bound.
    fn escalation(self, tasks: &mut Tasks, orgs: Arc<dyn OrgDirectory>) {
        let state = self.state;
        let cfg = &state.cfg;
        let deps = EngineDeps {
            ops: state.incident_ops_store.clone(),
            policies: state.escalation_policy_store.clone(),
            on_call: state.on_call_store.clone(),
            contacts: state.contact_store.clone(),
            linked_apps: state.linked_app_store.clone(),
            targets: state.target_store.clone(),
            groups: state.monitor_group_store.clone(),
            sources: state.alert_source_store.clone(),
            channels: state.notification_channel_store.clone(),
            maintenance: state.maintenance_store.clone(),
            orgs,
            http: state.outbound_http.clone(),
            cfg: cfg.escalation.clone(),
            base_url: cfg.auth.public_base_url.clone(),
            alert_channel_stop_secret: state.alert_channel_stop_secret.clone(),
            incident_ack_secret: state.incident_ack_secret.clone(),
            app_link_secret: state.app_link_secret.clone(),
            central_bot: self.central_bot(),
            pressed_apps: cfg.pressed_apps(),
            central_whatsapp: cfg.whatsapp_app.enabled().then(|| cfg.whatsapp_app.clone()),
            email: Some(email_delivery(state)),
        };
        let engine = EscalationEngine::new(self.signals_rx, deps);
        let shutdown = self.shutdown;
        tasks.spawn(async move { engine.run(shutdown).await });
    }

    /// Per-monitor silence: rolls agent liveness up to the customer's monitors so
    /// a dead probe is told to the customer, not just shown as a stale agent gauge.
    fn silence(&self, tasks: &mut Tasks, orgs: Arc<dyn OrgDirectory>) {
        let state = self.state;
        let cfg = &state.cfg;
        let delivery = Arc::new(SilenceNotifier {
            channels: state.notification_channel_store.clone(),
            targets: state.target_store.clone(),
            orgs,
            http: state.outbound_http.clone(),
            central_bot: self.central_bot(),
            central_whatsapp: cfg.whatsapp_app.enabled().then(|| cfg.whatsapp_app.clone()),
            email: Some(email_delivery(state)),
            base_url: cfg.auth.public_base_url.clone(),
            alert_channel_stop_secret: state.alert_channel_stop_secret.clone(),
        });
        tasks.spawn(silence::run(
            state.silence_store.clone(),
            delivery,
            Arc::clone(&state.quotas),
            Duration::from_secs(cfg.operator.agent_stale_after_secs),
            self.shutdown.clone(),
        ));
    }

    fn subscriber_dispatch(&self, tasks: &mut Tasks) {
        let cfg = &self.state.cfg;
        let dispatcher = Arc::new(SubscriberDispatcher::new(
            self.pool.clone(),
            self.state.email_sender.clone(),
            self.state.outbound_http.clone(),
            self.pages.clone(),
            SubscriberDispatchConfig::new(
                PageLinks {
                    base_domain: cfg.public_status.base_domain.clone(),
                    public_base_url: cfg.auth.public_base_url.clone(),
                    subdomain_routes: cfg.tenancy.subdomain_public_routes,
                    enforce_plan_features: cfg.quotas.enforce_plan_features,
                    default_show_powered_by: cfg.public_status.default_show_powered_by,
                },
                self.state.subscription_unsubscribe_secret.clone(),
                cfg.email.from_address.clone(),
                cfg.email.from_name.clone(),
            ),
        ));
        tasks.spawn(dispatcher.run(self.shutdown.clone()));
    }

    fn plans_and_monitors(&self, tasks: &mut Tasks) {
        // A plan moves by an operator UPDATE, which notifies nothing, so this turns
        // a downgrade into holds and an upgrade into their release. It runs at boot
        // too, because the plan can have moved while the process was down. The
        // candidate query skips every account that already fits.
        let quotas = Arc::clone(&self.state.quotas);
        tasks.spawn(run_purge_loop_from_boot(
            self.pool.clone(),
            self.shutdown.clone(),
            Duration::from_secs(24 * 60 * 60),
            "plan_holds",
            async move |pool: &PgPool| quotas::holds::sweep(pool, &quotas).await,
        ));

        // Scheduled plan changes, grace expiries and payment reminders run on our
        // clock, not the provider's. From boot, since a deadline can pass while
        // the process is down.
        if let Some(billing) = self.state.billing.clone() {
            let quotas = Arc::clone(&self.state.quotas);
            tasks.spawn(run_purge_loop_from_boot(
                self.pool.clone(),
                self.shutdown.clone(),
                Duration::from_secs(15 * 60),
                "billing_sweep",
                async move |pool: &PgPool| billing.sweep(pool, &quotas).await,
            ));
        }

        // 6h, not daily: the three-day age is the real gate, and the tick only
        // bounds how late the reminder lands.
        let nudge = self.owner_mail("/monitor-types");
        tasks.spawn(run_purge_loop(
            self.pool.clone(),
            self.shutdown.clone(),
            Duration::from_secs(6 * 60 * 60),
            "heartbeat_nudge",
            async move |pool: &PgPool| {
                heartbeat_nudge::nudge_unwired_heartbeats(pool, &nudge).await
            },
        ));

        let results = self.state.results_store.clone();
        let quotas = Arc::clone(&self.state.quotas);
        let mail = self.owner_mail("/monitor-types#long-down-monitors");
        tasks.spawn(run_purge_loop_from_boot(
            self.pool.clone(),
            self.shutdown.clone(),
            Duration::from_secs(60 * 60),
            "long_down_slow",
            async move |pool: &PgPool| {
                long_down::sweep(pool, results.as_ref(), &quotas, &mail).await
            },
        ));
        tasks.spawn(run_purge_loop_from_boot(
            self.pool.clone(),
            self.shutdown.clone(),
            Duration::from_secs(60),
            "long_down_restore",
            long_down::restore_pass,
        ));
    }

    fn expired_rows(&self, tasks: &mut Tasks) {
        let cfg = &self.state.cfg;
        tasks.spawn(retention::run(
            self.pool.clone(),
            self.clickhouse.clone(),
            cfg.retention,
            cfg.auth.session.clone(),
            cfg.tenancy.deletion_grace_period_days,
            self.shutdown.clone(),
        ));

        let keep_days = i64::from(cfg.auth.invitations.expiry_hours / 24).max(1);
        tasks.spawn(run_purge_loop(
            self.pool.clone(),
            self.shutdown.clone(),
            Duration::from_secs(6 * 60 * 60),
            "invitations_cleanup",
            async move |pool: &PgPool| auth::invitations::purge_old(pool, keep_days).await,
        ));

        // 10 min: oauth_states rows carry a 10-minute TTL, so abandoned dances
        // are swept roughly as fast as they expire.
        tasks.spawn(run_purge_loop(
            self.pool.clone(),
            self.shutdown.clone(),
            Duration::from_secs(10 * 60),
            "oauth_state_cleanup",
            auth::oauth_state::purge_expired,
        ));

        // Matches the ceremony TTL, so an abandoned one is swept about as fast as
        // it expires. Consumed rows delete themselves as they are read.
        tasks.spawn(run_purge_loop(
            self.pool.clone(),
            self.shutdown.clone(),
            Duration::from_secs(5 * 60),
            "webauthn_state_cleanup",
            passkeys::purge_expired,
        ));

        tasks.spawn(run_purge_loop(
            self.pool.clone(),
            self.shutdown.clone(),
            Duration::from_secs(5 * 60),
            "page_access_cleanup",
            page_access::purge_spent,
        ));

        tasks.spawn(run_purge_loop(
            self.pool.clone(),
            self.shutdown.clone(),
            Duration::from_secs(6 * 60 * 60),
            "channel_verification_cleanup",
            channel_verification::purge_old,
        ));

        tasks.spawn(run_purge_loop(
            self.pool.clone(),
            self.shutdown.clone(),
            Duration::from_secs(6 * 60 * 60),
            "subscriber_token_cleanup",
            subscribers::purge_old_tokens,
        ));

        tasks.spawn(run_purge_loop(
            self.pool.clone(),
            self.shutdown.clone(),
            Duration::from_secs(6 * 60 * 60),
            "subscriber_delivery_cleanup",
            async |pool: &PgPool| {
                let notices = subscriber_notices::purge_old(pool).await?;
                let outages = subscriber_outages::purge_old(pool).await?;
                let batches = subscriber_deliveries::purge_batches(pool).await?;
                Ok::<u64, sqlx::Error>(notices + outages + batches)
            },
        ));

        tasks.spawn(run_purge_loop(
            self.pool.clone(),
            self.shutdown.clone(),
            Duration::from_secs(6 * 60 * 60),
            "heartbeat_prev_token_cleanup",
            heartbeats::purge_expired_prev_tokens,
        ));

        // Magic-link sweep only runs when the method is wired into the router.
        // When disabled the routes 404, no rows are ever inserted, and the ticker
        // would be dead weight.
        if cfg.auth.magic_link_enabled() {
            tasks.spawn(run_purge_loop(
                self.pool.clone(),
                self.shutdown.clone(),
                Duration::from_secs(6 * 60 * 60),
                "magic_link_cleanup",
                auth::magic_link::purge_old,
            ));
        }
    }

    fn central_bot(&self) -> Option<CentralBotDelivery> {
        let telegram = &self.state.cfg.telegram;
        telegram.enabled().then(|| CentralBotDelivery {
            token: telegram.bot_token.clone(),
            budget: self.state.telegram_send_budget.clone(),
        })
    }

    fn owner_mail(&self, docs_path: &str) -> Arc<OwnerMail> {
        Arc::new(OwnerMail {
            email: email_delivery(self.state),
            public_base_url: self.state.cfg.auth.public_base_url.clone(),
            docs_url: Some(templates::filters::docs_link(docs_path)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[tokio::test(start_paused = true)]
    async fn a_panicked_task_does_not_cut_the_wait_for_the_others() {
        let done = Arc::new(AtomicBool::new(false));
        let mut tasks = Tasks::default();
        tasks.spawn(async { panic!("expected by this test") });
        tasks.track(None);
        let flag = done.clone();
        tasks.spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            flag.store(true, Ordering::SeqCst);
        });
        tasks.finished().await;
        assert!(done.load(Ordering::SeqCst));
    }
}
