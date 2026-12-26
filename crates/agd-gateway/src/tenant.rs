//! Tenant ID sanitization, canonical directory containment, quotas, usage counters, and strict ownership.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum TenantError {
    #[error("invalid tenant id: {0}")]
    InvalidTenantId(String),
    #[error("path escapes base directory")]
    PathEscape,
    #[error("tenant directory I/O error: {0}")]
    Io(String),
    #[error("tenant quota exceeded: {0}")]
    QuotaExceeded(String),
    #[error("job not found")]
    JobNotFound,
    #[error("cross-tenant access forbidden")]
    Forbidden,
    #[error("tenant deleted")]
    Deleted,
}

/// Allows only `[a-zA-Z0-9_-]{1,64}` (rejects `..`, `/`, `\`, NUL, empty, whitespace).
pub fn validate_tenant_id(id: &str) -> Result<(), TenantError> {
    if id.is_empty() || id.len() > 64 {
        return Err(TenantError::InvalidTenantId(
            "tenant id must be 1..=64 characters".to_string(),
        ));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(TenantError::InvalidTenantId(
            "tenant id may contain only [a-zA-Z0-9_-]".to_string(),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantDirs {
    pub root: PathBuf,
    pub aexistence: PathBuf,
    pub motifs_ledger: PathBuf,
    pub worktrees: PathBuf,
    pub jobs: PathBuf,
}

impl TenantDirs {
    pub fn ensure(base_dir: &Path, tenant_id: &str) -> Result<Self, TenantError> {
        validate_tenant_id(tenant_id)?;
        fs::create_dir_all(base_dir).map_err(|e| TenantError::Io(e.to_string()))?;
        let canon_base = fs::canonicalize(base_dir).map_err(|e| TenantError::Io(e.to_string()))?;

        let root = base_dir.join("tenants").join(tenant_id);
        let aexistence = root.join("aexistence");
        let worktrees = root.join("worktrees");
        let jobs = root.join("jobs");

        fs::create_dir_all(&aexistence).map_err(|e| TenantError::Io(e.to_string()))?;
        fs::create_dir_all(&worktrees).map_err(|e| TenantError::Io(e.to_string()))?;
        fs::create_dir_all(&jobs).map_err(|e| TenantError::Io(e.to_string()))?;

        let canon_root = fs::canonicalize(&root).map_err(|e| TenantError::Io(e.to_string()))?;
        if !canon_root.starts_with(&canon_base) {
            return Err(TenantError::PathEscape);
        }

        Ok(Self {
            root: canon_root.clone(),
            aexistence: canon_root.join("aexistence"),
            motifs_ledger: canon_root.join("motifs.ledger"),
            worktrees: canon_root.join("worktrees"),
            jobs: canon_root.join("jobs"),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantQuota {
    pub max_concurrent_jobs: usize,
    pub max_daily_jobs: u64,
    pub max_job_tokens: u64,
    pub max_job_wall_ms: u64,
}

impl Default for TenantQuota {
    fn default() -> Self {
        Self {
            max_concurrent_jobs: 4,
            max_daily_jobs: 100,
            max_job_tokens: 100_000,
            max_job_wall_ms: 30_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantUsage {
    pub tenant_id: String,
    pub jobs_total: u64,
    pub jobs_passed: u64,
    pub zero_token_fixes: u64,
    pub budget_exhausted: u64,
    pub tokens_used: u64,
    pub active_jobs: usize,
    pub remaining_daily_jobs: u64,
}

#[derive(Debug, Clone)]
struct TenantState {
    jobs_total: u64,
    jobs_passed: u64,
    zero_token_fixes: u64,
    budget_exhausted: u64,
    tokens_used: u64,
    active_jobs: usize,
    daily_day: u64,
    daily_jobs: u64,
}

impl TenantState {
    fn new(day: u64) -> Self {
        Self {
            jobs_total: 0,
            jobs_passed: 0,
            zero_token_fixes: 0,
            budget_exhausted: 0,
            tokens_used: 0,
            active_jobs: 0,
            daily_day: day,
            daily_jobs: 0,
        }
    }

    fn roll_day(&mut self, current_day: u64) {
        if self.daily_day != current_day {
            self.daily_day = current_day;
            self.daily_jobs = 0;
        }
    }
}

#[derive(Debug)]
struct RegistryInner {
    default_quota: TenantQuota,
    tenant_quotas: BTreeMap<String, TenantQuota>,
    tenants: BTreeMap<String, TenantState>,
    job_owners: BTreeMap<String, String>,
    deleted_tenants: HashSet<String>,
}

/// Thread-safe multi-tenant registry enforcing directory isolation, quotas, and job ownership.
#[derive(Debug)]
pub struct TenantRegistry {
    base_dir: PathBuf,
    inner: Mutex<RegistryInner>,
}

impl TenantRegistry {
    pub fn new(base_dir: impl Into<PathBuf>, default_quota: TenantQuota) -> Self {
        Self {
            base_dir: base_dir.into(),
            inner: Mutex::new(RegistryInner {
                default_quota,
                tenant_quotas: BTreeMap::new(),
                tenants: BTreeMap::new(),
                job_owners: BTreeMap::new(),
                deleted_tenants: HashSet::new(),
            }),
        }
    }

    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    pub fn mark_deleted(&self, tenant_id: &str) {
        let mut inner = self.inner.lock().unwrap();
        inner.deleted_tenants.insert(tenant_id.to_string());
        inner.tenants.remove(tenant_id);
        inner.tenant_quotas.remove(tenant_id);
    }

    pub fn is_deleted(&self, tenant_id: &str) -> bool {
        self.inner.lock().unwrap().deleted_tenants.contains(tenant_id)
    }

    pub fn purge_tenant_jobs(&self, tenant_id: &str) -> usize {
        let mut inner = self.inner.lock().unwrap();
        let before = inner.job_owners.len();
        inner.job_owners.retain(|_, owner| owner != tenant_id);
        before.saturating_sub(inner.job_owners.len())
    }

    pub fn set_tenant_quota(&self, tenant_id: &str, quota: TenantQuota) -> Result<(), TenantError> {
        validate_tenant_id(tenant_id)?;
        let mut inner = self.inner.lock().unwrap();
        inner.tenant_quotas.insert(tenant_id.to_string(), quota);
        Ok(())
    }

    pub fn quota_for(&self, tenant_id: &str) -> Result<TenantQuota, TenantError> {
        validate_tenant_id(tenant_id)?;
        let inner = self.inner.lock().unwrap();
        Ok(inner
            .tenant_quotas
            .get(tenant_id)
            .copied()
            .unwrap_or(inner.default_quota))
    }

    pub fn ensure_tenant_dirs(&self, tenant_id: &str) -> Result<TenantDirs, TenantError> {
        if self.is_deleted(tenant_id) {
            return Err(TenantError::Deleted);
        }
        TenantDirs::ensure(&self.base_dir, tenant_id)
    }

    pub fn try_acquire_job(
        &self,
        tenant_id: &str,
        job_id: &str,
    ) -> Result<(TenantDirs, TenantQuota), TenantError> {
        validate_tenant_id(tenant_id)?;
        let dirs = self.ensure_tenant_dirs(tenant_id)?;
        let day = current_utc_day();

        let mut inner = self.inner.lock().unwrap();
        if inner.deleted_tenants.contains(tenant_id) {
            return Err(TenantError::Deleted);
        }
        let quota = inner
            .tenant_quotas
            .get(tenant_id)
            .copied()
            .unwrap_or(inner.default_quota);
        let state = inner
            .tenants
            .entry(tenant_id.to_string())
            .or_insert_with(|| TenantState::new(day));
        state.roll_day(day);

        if state.active_jobs >= quota.max_concurrent_jobs {
            return Err(TenantError::QuotaExceeded(format!(
                "max concurrent jobs ({}) reached",
                quota.max_concurrent_jobs
            )));
        }
        if state.daily_jobs >= quota.max_daily_jobs {
            return Err(TenantError::QuotaExceeded(format!(
                "max daily jobs ({}) reached",
                quota.max_daily_jobs
            )));
        }

        state.active_jobs += 1;
        state.daily_jobs += 1;
        state.jobs_total += 1;
        inner
            .job_owners
            .insert(job_id.to_string(), tenant_id.to_string());

        Ok((dirs, quota))
    }

    pub fn finish_job(
        &self,
        tenant_id: &str,
        passed: bool,
        zero_token_rescued: bool,
        budget_exhausted: bool,
        tokens_used: u64,
    ) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(state) = inner.tenants.get_mut(tenant_id) {
            state.active_jobs = state.active_jobs.saturating_sub(1);
            if passed {
                state.jobs_passed += 1;
            }
            if zero_token_rescued {
                state.zero_token_fixes += 1;
            }
            if budget_exhausted {
                state.budget_exhausted += 1;
            }
            state.tokens_used = state.tokens_used.saturating_add(tokens_used);
        }
    }

    pub fn authorize_job(&self, tenant_id: &str, job_id: &str) -> Result<(), TenantError> {
        validate_tenant_id(tenant_id)?;
        let inner = self.inner.lock().unwrap();
        match inner.job_owners.get(job_id) {
            None => Err(TenantError::JobNotFound),
            Some(owner) if owner != tenant_id => Err(TenantError::Forbidden),
            Some(_) => Ok(()),
        }
    }

    pub fn usage(&self, tenant_id: &str) -> Result<TenantUsage, TenantError> {
        validate_tenant_id(tenant_id)?;
        let day = current_utc_day();
        let mut inner = self.inner.lock().unwrap();
        if inner.deleted_tenants.contains(tenant_id) {
            return Err(TenantError::Deleted);
        }
        let quota = inner
            .tenant_quotas
            .get(tenant_id)
            .copied()
            .unwrap_or(inner.default_quota);
        let state = inner
            .tenants
            .entry(tenant_id.to_string())
            .or_insert_with(|| TenantState::new(day));
        state.roll_day(day);

        Ok(TenantUsage {
            tenant_id: tenant_id.to_string(),
            jobs_total: state.jobs_total,
            jobs_passed: state.jobs_passed,
            zero_token_fixes: state.zero_token_fixes,
            budget_exhausted: state.budget_exhausted,
            tokens_used: state.tokens_used,
            active_jobs: state.active_jobs,
            remaining_daily_jobs: quota.max_daily_jobs.saturating_sub(state.daily_jobs),
        })
    }
}

fn current_utc_day() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn validates_tenant_ids_strictly() {
        assert!(validate_tenant_id("tenant-a_01").is_ok());
        assert!(validate_tenant_id("../evil").is_err());
        assert!(validate_tenant_id("a/b").is_err());
        assert!(validate_tenant_id("a\\b").is_err());
        assert!(validate_tenant_id("a\0b").is_err());
        assert!(validate_tenant_id("tenant a").is_err());
        assert!(validate_tenant_id("").is_err());
        assert!(validate_tenant_id(&"a".repeat(65)).is_err());
    }

    #[test]
    fn enforces_concurrent_and_daily_quotas_and_ownership() {
        let tmp = TempDir::new().unwrap();
        let registry = TenantRegistry::new(
            tmp.path(),
            TenantQuota {
                max_concurrent_jobs: 1,
                max_daily_jobs: 2,
                max_job_tokens: 1000,
                max_job_wall_ms: 5000,
            },
        );

        let (dirs, _) = registry.try_acquire_job("tenant-a", "job-1").unwrap();
        assert!(dirs.aexistence.exists());
        assert!(dirs.worktrees.exists());
        assert!(dirs.jobs.exists());

        // Concurrent quota hit
        assert!(matches!(
            registry.try_acquire_job("tenant-a", "job-2"),
            Err(TenantError::QuotaExceeded(_))
        ));

        // Cross-tenant authorization denied
        assert_eq!(
            registry.authorize_job("tenant-b", "job-1").unwrap_err(),
            TenantError::Forbidden
        );
        assert_eq!(
            registry.authorize_job("tenant-a", "job-unknown").unwrap_err(),
            TenantError::JobNotFound
        );

        registry.finish_job("tenant-a", true, true, false, 0);
        let _ = registry.try_acquire_job("tenant-a", "job-2").unwrap();
        registry.finish_job("tenant-a", false, false, true, 120);

        // Daily quota hit
        assert!(matches!(
            registry.try_acquire_job("tenant-a", "job-3"),
            Err(TenantError::QuotaExceeded(_))
        ));

        let usage = registry.usage("tenant-a").unwrap();
        assert_eq!(usage.jobs_total, 2);
        assert_eq!(usage.jobs_passed, 1);
        assert_eq!(usage.zero_token_fixes, 1);
        assert_eq!(usage.budget_exhausted, 1);
        assert_eq!(usage.tokens_used, 120);
        assert_eq!(usage.active_jobs, 0);
        assert_eq!(usage.remaining_daily_jobs, 0);
    }
}
