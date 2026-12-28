use std::collections::{BTreeMap, BTreeSet};

use alloy::primitives::{Address, B256};
use cosmrs::crypto::secp256k1::SigningKey;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The amplifier EVM chain whose signer set is rotated.
pub(super) struct Target {
    pub axelar_id: String,
    pub rpc: String,
    pub gateway: Address,
    pub prover: String,
    pub voting_verifier: String,
}

/// What a cosmos transaction against the Axelar hub needs.
pub(super) struct Hub {
    pub lcd: String,
    pub chain_id: String,
    pub fee_denom: String,
    pub gas_price: f64,
    pub service_registry: String,
}

pub(super) struct HubSigner {
    pub key: SigningKey,
    pub address: String,
}

/// Who carries a started rotation to the gateway and back to the prover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Relay {
    /// The network's relayer. The command only starts the rotation and waits.
    Network,
    /// This command, from the given point.
    Manual(Resume),
}

impl Relay {
    /// A resume flag implies a manual relay.
    pub fn from_flags(relay: bool, session: Option<String>, rotation_tx: Option<B256>) -> Self {
        match Resume::from_flags(session, rotation_tx) {
            Resume::Fresh if !relay => Self::Network,
            resume => Self::Manual(resume),
        }
    }
}

/// Where a manual relay picks up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resume {
    /// Ask the prover for a new signing session.
    Fresh,
    /// The rotation proof of this multisig session is relayed.
    Session(String),
    /// The gateway already rotated in this transaction: only verify and confirm.
    RotationTx(B256),
}

impl Resume {
    fn from_flags(session: Option<String>, rotation_tx: Option<B256>) -> Self {
        match (session, rotation_tx) {
            (_, Some(tx)) => Self::RotationTx(tx),
            (Some(session), None) => Self::Session(session),
            (None, None) => Self::Fresh,
        }
    }
}

/// A prover's `current_verifier_set` / `next_verifier_set` answer.
#[derive(Clone, Debug, Deserialize)]
pub(super) struct VerifierSetResponse {
    pub verifier_set: VerifierSet,
}

/// Sent back unchanged to the voting verifier, so it keeps the wire shape.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub(super) struct VerifierSet {
    pub signers: BTreeMap<String, Signer>,
    pub threshold: String,
    pub created_at: u64,
}

impl VerifierSet {
    pub fn addresses(&self) -> BTreeSet<String> {
        self.signers.keys().cloned().collect()
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub(super) struct Signer {
    pub address: String,
    pub weight: String,
    pub pub_key: Value,
}

/// A ServiceRegistry `active_verifiers` entry.
#[derive(Deserialize)]
pub(super) struct ActiveVerifier {
    pub verifier_info: VerifierInfo,
}

#[derive(Deserialize)]
pub(super) struct VerifierInfo {
    pub address: String,
}

/// The voting verifier's answer for a verifier set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum VerificationStatus {
    SucceededOnSourceChain,
    FailedOnSourceChain,
    NotFoundOnSourceChain,
    FailedToVerify,
    InProgress,
    Unknown,
}

/// Verifiers a rotation adds to and drops from the signer set.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct SetChange {
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

impl SetChange {
    pub fn between(current: &BTreeSet<String>, next: &BTreeSet<String>) -> Self {
        Self {
            added: next.difference(current).cloned().collect(),
            removed: current.difference(next).cloned().collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }
}
