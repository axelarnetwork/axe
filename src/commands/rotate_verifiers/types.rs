use std::collections::BTreeMap;
use std::fmt;
use std::num::ParseIntError;
use std::str::FromStr;

use alloy::primitives::{Address, B256};
use cosmrs::crypto::secp256k1::SigningKey;
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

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
    pub multisig: String,
}

/// What `update_verifier_set` does when it is sent.
#[derive(Clone, Copy)]
pub(super) struct Start {
    /// The prover already holds a pending set, so this only re-signs it.
    pub resume_pending: bool,
}

/// A multisig signing session on the Axelar hub.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionId(u64);

impl FromStr for SessionId {
    type Err = ParseIntError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value.parse().map(Self)
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// The gateway's `SignersRotated` event, as verifiers look it up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MessageId {
    pub tx_hash: B256,
    pub log_index: usize,
}

impl fmt::Display for MessageId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:#x}-{}", self.tx_hash, self.log_index)
    }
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
    pub fn from_flags(relay: bool, session: Option<SessionId>, rotation_tx: Option<B256>) -> Self {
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
    Session(SessionId),
    /// The gateway already rotated in this transaction: only verify and confirm.
    RotationTx(B256),
}

impl Resume {
    fn from_flags(session: Option<SessionId>, rotation_tx: Option<B256>) -> Self {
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

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub(super) struct Signer {
    pub address: String,
    pub weight: String,
    pub pub_key: PubKey,
}

/// A verifier's key as the multisig registers it, hex encoded.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PubKey {
    Ecdsa(String),
    Ed25519(String),
}

/// A prover's `proof` answer for a signing session.
#[derive(Debug, Deserialize)]
pub(super) struct ProofResponse {
    pub payload: ProofPayload,
    pub status: ProofStatus,
}

/// What a signing session signs.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ProofPayload {
    Messages(IgnoredAny),
    VerifierSet(VerifierSet),
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ProofStatus {
    Pending,
    Completed { execute_data: String },
}

/// A ServiceRegistry `active_verifiers` entry.
#[derive(Deserialize)]
pub(super) struct ActiveVerifier {
    pub verifier_info: VerifierInfo,
    pub weight: String,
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

/// Verifiers a rotation adds to, drops from and re-registers in the signer set.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct SetChange {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    /// Still a signer, with a new public key or weight.
    pub changed: Vec<String>,
}

impl SetChange {
    pub fn between(current: &BTreeMap<String, Signer>, next: &BTreeMap<String, Signer>) -> Self {
        let missing_from = |other: &BTreeMap<String, Signer>,
                            signers: &BTreeMap<String, Signer>| {
            signers
                .keys()
                .filter(|address| !other.contains_key(*address))
                .cloned()
                .collect()
        };
        Self {
            added: missing_from(current, next),
            removed: missing_from(next, current),
            changed: next
                .iter()
                .filter(|(address, signer)| current.get(*address).is_some_and(|old| old != *signer))
                .map(|(address, _)| address.clone())
                .collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }
}
