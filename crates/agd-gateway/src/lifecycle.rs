//! Milestone 4 (`T5`) tenant export and verified cryptographic deletion.

use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::billing::{BillingEntry, BillingSummary};
use crate::jobs::JobRecord;
use crate::server::GatewayState;
use crate::tenant::{TenantError, TenantUsage, validate_tenant_id};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TenantExportBundle {
    pub tenant_id: String,
    pub exported_at_secs: u64,
    pub usage: TenantUsage,
    pub billing: BillingSummary,
    pub billing_entries: Vec<BillingEntry>,
    pub jobs: Vec<JobRecord>,
    pub aexistence_files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeletionReceipt {
    pub tenant_id: String,
    pub deleted_at_secs: u64,
    pub files_shredded: usize,
    pub bytes_zeroed: u64,
    pub jobs_purged: usize,
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn collect_relative_files(base: &Path, dir: &Path, out: &mut Vec<String>) -> Result<(), TenantError> {
    if !dir.exists() {
        return Ok(());
    }
    let entries = fs::read_dir(dir).map_err(|e| TenantError::Io(e.to_string()))?;
    for entry in entries {
        let entry = entry.map_err(|e| TenantError::Io(e.to_string()))?;
        let ft = entry.file_type().map_err(|e| TenantError::Io(e.to_string()))?;
        let path = entry.path();
        if ft.is_dir() {
            collect_relative_files(base, &path, out)?;
        } else if ft.is_file()
            && let Ok(rel) = path.strip_prefix(base)
        {
            out.push(rel.to_string_lossy().into_owned());
        }
    }
    Ok(())
}

fn shred_regular_file(path: &Path) -> Result<u64, TenantError> {
    let mut file = OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|e| TenantError::Io(format!("open for shred '{}': {e}", path.display())))?;
    let len = file
        .metadata()
        .map_err(|e| TenantError::Io(format!("metadata '{}': {e}", path.display())))?
        .len();

    if len > 0 {
        file.seek(SeekFrom::Start(0))
            .map_err(|e| TenantError::Io(format!("seek '{}': {e}", path.display())))?;
        let zeros = [0u8; 64 * 1024];
        let mut remaining = len;
        while remaining > 0 {
            let chunk = usize::try_from(remaining.min(zeros.len() as u64)).unwrap_or(zeros.len());
            file.write_all(&zeros[..chunk])
                .map_err(|e| TenantError::Io(format!("zero write '{}': {e}", path.display())))?;
            remaining -= chunk as u64;
        }
        file.flush()
            .map_err(|e| TenantError::Io(format!("flush '{}': {e}", path.display())))?;
        file.sync_all()
            .map_err(|e| TenantError::Io(format!("sync_all '{}': {e}", path.display())))?;
    }
    drop(file);
    fs::remove_file(path)
        .map_err(|e| TenantError::Io(format!("remove '{}': {e}", path.display())))?;
    Ok(len)
}

fn shred_tree(dir: &Path, files_shredded: &mut usize, bytes_zeroed: &mut u64) -> Result<(), TenantError> {
    let entries = fs::read_dir(dir).map_err(|e| TenantError::Io(e.to_string()))?;
    for entry in entries {
        let entry = entry.map_err(|e| TenantError::Io(e.to_string()))?;
        let ft = entry.file_type().map_err(|e| TenantError::Io(e.to_string()))?;
        let path = entry.path();
        if ft.is_symlink() {
            fs::remove_file(&path).map_err(|e| TenantError::Io(e.to_string()))?;
        } else if ft.is_dir() {
            shred_tree(&path, files_shredded, bytes_zeroed)?;
            fs::remove_dir(&path).map_err(|e| TenantError::Io(e.to_string()))?;
        } else if ft.is_file() {
            let zeroed = shred_regular_file(&path)?;
            *files_shredded += 1;
            *bytes_zeroed = bytes_zeroed.saturating_add(zeroed);
        }
    }
    Ok(())
}

/// Exports a tenant's usage counters, billing ledger summary/entries, job records, and aeXistence file list.
pub async fn export_tenant(
    state: &GatewayState,
    tenant_id: &str,
) -> Result<TenantExportBundle, TenantError> {
    validate_tenant_id(tenant_id)?;
    if state.registry.is_deleted(tenant_id) {
        return Err(TenantError::Deleted);
    }

    let usage = state.registry.usage(tenant_id)?;
    let billing = state.billing.summarize(tenant_id);
    let billing_entries = state.billing.entries_for(tenant_id);

    let jobs: Vec<JobRecord> = {
        let guard = state.jobs.read().await;
        guard
            .values()
            .filter(|job| job.tenant_id == tenant_id)
            .cloned()
            .collect()
    };

    let tenant_root = state.registry.base_dir().join("tenants").join(tenant_id);
    let mut aexistence_files = Vec::new();
    if tenant_root.exists() {
        let canon_base =
            fs::canonicalize(state.registry.base_dir()).map_err(|e| TenantError::Io(e.to_string()))?;
        let canon_root =
            fs::canonicalize(&tenant_root).map_err(|e| TenantError::Io(e.to_string()))?;
        if !canon_root.starts_with(&canon_base) {
            return Err(TenantError::PathEscape);
        }
        collect_relative_files(&canon_root, &canon_root.join("aexistence"), &mut aexistence_files)?;
        if canon_root.join("motifs.ledger").is_file() {
            aexistence_files.push("motifs.ledger".to_string());
        }
        aexistence_files.sort();
    }

    Ok(TenantExportBundle {
        tenant_id: tenant_id.to_string(),
        exported_at_secs: now_unix_secs(),
        usage,
        billing,
        billing_entries,
        jobs,
        aexistence_files,
    })
}

/// Cryptographically shreds (zero-overwrites + syncs + removes) all files under `<base_dir>/tenants/<tenant_id>/`,
/// purges in-memory jobs and billing entries, and marks the tenant deleted so all future tokens are rejected.
pub async fn delete_tenant(
    state: &GatewayState,
    tenant_id: &str,
) -> Result<DeletionReceipt, TenantError> {
    validate_tenant_id(tenant_id)?;
    if state.registry.is_deleted(tenant_id) {
        return Err(TenantError::Deleted);
    }

    let tenant_root = state.registry.base_dir().join("tenants").join(tenant_id);
    let mut files_shredded = 0usize;
    let mut bytes_zeroed = 0u64;

    if tenant_root.exists() {
        let canon_base =
            fs::canonicalize(state.registry.base_dir()).map_err(|e| TenantError::Io(e.to_string()))?;
        let canon_root =
            fs::canonicalize(&tenant_root).map_err(|e| TenantError::Io(e.to_string()))?;
        if !canon_root.starts_with(&canon_base) {
            return Err(TenantError::PathEscape);
        }
        shred_tree(&canon_root, &mut files_shredded, &mut bytes_zeroed)?;
        fs::remove_dir_all(&canon_root).map_err(|e| TenantError::Io(e.to_string()))?;
    }

    let jobs_removed_map = {
        let mut guard = state.jobs.write().await;
        let before = guard.len();
        guard.retain(|_, job| job.tenant_id != tenant_id);
        before.saturating_sub(guard.len())
    };
    let jobs_removed_reg = state.registry.purge_tenant_jobs(tenant_id);
    let jobs_purged = jobs_removed_map.max(jobs_removed_reg);

    state.billing.purge_tenant(tenant_id);
    state.registry.mark_deleted(tenant_id);

    Ok(DeletionReceipt {
        tenant_id: tenant_id.to_string(),
        deleted_at_secs: now_unix_secs(),
        files_shredded,
        bytes_zeroed,
        jobs_purged,
    })
}
