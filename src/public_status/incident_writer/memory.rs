//! The in-memory [`IncidentStore`], for tests and for running without a
//! database.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::domain::{CheckStatus, OrgId, Recovered};
use crate::error::Result;

use super::{Closed, IncidentStore, NewOpenIncident, OpenIncident};

// ── In-memory implementation (for tests) ────────────────────────────────────

#[derive(Default)]
pub struct InMemoryIncidentStore {
    inner: parking_lot::Mutex<InMemoryIncidentState>,
}

#[derive(Default)]
struct InMemoryIncidentState {
    by_target: std::collections::HashMap<Uuid, Vec<MemIncident>>,
    inserts: u64,
    closes: u64,
    widens: u64,
}

#[derive(Debug, Clone)]
pub struct MemIncident {
    pub id: Uuid,
    pub target_id: Uuid,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub status_at_start: CheckStatus,
    pub check_count: u32,
    pub error_sample: Option<String>,
    pub region: Option<String>,
    pub regions_down: Vec<String>,
    pub regions_up: Vec<String>,
    pub recovering_since: Option<DateTime<Utc>>,
    pub recovered: Vec<Recovered>,
    pub unconfirmed_since: Option<DateTime<Utc>>,
}

impl InMemoryIncidentStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn all_for(&self, target_id: Uuid) -> Vec<MemIncident> {
        self.inner
            .lock()
            .by_target
            .get(&target_id)
            .cloned()
            .unwrap_or_default()
    }

    /// As a resume or a plan release leaves an open incident.
    #[cfg(test)]
    pub fn mark_unconfirmed(&self, incident_id: Uuid, since: DateTime<Utc>) {
        let mut g = self.inner.lock();
        for inc in g.by_target.values_mut().flatten() {
            if inc.id == incident_id {
                inc.unconfirmed_since = Some(since);
            }
        }
    }

    pub fn insert_count(&self) -> u64 {
        self.inner.lock().inserts
    }

    pub fn close_count(&self) -> u64 {
        self.inner.lock().closes
    }

    pub fn widen_count(&self) -> u64 {
        self.inner.lock().widens
    }
}

#[async_trait]
impl IncidentStore for InMemoryIncidentStore {
    async fn open_for_pairs(
        &self,
        pairs: &[(OrgId, Uuid)],
    ) -> Result<std::collections::HashMap<(OrgId, Uuid), Vec<OpenIncident>>> {
        let g = self.inner.lock();
        let mut out = std::collections::HashMap::with_capacity(pairs.len());
        for (org, tid) in pairs {
            let Some(rows) = g.by_target.get(tid) else {
                continue;
            };
            let open: Vec<OpenIncident> = rows
                .iter()
                .filter(|i| i.ended_at.is_none())
                .map(|i| OpenIncident {
                    id: i.id,
                    target_id: i.target_id,
                    started_at: i.started_at,
                    region: i.region.clone(),
                    regions_down: i.regions_down.clone(),
                    worst_status: i.status_at_start,
                    recovering_since: i.recovering_since,
                    recovered: i.recovered.clone(),
                    unconfirmed_since: i.unconfirmed_since,
                })
                .collect();
            if !open.is_empty() {
                out.insert((*org, *tid), open);
            }
        }
        Ok(out)
    }

    async fn open_for_target(&self, _org: OrgId, target_id: Uuid) -> Result<Option<OpenIncident>> {
        let g = self.inner.lock();
        let Some(rows) = g.by_target.get(&target_id) else {
            return Ok(None);
        };
        let open = rows
            .iter()
            .filter(|i| i.ended_at.is_none())
            .max_by_key(|i| i.started_at)
            .map(|i| OpenIncident {
                id: i.id,
                target_id: i.target_id,
                started_at: i.started_at,
                region: i.region.clone(),
                regions_down: i.regions_down.clone(),
                worst_status: i.status_at_start,
                recovering_since: i.recovering_since,
                recovered: i.recovered.clone(),
                unconfirmed_since: i.unconfirmed_since,
            });
        Ok(open)
    }

    async fn last_closed_for_pairs(
        &self,
        pairs: &[(OrgId, Uuid)],
    ) -> Result<std::collections::HashMap<(OrgId, Uuid), DateTime<Utc>>> {
        let g = self.inner.lock();
        Ok(pairs
            .iter()
            .filter_map(|(org, target)| {
                let ended = g
                    .by_target
                    .get(target)?
                    .iter()
                    .filter_map(|i| i.ended_at)
                    .max()?;
                Some(((*org, *target), ended))
            })
            .collect())
    }

