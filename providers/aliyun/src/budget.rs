//! Per-provider RMB (`CNY`) budget ledger and hard pre-launch gate for Aliyun ECS.
//!
//! Ensures autonomous agents can freely choose among CPU, Spot GPU, and On-Demand GPU classes
//! while the Singapore control plane strictly enforces a hard spend cap (`budget_cny`) before
//! any `RunInstances` call is ever signed.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct ClassRate {
    pub class_name: String,
    pub instance_type: String,
    pub spot_strategy: String,
    pub cny_per_hour: f64,
    pub vcpus: u64,
    pub memory_mib: u64,
    pub has_gpu: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActiveLease {
    pub instance_id: String,
    pub class_name: String,
    pub cny_per_hour: f64,
    pub started_unix: u64,
    pub planned_secs: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CompletedLease {
    pub instance_id: String,
    pub class_name: String,
    pub cny_per_hour: f64,
    pub started_unix: u64,
    pub ended_unix: u64,
    pub billed_secs: u64,
    pub cost_cny: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct BudgetSnapshot {
    pub budget_cny: Option<f64>,
    pub completed_cny: f64,
    pub active_elapsed_cny: f64,
    pub spent_cny: f64,
    pub remaining_cny: Option<f64>,
    pub active_burn_cny_per_hour: f64,
    pub active_instances: usize,
    pub completed_instances: usize,
    pub updated_unix: u64,
    pub classes: Vec<ClassRate>,
}

#[derive(Debug)]
pub struct BudgetLedger {
    budget_cny: Option<f64>,
    min_bill_seconds: u64,
    ledger_path: PathBuf,
    classes: Vec<ClassRate>,
    active: BTreeMap<String, ActiveLease>,
    completed: Vec<CompletedLease>,
}

impl BudgetLedger {
    pub fn new(
        budget_cny: Option<f64>,
        min_bill_seconds: u64,
        ledger_path: PathBuf,
        classes: Vec<ClassRate>,
    ) -> Result<Self, String> {
        if let Some(cap) = budget_cny
            && (!cap.is_finite() || cap <= 0.0)
        {
            return Err(format!(
                "invalid `budget_cny` ({cap}): must be a positive finite number"
            ));
        }
        let ledger = Self {
            budget_cny,
            min_bill_seconds: min_bill_seconds.max(1),
            ledger_path,
            classes,
            active: BTreeMap::new(),
            completed: Vec::new(),
        };
        let _ = ledger.persist(now_unix());
        Ok(ledger)
    }

    pub fn ledger_path(&self) -> &Path {
        &self.ledger_path
    }

    /// Hard pre-launch gate evaluated BEFORE signing `RunInstances`.
    pub fn check_launch(
        &self,
        class_name: &str,
        cny_per_hour: f64,
        reserve_secs: u64,
        now: u64,
    ) -> Result<BudgetSnapshot, String> {
        let snap = self.snapshot(now);
        let Some(cap) = self.budget_cny else {
            return Ok(snap);
        };
        let eff_secs = reserve_secs.max(self.min_bill_seconds);
        let projected_new = (eff_secs as f64 / 3600.0) * cny_per_hour;
        let projected_total = snap.spent_cny + projected_new;
        if projected_total > cap + 1e-9 {
            let remaining = (cap - snap.spent_cny).max(0.0);
            let cheaper: Vec<String> = self
                .classes
                .iter()
                .filter(|c| {
                    c.class_name != class_name
                        && (eff_secs as f64 / 3600.0) * c.cny_per_hour <= remaining
                })
                .map(|c| format!("`{}` (¥{:.2}/hr)", c.class_name, c.cny_per_hour))
                .collect();
            let hint = if cheaper.is_empty() {
                "no cheaper class fits within remaining budget".to_owned()
            } else {
                format!("cheaper classes within budget: {}", cheaper.join(", "))
            };
            return Err(format!(
                "Aliyun budget gate refused `{class_name}` (¥{cny_per_hour:.2}/hr, est ¥{projected_new:.2} for {eff_secs}s): \
                 spent ¥{:.2} + est ¥{projected_new:.2} > cap ¥{cap:.2} (remaining ¥{remaining:.2}; {hint})",
                snap.spent_cny
            ));
        }
        Ok(snap)
    }

    pub fn record_started(
        &mut self,
        instance_id: String,
        class_name: String,
        cny_per_hour: f64,
        planned_secs: u64,
        now: u64,
    ) {
        self.active.insert(
            instance_id.clone(),
            ActiveLease {
                instance_id,
                class_name,
                cny_per_hour,
                started_unix: now,
                planned_secs,
            },
        );
        let _ = self.persist(now);
    }

    pub fn record_stopped(&mut self, instance_id: &str, now: u64) {
        if let Some(lease) = self.active.remove(instance_id) {
            let billed_secs = now
                .saturating_sub(lease.started_unix)
                .max(self.min_bill_seconds);
            let cost_cny = (billed_secs as f64 / 3600.0) * lease.cny_per_hour;
            self.completed.push(CompletedLease {
                instance_id: lease.instance_id,
                class_name: lease.class_name,
                cny_per_hour: lease.cny_per_hour,
                started_unix: lease.started_unix,
                ended_unix: now,
                billed_secs,
                cost_cny,
            });
            let _ = self.persist(now);
        }
    }

    pub fn snapshot(&self, now: u64) -> BudgetSnapshot {
        let completed_cny: f64 = self.completed.iter().map(|c| c.cost_cny).sum::<f64>() + 0.0;
        let active_elapsed_cny: f64 = self
            .active
            .values()
            .map(|a| {
                let elapsed = now.saturating_sub(a.started_unix).max(self.min_bill_seconds);
                (elapsed as f64 / 3600.0) * a.cny_per_hour
            })
            .sum::<f64>()
            + 0.0;
        let spent_cny = completed_cny + active_elapsed_cny + 0.0;
        let active_burn_cny_per_hour: f64 =
            self.active.values().map(|a| a.cny_per_hour).sum::<f64>() + 0.0;
        let remaining_cny = self.budget_cny.map(|cap| (cap - spent_cny).max(0.0) + 0.0);
        BudgetSnapshot {
            budget_cny: self.budget_cny,
            completed_cny,
            active_elapsed_cny,
            spent_cny,
            remaining_cny,
            active_burn_cny_per_hour,
            active_instances: self.active.len(),
            completed_instances: self.completed.len(),
            updated_unix: now,
            classes: self.classes.clone(),
        }
    }

    fn persist(&self, now: u64) -> Result<(), String> {
        if let Some(parent) = self.ledger_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create ledger dir: {e}"))?;
        }
        let payload = serde_json::json!({
            "summary": self.snapshot(now),
            "active": self.active.values().collect::<Vec<_>>(),
            "completed": self.completed,
        });
        let text = serde_json::to_string_pretty(&payload)
            .map_err(|e| format!("serialize budget ledger: {e}"))?;
        let tmp = self.ledger_path.with_extension("json.tmp");
        fs::write(&tmp, text).map_err(|e| format!("write ledger tmp: {e}"))?;
        fs::rename(&tmp, &self.ledger_path).map_err(|e| format!("rename ledger: {e}"))?;
        Ok(())
    }
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
