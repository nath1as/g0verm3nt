//! Provider cache routing hints scoped to one conversation. The private namespace stays
//! in daemon state and raw workspace paths and worker identifiers stay off the wire.

use std::fmt;
use std::sync::Arc;

use agd_core::schema::{CoreError, ShardId};
use chacha20poly1305::aead::rand_core::{OsRng, RngCore};

use super::AgentRole;
use crate::effector::Effector;

const STATE_KEY: &str = "prompt-cache-namespace-v1";

#[derive(Clone)]
pub struct PromptCacheScope {
    namespace: [u8; 32],
    client_host: bool,
    effector: Arc<dyn Effector>,
}

impl fmt::Debug for PromptCacheScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PromptCacheScope")
    }
}

impl PartialEq for PromptCacheScope {
    fn eq(&self, other: &Self) -> bool {
        self.namespace == other.namespace
            && self.client_host == other.client_host
            && Arc::ptr_eq(&self.effector, &other.effector)
    }
}

impl PromptCacheScope {
    pub(crate) fn open(
        store: &agd_aex::AexBackend,
        effector: Arc<dyn Effector>,
        client_host: bool,
    ) -> agd_core::schema::Result<Self> {
        let namespace = match store.state_get(STATE_KEY)? {
            Some(bytes) => bytes
                .try_into()
                .map_err(|_| CoreError::Backend("invalid prompt cache namespace".into()))?,
            None => {
                let mut seed = [0; 32];
                OsRng.try_fill_bytes(&mut seed).map_err(|_| {
                    CoreError::Backend("could not initialize prompt cache namespace".into())
                })?;
                store.state_put(STATE_KEY, &seed)?;
                seed
            }
        };
        Ok(Self {
            namespace,
            effector,
            client_host,
        })
    }

    pub(crate) fn set_effector(&mut self, effector: Arc<dyn Effector>) {
        self.effector = effector;
    }

    pub(super) fn key(&self, worker: Option<(&ShardId, AgentRole, &str)>) -> String {
        let mut hash = blake3::Hasher::new_keyed(&self.namespace);
        let mut field = |value: &[u8]| {
            hash.update(&(value.len() as u64).to_le_bytes());
            hash.update(value);
        };
        field(b"golem/prompt-cache/v1");
        if let Some(host) = self.effector.host() {
            // The attached client reports a persisted host id. Local probe ids last only
            // until the next daemon start; its store namespace already identifies the host.
            if self.client_host {
                field(host.host_id.as_bytes());
            }
            field(host.workspace_root.as_bytes());
        }
        if let Some((parent, role, id)) = worker {
            field(b"worker");
            field(parent.slug().as_bytes());
            field(role.as_str().as_bytes());
            field(id.as_bytes());
        } else {
            field(b"conversation");
        }
        format!("agd-{}", &hash.finalize().to_hex()[..32])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effector::testing::RecordingEffector;
    use crate::engine::TurnEngineConfig;
    use agd_providers::GenerateOptions;

    #[test]
    fn workers_get_their_own_key_and_explicit_cache_options_win() {
        let dir = tempfile::tempdir().unwrap();
        let db = agd_aex::AexBackend::open(dir.path()).unwrap();
        let scope =
            PromptCacheScope::open(&db, Arc::new(RecordingEffector::new(&[])), false).unwrap();
        let mut cfg = TurnEngineConfig {
            prompt_cache_scope: Some(scope),
            ..Default::default()
        };
        let parent = ShardId::Swarm("release".into());
        let coder = || Some((&parent, AgentRole::Coder, "library"));
        let key = cfg.options_for(None, coder()).prompt_cache_key.unwrap();
        assert_eq!(
            cfg.options_for(None, coder()).prompt_cache_key.as_deref(),
            Some(key.as_str())
        );
        for other in [
            None,
            Some((&parent, AgentRole::Coder, "docs")),
            Some((&parent, AgentRole::Verifier, "library")),
        ] {
            assert_ne!(
                cfg.options_for(None, other).prompt_cache_key.as_deref(),
                Some(key.as_str())
            );
        }
        cfg.generate_options.prompt_cache_key = Some("caller-owned".into());
        assert_eq!(
            cfg.options_for(None, coder()).prompt_cache_key.as_deref(),
            Some("caller-owned")
        );
        let opts = GenerateOptions {
            prompt_cache_key: Some(String::new()),
            ..Default::default()
        };
        assert_eq!(
            cfg.options_for(Some(opts), coder())
                .prompt_cache_key
                .as_deref(),
            Some("")
        );
    }
}