    async fn insert_open(&self, _org: OrgId, new: NewOpenIncident) -> Result<Option<Uuid>> {
        let mut g = self.inner.lock();
        let bucket = g.by_target.entry(new.target_id).or_default();
        // Mirrors the DB unique index and the last-close guard: a target
        // already holding an open incident, or one that closed at or after
        // this evidence began, yields None so the caller never pages.
        if bucket
            .iter()
            .any(|i| i.ended_at.is_none_or(|ended| ended >= new.started_at))
        {
            return Ok(None);
        }
        let id = Uuid::now_v7();
        bucket.push(MemIncident {
            id,
            target_id: new.target_id,
            started_at: new.started_at,
            ended_at: None,
            status_at_start: new.status_at_start,
            check_count: new.check_count,
            error_sample: new.error_sample,
            region: new.region,
            regions_down: new.regions_down,
            regions_up: new.regions_up,
            recovering_since: None,
            recovered: Vec::new(),
            unconfirmed_since: None,
        });
        g.inserts += 1;
        Ok(Some(id))
    }

    async fn close(
        &self,
        _org: OrgId,
        incident_id: Uuid,
        ended_at: DateTime<Utc>,
    ) -> Result<Option<Closed>> {
        let mut g = self.inner.lock();
        let mut closed = false;
        for bucket in g.by_target.values_mut() {
            for inc in bucket.iter_mut() {
                if inc.id == incident_id && inc.ended_at.is_none() {
                    inc.ended_at = Some(ended_at);
                    inc.recovering_since = None;
                    closed = true;
                }
            }
        }
        if closed {
            g.closes += 1;
        }
        Ok(closed.then(Closed::default))
    }

    async fn set_recovering(
        &self,
        _org: OrgId,
        incident_id: Uuid,
        since: Option<DateTime<Utc>>,
    ) -> Result<()> {
        let mut g = self.inner.lock();
        for inc in g.by_target.values_mut().flatten() {
            if inc.id == incident_id && inc.ended_at.is_none() {
                inc.recovering_since = since;
            }
        }
        Ok(())
    }

    async fn relapse(&self, _org: OrgId, incident_id: Uuid, recovered: Recovered) -> Result<()> {
        let mut g = self.inner.lock();
        for inc in g.by_target.values_mut().flatten() {
            if inc.id == incident_id && inc.ended_at.is_none() {
                if !inc.recovered.iter().any(|r| r.from == recovered.from) {
                    inc.recovered.push(recovered);
                }
                if inc.recovering_since == Some(recovered.from) {
                    inc.recovering_since = None;
                }
            }
        }
        Ok(())
    }

    async fn confirm(&self, _org: OrgId, incident_id: Uuid, since: DateTime<Utc>) -> Result<()> {
        let mut g = self.inner.lock();
        for inc in g.by_target.values_mut().flatten() {
            if inc.id == incident_id
                && inc.ended_at.is_none()
                && inc.unconfirmed_since == Some(since)
            {
                inc.unconfirmed_since = None;
            }
        }
        Ok(())
    }

    async fn widen(&self, _org: OrgId, incident_id: Uuid, regions: &[String]) -> Result<()> {
        let mut g = self.inner.lock();
        for inc in g.by_target.values_mut().flatten() {
            if inc.id == incident_id && inc.ended_at.is_none() {
                for r in regions {
                    if !inc.regions_down.contains(r) {
                        inc.regions_down.push(r.clone());
                    }
                }
                inc.regions_up.retain(|r| !regions.contains(r));
            }
        }
        g.widens += 1;
        Ok(())
    }

    async fn escalate(
        &self,
        _org: OrgId,
        incident_id: Uuid,
        error_sample: Option<String>,
    ) -> Result<()> {
        let mut g = self.inner.lock();
        for inc in g.by_target.values_mut().flatten() {
            if inc.id == incident_id
                && inc.ended_at.is_none()
                && inc.status_at_start != CheckStatus::Down
            {
                inc.status_at_start = CheckStatus::Down;
                if error_sample.is_some() {
                    inc.error_sample = error_sample.clone();
                }
            }
        }
        Ok(())
    }
}
