//! Types shared between the interface core ([`crate::app`]), the command registry and the
//! session loop: the semantic actions the interface asks for, and masked secret entry.

use agd_proto::Secret;
use serde::{Deserialize, Serialize};

/// Semantic actions emitted by the interface toward `agathodaemond` or the session loop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum UserAction {
    NewThread(String),
    PreviewThread(String),
    StartTurn(String),
    Steer(String),
    FollowUp(String),
    AnswerQuestion { id: String, answer: String },
    /// `/forget-untrusted` (and its alias `/clean`).
    Clean,
    ApproveNow {
        id: String,
    },
    /// `/approve <id> here`, `a` in the approval box: approve and remember for this folder
    /// (this machine's own questions only).
    ApproveAlways {
        id: String,
    },
    /// `/approve <id> everywhere`, `A`: approve and remember system-wide.
    ApproveEverywhere {
        id: String,
    },
    DenyNow {
        id: String,
        note: String,
    },
    /// `/deny <id> never`, `N`: refuse and remember a deny rule (this machine's own questions).
    DenyNever {
        id: String,
    },
    /// `/permissions`: open the overlay (the loop fetches its data).
    PermOpen,
    /// `/permissions mode ...` after the confirmation prompt (`typed` is what was typed there:
    /// dangerzone is refused without it).
    PermSetMode {
        mode: agd_permissions::Mode,
        system: bool,
        typed: Vec<String>,
    },
    /// `/folder open <path>`: open a folder for the agent without it asking (`always` records
    /// it in `permissions.toml`; otherwise it stays open until golem ends).
    FolderOpen {
        path: String,
        always: bool,
    },
    /// `/folder close <path>` or `x` in `/permissions`.
    FolderClose {
        path: String,
    },
    /// `m` on an opened folder in `/permissions`.
    PermFolderMode {
        path: String,
        mode: agd_permissions::Mode,
    },
    /// A new rule; `system` makes it a system rule, else it applies to golem's workspace folder
    /// (the handler sets the rule's folder).
    PermAddRule {
        rule: agd_permissions::Rule,
        system: bool,
    },
    PermEditRule {
        index: usize,
        rule: agd_permissions::Rule,
    },
    PermDeleteRule {
        index: usize,
    },
    /// `u` in the overlay: undo the last change of the permissions file.
    PermUndoConfig,
    /// `l` in the overlay: the audit log.
    PermAuditLog,
    /// `/undo [n]`: restore a journalled file change (`force`: the user confirmed that the file
    /// changed since).
    Undo {
        target: crate::perms::UndoTarget,
        force: bool,
    },
    /// `/secret` (and `/secret list`): names and descriptions.
    SecretList,
    /// `/secret remove <NAME>`.
    SecretRemove {
        name: String,
    },
    /// The value typed at the masked prompt of `/secret add <NAME>`, with its description.
    /// Deliberately not serialisable.
    #[serde(skip)]
    SecretStore {
        name: String,
        secret: Secret,
        description: String,
    },
    Status,
    /// `/context`: show what the mind is holding.
    ContextReport,
    /// `/agatho`: the report for a window, for the overlay.
    AgathoReport {
        window: agd_proto::AgathoWindow,
    },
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
    /// Replace the running frontend with the installed binary.
    Refresh,
}

/// What a masked entry is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretPurpose {
    /// A provider's API key (`/provider add`, `/login`).
    ProviderKey,
    /// A named secret golem's commands may use (`/secret add`).
    Named,
}

/// Where a masked entry is: typing the value, or (for a named secret) the optional description.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretStage {
    Value,
    Description,
}

/// Masked entry of one secret: a provider's API key (`/provider add <name>`, `/login <name>`) or
/// a named secret (`/secret add <NAME>`, which then asks for an optional description).
///
/// The typed characters live only here, never in the prompt's input buffer, so nothing that
/// reads the input line (the command menu, completion, command parsing, a debug dump of the
/// state) can see them. `Debug` shows the name and the length, the buffer is zeroed on drop.
/// The description is not secret and is shown as typed; the value is held (zeroizing) while it
/// is typed.
#[derive(Clone)]
pub struct SecretEntry {
    provider: String,
    purpose: SecretPurpose,
    stage: SecretStage,
    buffer: zeroize::Zeroizing<String>,
    held: Option<Secret>,
    description: String,
}

impl SecretEntry {
    pub fn new(provider: impl Into<String>) -> Self {
        Self::with_purpose(provider, SecretPurpose::ProviderKey)
    }

    /// Entry of the value of a named secret.
    pub fn named(name: impl Into<String>) -> Self {
        Self::with_purpose(name, SecretPurpose::Named)
    }

    fn with_purpose(name: impl Into<String>, purpose: SecretPurpose) -> Self {
        Self {
            provider: name.into(),
            purpose,
            stage: SecretStage::Value,
            buffer: zeroize::Zeroizing::new(String::new()),
            held: None,
            description: String::new(),
        }
    }

    /// The provider id, or the secret's name.
    pub fn provider(&self) -> &str {
        &self.provider
    }

    pub fn purpose(&self) -> SecretPurpose {
        self.purpose
    }

    pub fn stage(&self) -> SecretStage {
        self.stage
    }

    /// How many characters were typed (what the prompt shows as bullets).
    pub fn len(&self) -> usize {
        self.buffer.chars().count()
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    pub fn push(&mut self, ch: char) {
        if ch.is_control() {
            return;
        }
        match self.stage {
            SecretStage::Value => self.buffer.push(ch),
            SecretStage::Description => self.description.push(ch),
        }
    }

    pub fn pop(&mut self) -> bool {
        match self.stage {
            SecretStage::Value => self.buffer.pop().is_some(),
            SecretStage::Description => self.description.pop().is_some(),
        }
    }

    /// The description typed so far (shown as typed: it is not secret).
    pub fn description(&self) -> &str {
        &self.description
    }

    /// Move the typed text out, leaving the entry empty. `None` when nothing was typed.
    pub fn take_secret(&mut self) -> Option<Secret> {
        let text = std::mem::take(&mut *self.buffer);
        (!text.is_empty()).then(|| Secret::new(text))
    }

    /// The value is typed: for a named secret go on to the description, holding the value.
    /// `false` when nothing was typed.
    pub fn hold_value(&mut self) -> bool {
        match self.take_secret() {
            Some(s) => {
                self.held = Some(s);
                self.stage = SecretStage::Description;
                true
            }
            None => false,
        }
    }

    /// The finished entry: the held value and the description.
    pub fn take_named(&mut self) -> Option<(Secret, String)> {
        let secret = self.held.take()?;
        Some((secret, std::mem::take(&mut self.description)))
    }
}

impl std::fmt::Debug for SecretEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretEntry")
            .field("provider", &self.provider)
            .field("typed_chars", &self.len())
            .field("value_held", &self.held.is_some())
            .finish()
    }
}

impl PartialEq for SecretEntry {
    /// Name, stage and length only: the content is never compared or exposed.
    fn eq(&self, other: &Self) -> bool {
        self.provider == other.provider
            && self.purpose == other.purpose
            && self.stage == other.stage
            && self.len() == other.len()
            && self.held.is_some() == other.held.is_some()
    }
}
