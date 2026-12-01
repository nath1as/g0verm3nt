//! Types shared between the interface core ([`crate::app`]), the command registry and the
//! session loop: the semantic actions the interface asks for, and masked secret entry.

use agd_proto::{Secret, TaintLevel};
use serde::{Deserialize, Serialize};

/// Mounted shard indicator (completion pool for `/unmount` and `/refresh`, inspector rows).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountedShardBadge {
    pub name: String,
    pub pinned: bool,
    pub stale: bool,
    pub taint: TaintLevel,
}

impl MountedShardBadge {
    pub fn format_badge(&self) -> String {
        let mut flags = Vec::new();
        if self.pinned {
            flags.push("PIN");
        }
        if self.stale {
            flags.push("STALE");
        }
        if flags.is_empty() {
            self.name.clone()
        } else {
            format!("{}[{}]", self.name, flags.join(","))
        }
    }
}

/// Semantic actions emitted by the interface toward `agathodaemond` or the session loop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum UserAction {
    StartTurn(String),
    Steer(String),
    FollowUp(String),
    Clean,
    ApproveNow {
        id: String,
    },
    /// `/approve <id> always`: approve and remember (guard questions about commands).
    ApproveAlways {
        id: String,
    },
    DenyNow {
        id: String,
        note: String,
    },
    MountShard {
        shard: String,
        name: Option<String>,
        pin: bool,
    },
    UnmountShard {
        target: String,
    },
    RefreshShard {
        target: Option<String>,
    },
    ListShards,
    Status,
    ListIntentions,
    CancelIntention {
        id: String,
    },
    /// `/model <name>` against a daemon without the `models` capability: golem keeps the name
    /// and sends it with each prompt.
    SwitchModel {
        model: String,
    },
    /// `/model <name>`: ask the daemon to switch (it takes effect at the next turn boundary).
    SetModel {
        model: String,
    },
    /// A picker opened and needs a list only the daemon has.
    LoadChoices(crate::picker::RemoteList),
    /// `/provider` with no argument: list the providers.
    ProviderList,
    /// `/provider remove <name>` / `/logout <name>`.
    ProviderRemove {
        name: String,
    },
    /// The key typed at the masked prompt. Deliberately not serialisable.
    #[serde(skip)]
    SetProviderKey {
        provider: String,
        secret: Secret,
    },
    Quit,
}

/// Masked entry of one provider's API key (`/provider add <name>`, `/login <name>`).
///
/// The typed characters live only here, never in the prompt's input buffer, so nothing that
/// reads the input line (the command menu, completion, command parsing, a debug dump of the
/// state) can see them. `Debug` shows the provider and the length, the buffer is zeroed on drop.
#[derive(Clone)]
pub struct SecretEntry {
    provider: String,
    buffer: zeroize::Zeroizing<String>,
}

impl SecretEntry {
    pub fn new(provider: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            buffer: zeroize::Zeroizing::new(String::new()),
        }
    }

    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// How many characters were typed (what the prompt shows as bullets).
    pub fn len(&self) -> usize {
        self.buffer.chars().count()
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    pub fn push(&mut self, ch: char) {
        if !ch.is_control() {
            self.buffer.push(ch);
        }
    }

    pub fn pop(&mut self) -> bool {
        self.buffer.pop().is_some()
    }

    /// Move the typed text out, leaving the entry empty. `None` when nothing was typed.
    pub fn take_secret(&mut self) -> Option<Secret> {
        let text = std::mem::take(&mut *self.buffer);
        (!text.is_empty()).then(|| Secret::new(text))
    }
}

impl std::fmt::Debug for SecretEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretEntry")
            .field("provider", &self.provider)
            .field("typed_chars", &self.len())
            .finish()
    }
}

impl PartialEq for SecretEntry {
    /// Provider and length only: the content is never compared or exposed.
    fn eq(&self, other: &Self) -> bool {
        self.provider == other.provider && self.len() == other.len()
    }
}
