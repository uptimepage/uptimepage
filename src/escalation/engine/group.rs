use uuid::Uuid;

use crate::domain::{
    IncidentEventKind, IncidentOrigin, NotificationReason, OpsIncident, OrgId, Subject,
};
use crate::error::Result;
use crate::storage::notification_channels::paging_channel_ids;
use crate::storage::{Actor, DueDigest, FanOutKind, GroupChange};
use futures::stream::{FuturesUnordered, StreamExt};
use tokio::time::Instant;

use super::rules::{channel_targets, resolvable_channels};
use super::{SWEEP_CONCURRENCY, Worker};

impl Worker {
    /// What `incident` pages about: its monitor, for a group incident its
    /// group, for an alert incident its source. `None` once that is gone.
    pub(super) async fn subject(
        &self,
        org: OrgId,
        incident: &OpsIncident,
    ) -> Result<Option<Subject>> {
        if incident.origin == IncidentOrigin::Alert {
            let Some(source_id) = incident.alert.source_id() else {
                return Ok(None);
            };
            return Ok(self
                .sources
                .get(org, source_id)
                .await?
                .map(|s| Subject::Source(Box::new(s))));
        }
        if incident.origin == IncidentOrigin::Group {
            let Some(group_id) = incident.group.group_id() else {
                return Ok(None);
            };
            return Ok(self.groups.get(org, group_id).await?.map(Subject::Group));
        }
        let Some(target_id) = incident.target_id else {
            return Ok(None);
        };
        Ok(self
            .targets
            .get(org, target_id)
            .await?
            .map(|t| Subject::Monitor(Box::new(t))))
    }

    /// Whether `subject` is watched now: a monitor on and outside a window
    /// that holds alerts, a group with a watched member down, or a source
    /// neither paused nor held by the plan.
    pub(super) async fn watched(
        &self,
        org: OrgId,
        incident: &OpsIncident,
        subject: &Subject,
    ) -> Result<bool> {
        match subject {
            Subject::Monitor(target) => {
                Ok(target.enabled && !self.alerts_suppressed(org, target.id).await)
            }
            Subject::Group(_) => self.ops.group_watched(org, incident.id).await,
            Subject::Source(source) => Ok(source.enabled && source.plan_hold_at.is_none()),
        }
    }
}

impl Worker {
    /// Judge every group whose rule may have started or stopped holding with
    /// no incident to say so: a pause, a maintenance window, an edit of the
    /// rule, a member joining or leaving. One whose incident opened is paged,
    /// one whose incident closed sends its notice. Groups past this tick's
    /// share are taken up from where it stopped.
    pub(super) async fn judge_groups(&self) {
        let limit = (self.cfg.max_pages_per_tick.max(1) as usize)
            .min(crate::storage::group_incidents::MAX_DUE_GROUPS);
        let after = *self.judged_up_to.lock();
        let due = match self.ops.due_group_judgements(after, limit).await {
            Ok(d) => d,
            Err(err) => {
                tracing::warn!(error = %err, "group judgement scan failed");
                return;
            }
        };
        let full = due.len() >= limit;
        let budget = self.sweep_budget();
        let start = Instant::now();
        let mut it = due.into_iter();
        let mut reached = None;
        let mut futs = FuturesUnordered::new();
        for (org, group) in it.by_ref().take(SWEEP_CONCURRENCY) {
            reached = Some((org, group));
            futs.push(self.judge_one_logged(org, group));
        }
        while futs.next().await.is_some() {
            if start.elapsed() < budget
                && let Some((org, group)) = it.next()
            {
                reached = Some((org, group));
                futs.push(self.judge_one_logged(org, group));
            }
        }
        let unfinished = full || it.next().is_some();
        *self.judged_up_to.lock() = reached.filter(|_| unfinished);
    }

    async fn judge_one_logged(&self, org: OrgId, group: Uuid) {
        if let Err(err) = self.judge_one(org, group).await {
            tracing::warn!(group_id = %group, error = %err, "group judgement failed");
        }
    }

    async fn judge_one(&self, org: OrgId, group: Uuid) -> Result<()> {
        match self.ops.judge_group(org, group).await? {
            Some(GroupChange::Opened(incident)) => {
                self.page(org, incident, NotificationReason::Opened).await
            }
            Some(GroupChange::Closed(incident)) => {
                self.page(org, incident, NotificationReason::Resolved).await
            }
            Some(GroupChange::None) | None => Ok(()),
        }
    }

    /// Send every notice below the rule whose hold has passed. Only the sweep
    /// sends them, so members failing a check apart get the group's page and
    /// no notice before it.
    pub(super) async fn tell_below_rule_due(&self) {
        let limit = self.cfg.max_pages_per_tick.max(1) as usize;
        let grace = self.cfg.tick_interval_secs.max(1) as i64
            + crate::public_status::incident_writer::SCAN_INTERVAL.as_secs() as i64;
        let due = match self.ops.due_below_rule_notices(grace, limit).await {
            Ok(d) => d,
            Err(err) => {
                tracing::warn!(error = %err, "below-rule notice scan failed");
                return;
            }
        };
        let budget = self.sweep_budget();
        let start = Instant::now();
        let mut it = due.into_iter();
        let mut futs = FuturesUnordered::new();
        for (org, member) in it.by_ref().take(SWEEP_CONCURRENCY) {
            futs.push(self.tell_below_rule_logged(org, member));
        }
        while futs.next().await.is_some() {
            if start.elapsed() < budget
                && let Some((org, member)) = it.next()
            {
                futs.push(self.tell_below_rule_logged(org, member));
            }
        }
    }

