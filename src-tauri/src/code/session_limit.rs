//! Host-local evidence of provider limits. Only SessionLimit is used for display.
use crate::db::{CodeSession, Db};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Mutex};

const KEY: &str = "code.providerLimits";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SessionLimit {
    /// Unix seconds. None means the provider did not report a reset.
    pub until: Option<i64>,
}

impl SessionLimit {
    pub fn merge(self, other: Self) -> Self {
        Self {
            until: self.until.max(other.until),
        }
    }

    pub fn until_ms(self) -> Option<i64> {
        self.until.map(|t| t.saturating_mul(1000))
    }
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Report {
    until: Option<i64>,
    agent: String,
    model_ref: Option<String>,
    agent_model: Option<String>,
    epoch: i64,
}

impl Report {
    fn active_for(&self, session: &CodeSession, now: i64) -> bool {
        self.agent == session.agent
            && self.model_ref == session.model_ref
            && self.agent_model == session.agent_model
            && self.epoch == session.epoch
            && self.until.is_none_or(|t| t > now)
    }
}

pub(crate) struct Reports(Mutex<BTreeMap<String, Report>>);

impl Reports {
    pub fn load(db: &Db) -> Self {
        Self(Mutex::new(
            db.get_setting(KEY)
                .ok()
                .flatten()
                .and_then(|j| serde_json::from_str(&j).ok())
                .unwrap_or_default(),
        ))
    }

    pub fn is_empty(&self) -> bool {
        self.0.lock().unwrap().is_empty()
    }

    pub fn get(&self, s: &CodeSession, now: i64) -> Option<SessionLimit> {
        let reports = self.0.lock().unwrap();
        let r = reports.get(&s.id).filter(|r| r.active_for(s, now))?;
        Some(SessionLimit { until: r.until })
    }

    pub fn record(&self, db: &Db, s: &CodeSession, limit: SessionLimit) -> bool {
        let mut reports = self.0.lock().unwrap();
        let report = Report {
            until: limit.until,
            agent: s.agent.clone(),
            model_ref: s.model_ref.clone(),
            agent_model: s.agent_model.clone(),
            epoch: s.epoch,
        };
        if reports.get(&s.id) == Some(&report) {
            return false;
        }
        reports.insert(s.id.clone(), report);
        Self::save(db, &reports);
        true
    }

    pub fn clear(&self, db: &Db, id: &str, unknown_only: bool) -> bool {
        let mut reports = self.0.lock().unwrap();
        if reports
            .get(id)
            .is_none_or(|r| unknown_only && r.until.is_some())
        {
            return false;
        }
        reports.remove(id);
        Self::save(db, &reports);
        true
    }

    pub fn prune(&self, db: &Db, hosted: &BTreeMap<&str, &CodeSession>, now: i64) {
        let mut reports = self.0.lock().unwrap();
        let before = reports.len();
        reports.retain(|id, r| {
            hosted
                .get(id.as_str())
                .is_some_and(|s| r.active_for(s, now))
        });
        if reports.len() != before {
            Self::save(db, &reports);
        }
    }

    fn save(db: &Db, reports: &BTreeMap<String, Report>) {
        if let Ok(json) = serde_json::to_string(reports) {
            let _ = db.set_setting(KEY, &json);
        }
    }
}

pub(crate) fn provider_limit(
    until: Option<i64>,
    from_clock: bool,
    now: i64,
) -> Option<SessionLimit> {
    let until = until.map(|t| {
        // A clock-only reset just passed can roll over to tomorrow in the ACP parser.
        if from_clock && t.saturating_sub(now) > 23 * 3600 + 50 * 60 {
            now
        } else {
            t
        }
    });
    until
        .is_none_or(|t| t.saturating_sub(now) >= 60)
        .then_some(SessionLimit { until })
}

pub(crate) fn cursor_limit(
    plan: &super::cursor_plan::CursorPlanLimits,
    now: i64,
) -> Option<SessionLimit> {
    plan.hit(now)?;
    Some(SessionLimit {
        until: plan.resets_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_limit_clock_rollover_is_not_a_day_long_limit() {
        let now = 16 * 3600 + 41 * 60;
        let reset =
            crate::turn_failure::parse_local_reset("Try again at 4:40 PM.", now, 0).unwrap() as i64;
        assert_eq!(reset, now + 86_400 - 60);
        assert_eq!(provider_limit(Some(reset), true, now), None);
        assert_eq!(
            provider_limit(Some(reset), false, now),
            Some(SessionLimit { until: Some(reset) })
        );
        assert_eq!(provider_limit(Some(now + 59), false, now), None);
        assert_eq!(
            provider_limit(Some(now + 60), false, now),
            Some(SessionLimit {
                until: Some(now + 60)
            })
        );
    }
}
