//! Stable prompt identities and the quoted context of an addressed response.
use agd_core::backend::ContinuumBackend;
use agd_core::schema::{CoreError, Prop, Result, ShardId, StreamExchange, TaintLevel, keys};
use agd_proto::{ConversationNodeRef, PromptNode};
use chacha20poly1305::aead::rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};

pub(crate) const PENDING_PREFIX: &str = "harness/node-replies/";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct NodeInput {
    pub node: PromptNode,
    pub context: Option<String>,
    #[serde(default)]
    pub question_id: Option<String>,
    pub taint: Option<TaintLevel>,
}

impl NodeInput {
    pub fn new(reply_to: Option<ConversationNodeRef>) -> Self {
        let mut nonce = [0u8; 16];
        OsRng.fill_bytes(&mut nonce);
        let id = u128::from_be_bytes(nonce);
        Self {
            node: PromptNode {
                id: format!("p-{id:032x}"),
                queue_mode: None,
                reply_to,
            },
            context: None,
            question_id: None,
            taint: None,
        }
    }

    pub fn journaled(&self) -> bool {
        self.node.reply_to.is_some() || self.question_id.is_some()
    }

    pub fn pending_key(&self) -> String {
        format!("{PENDING_PREFIX}{}", self.node.id)
    }
}

pub(crate) fn exchanges(backend: &impl ContinuumBackend) -> Result<Vec<StreamExchange>> {
    let facts = backend.list_prefix(&ShardId::Continuum, "stream/", usize::MAX)?;
    let mut exchanges = Vec::new();
    for fact in facts {
        if fact.prop != Prop::Json || keys::parse_stream(&fact.key).is_none() {
            continue;
        }
        let ex: StreamExchange = serde_json::from_slice(&fact.value).map_err(|e| {
            CoreError::Backend(format!("corrupt stream exchange '{}': {e}", fact.key))
        })?;
        exchanges.push(ex);
    }
    exchanges.sort_by_key(|ex| ex.seq);
    Ok(exchanges)
}