    async fn tell_below_rule_logged(&self, org: OrgId, member: Uuid) {
        if let Err(err) = self.tell_below_rule_owed(org, member).await {
            tracing::warn!(incident_id = %member, error = %err, "below-rule notice failed");
        }
    }

    async fn tell_below_rule_owed(&self, org: OrgId, member: Uuid) -> Result<()> {
        let _guard = self.page_lock(member).lock().await;
        let Some(incident) = self.ops.get(org, member).await? else {
            return Ok(());
        };
        let name = match incident.target_id {
            Some(id) => self.targets.get(org, id).await?.map(|t| t.name),
            None => None,
        };
        let Some(name) = name.or_else(|| incident.target_name.clone()) else {
            return Ok(());
        };
        self.tell_below_rule(org, &incident, &name).await
    }

    /// Tell the group's channels that `incident`'s monitor failed while the
    /// group's rule does not hold, if that is owed and due. Under the
    /// incident's page lock. A notice, not a page: it goes to the group's
    /// bound channels and tag rules, never through its policy, and never to a
    /// channel that pages a person. Recording it settles what is owed even
    /// with nobody to tell, so it is tried once.
    async fn tell_below_rule(
        &self,
        org: OrgId,
        incident: &OpsIncident,
        monitor_name: &str,
    ) -> Result<()> {
        let reason = NotificationReason::BelowRule;
        let Some(below) = self
            .ops
            .below_rule(org, incident.id)
            .await?
            .filter(|b| b.due)
        else {
            return Ok(());
        };
        let Some(episode) = self.ops.generation(org, incident.id).await? else {
            return Ok(());
        };
        // Switched off since the member started waiting: nobody is told.
        let channels = match self.groups.get(org, below.group).await? {
            Some(group) if group.below_rule_notice => {
                paging_channel_ids(self.channels.as_ref(), org, &group.alerts, &group.tags).await?
            }
            _ => Vec::new(),
        };
        let mut planned = self
            .plan_channels(
                org,
                incident.id,
                reason,
                0,
                &channel_targets(channels),
                episode,
            )
            .await?;
        planned.retain_channels(|c| !c.kind.pages_a_person());
        let notice = self.below_rule_notice(org, incident, monitor_name.to_string(), &below);
        let told = self
            .send_fan_out(planned, Vec::new(), FanOutKind::BelowRule, &notice)
            .await?
            .unwrap_or(0);
        if told == 0 {
            return Ok(());
        }
        self.ops
            .append_event(
                org,
                incident.id,
                IncidentEventKind::Notified,
                Actor::System,
                Some(format!(
                    "told {told} channel(s) of {}: {}",
                    below.group_name, below.standing
                )),
            )
            .await
    }

    /// Send every member-down digest that has come due.
    pub(super) async fn send_digests(&self) {
        let limit = self.cfg.max_pages_per_tick.max(1) as usize;
        let due = match self.ops.due_member_digests(limit).await {
            Ok(d) => d,
            Err(err) => {
                tracing::warn!(error = %err, "member digest scan failed");
                return;
            }
        };
        let budget = self.sweep_budget();
        let start = Instant::now();
        let mut it = due.into_iter();
        let mut futs = FuturesUnordered::new();
        for d in it.by_ref().take(SWEEP_CONCURRENCY) {
            futs.push(self.digest_one_logged(d));
        }
        while futs.next().await.is_some() {
            if start.elapsed() < budget
                && let Some(d) = it.next()
            {
                futs.push(self.digest_one_logged(d));
            }
        }
    }

    async fn digest_one_logged(&self, d: DueDigest) {
        if let Err(err) = self.digest_one(d.org, d.id).await {
            tracing::warn!(incident_id = %d.id, error = %err, "member digest failed");
        }
    }

    /// Tell the channels this group incident's episode reached which members
    /// went down since its last word about them, when that is due. The store
    /// decides whether it is, under the group's lock. Waits, as reminders do,
    /// while every member down is paused or held.
    pub(super) async fn digest_one(&self, org: OrgId, group_incident: Uuid) -> Result<()> {
        if !self.ops.member_digest_due(org, group_incident).await?
            || !self.ops.group_watched(org, group_incident).await?
        {
            return Ok(());
        }
        let _guard = self.page_lock(group_incident).lock().await;
        let Some(incident) = self.ops.get(org, group_incident).await? else {
            return Ok(());
        };
        if incident.origin != IncidentOrigin::Group || incident.ended_at.is_some() {
            return Ok(());
        }
        let Some(episode) = self.ops.generation(org, group_incident).await? else {
            return Ok(());
        };
        let reached = resolvable_channels(&self.ops.notifications_for(org, group_incident).await?);
        let planned = self
            .plan_channels(
                org,
                group_incident,
                NotificationReason::MemberDown,
                incident.escalation_level,
                &channel_targets(reached),
                episode,
            )
            .await?;
        let notice = self.notice(
            org,
            &incident,
            incident.group.group_name(),
            NotificationReason::MemberDown,
            None,
        );
        let Some(delivered) = self
            .send_fan_out(planned, Vec::new(), FanOutKind::MemberDigest, &notice)
            .await?
        else {
            return Ok(());
        };
        self.log_paged(
            org,
            group_incident,
            NotificationReason::MemberDown,
            delivered,
        )
        .await
    }
}
