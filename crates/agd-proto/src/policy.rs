//! Wire-visible policy types.

use serde::{Deserialize, Serialize};

/// Coarse capability category used for policy matching and monotone taint attenuation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionCategory {
    Read,
    WorktreeEdit,
    WorktreeTest,
    HostShell,
    NetworkEgress,
    CredentialPath,
    CoreProtected,
    DesktopInput,
    IntentionSet,
    McpDiscovery,
    Other,
}
