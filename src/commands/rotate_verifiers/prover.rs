//! The Axelar-hub half of a rotation: prover and voting-verifier queries and
//! the three cosmos transactions.

use std::collections::BTreeMap;

use eyre::{Result, WrapErr};
use futures::{StreamExt, TryStreamExt, stream};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::types::{
    ActiveVerifier, Hub, HubSigner, MessageId, ProofPayload, ProofResponse, ProofStatus, PubKey,
    SessionId, Signer, Target, VerificationStatus, VerifierSet, VerifierSetResponse,
};
use crate::commands::test_helpers::{extract_event_attr, wait_for_proof};
use crate::cosmos::{
    build_execute_msg_any, derive_axelar_wallet, lcd_cosmwasm_smart_query,
    lcd_cosmwasm_smart_query_typed, sign_and_broadcast_cosmos_tx,
};
use crate::timing::{AMPLIFIER_POLL_ATTEMPTS_10MIN, AMPLIFIER_POLL_INTERVAL};
use crate::ui;

pub(super) const SIGNER_ENV: &str = "MULTISIG_PROVER_MNEMONIC";

/// The amplifier service name on stagenet, testnet and mainnet.
const SERVICE_NAME: &str = "amplifier";

/// Polls of the relayer wait: 35 minutes, past the finality of the slowest
/// chain seen so far (about 30 minutes on Robinhood).
const RELAYER_WAIT_ATTEMPTS: usize = 420;

/// Multisig public-key lookups in flight at once.
const KEY_QUERY_CONCURRENCY: usize = 8;

/// The prover's refusal when the change is within its diff threshold.
const SET_UNCHANGED: &str = "verifier set has not changed sufficiently";

pub(super) fn load_signer() -> Result<HubSigner> {
    let mnemonic = std::env::var(SIGNER_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| eyre::eyre!("set {SIGNER_ENV} to the prover admin's mnemonic"))?;
    let (key, address) = derive_axelar_wallet(&mnemonic)
        .map_err(|_| eyre::eyre!("invalid mnemonic in {SIGNER_ENV}"))?;
    Ok(HubSigner { key, address })
}

async fn query<T: DeserializeOwned>(hub: &Hub, contract: &str, msg: &Value) -> Result<T> {
    let data = lcd_cosmwasm_smart_query(&hub.lcd, contract, msg).await?;
    serde_json::from_value(data).wrap_err_with(|| format!("unexpected answer to {msg}"))
}

pub(super) async fn current_set(hub: &Hub, target: &Target) -> Result<VerifierSet> {
    let response: Option<VerifierSetResponse> =
        query(hub, &target.prover, &json!("current_verifier_set")).await?;
    response
        .map(|response| response.verifier_set)
        .ok_or_else(|| eyre::eyre!("{} has no verifier set yet", target.axelar_id))
}

pub(super) async fn pending_set(hub: &Hub, target: &Target) -> Result<Option<VerifierSet>> {
    let response: Option<VerifierSetResponse> =
        query(hub, &target.prover, &json!("next_verifier_set")).await?;
    Ok(response.map(|response| response.verifier_set))
}

/// The signers the prover would build now: the verifiers the ServiceRegistry
/// counts as active for the chain that registered a key with the multisig.
pub(super) async fn expected_signers(
    hub: &Hub,
    target: &Target,
) -> Result<BTreeMap<String, Signer>> {
    let msg = json!({
        "active_verifiers": { "service_name": SERVICE_NAME, "chain_name": target.axelar_id }
    });
    let active: Vec<ActiveVerifier> = query(hub, &hub.service_registry, &msg).await?;
    let signers: Vec<Option<Signer>> = stream::iter(active)
        .map(|verifier| signer_of(hub, verifier))
        .buffered(KEY_QUERY_CONCURRENCY)
        .try_collect()
        .await?;
    Ok(signers
        .into_iter()
        .flatten()
        .map(|signer| (signer.address.clone(), signer))
        .collect())
}

/// `None` for a verifier the prover skips: it has no key in the multisig.
async fn signer_of(hub: &Hub, verifier: ActiveVerifier) -> Result<Option<Signer>> {
    let address = verifier.verifier_info.address;
    Ok(registered_key(hub, &address).await?.map(|pub_key| Signer {
        address,
        weight: verifier.weight,
        pub_key,
    }))
}

/// EVM gateways verify ECDSA signatures, so that is the key the prover reads.
async fn registered_key(hub: &Hub, verifier: &str) -> Result<Option<PubKey>> {
    let msg = json!({ "public_key": { "verifier_address": verifier, "key_type": "ecdsa" } });
    match lcd_cosmwasm_smart_query_typed(&hub.lcd, &hub.multisig, &msg).await {
        Ok(key) => serde_json::from_value(key)
            .map(Some)
            .wrap_err_with(|| format!("unexpected public key for {verifier}")),
        Err(error) if error.contract_error_body().is_some_and(is_missing_key) => Ok(None),
        Err(error) => {
            Err(eyre::Report::new(error).wrap_err(format!("public key query for {verifier}")))
        }
    }
}

/// The multisig answers a verifier without a key with a storage `NotFound`
/// on its public-key map. The LCD error body is cut before the words "not
/// found", so the key type it names is what identifies it.
pub(super) fn is_missing_key(error_body: &str) -> bool {
    error_body.contains("hex_binary::HexBinary; key:")
}

async fn execute(hub: &Hub, signer: &HubSigner, contract: &str, msg: &Value) -> Result<Value> {
    let any = build_execute_msg_any(&signer.address, contract, msg)?;
    sign_and_broadcast_cosmos_tx(
        &signer.key,
        &signer.address,
        &hub.lcd,
        &hub.chain_id,
        &hub.fee_denom,
        hub.gas_price,
        vec![any],
    )
    .await
}

/// `update_verifier_set` on the prover. Returns the multisig session that
/// signs the rotation.
pub(super) async fn start_rotation(
    hub: &Hub,
    signer: &HubSigner,
    target: &Target,
) -> Result<SessionId> {
    let response = execute(hub, signer, &target.prover, &json!("update_verifier_set"))
        .await
        .map_err(explain_unchanged)?;
    let session: SessionId = extract_event_attr(&response, "multisig_session_id")?
        .parse()
        .wrap_err("multisig_session_id is not a number")?;
    ui::kv("multisig session", &session.to_string());
    Ok(session)
}

fn explain_unchanged(error: eyre::Report) -> eyre::Report {
    if format!("{error:#}").contains(SET_UNCHANGED) {
        return error.wrap_err(
            "the prover keeps its current set: the change is within its \
             verifier_set_diff_threshold and the threshold is the same",
        );
    }
    error
}

/// Wait for a relayer to finish the rotation: the pending set is gone and the
/// current set changed. `None` when that did not happen in 35 minutes. A
/// failed query is one missed poll, not the end of the wait.
pub(super) async fn wait_for_confirmation(
    hub: &Hub,
    target: &Target,
    previous: &VerifierSet,
) -> Result<Option<VerifierSet>> {
    let spinner = ui::wait_spinner("Waiting for the relayer to rotate the gateway and confirm...");
    for _ in 0..RELAYER_WAIT_ATTEMPTS {
        tokio::time::sleep(AMPLIFIER_POLL_INTERVAL).await;
        match confirmed_set(hub, target, previous).await {
            Ok(Some(confirmed)) => {
                spinner.finish_and_clear();
                return Ok(Some(confirmed));
            }
            Ok(None) => {}
            Err(_) => spinner.set_message("Waiting for the relayer (last hub query failed)..."),
        }
    }
    spinner.finish_and_clear();
    Ok(None)
}

async fn confirmed_set(
    hub: &Hub,
    target: &Target,
    previous: &VerifierSet,
) -> Result<Option<VerifierSet>> {
    if pending_set(hub, target).await?.is_some() {
        return Ok(None);
    }
    let current = current_set(hub, target).await?;
    Ok((current != *previous).then_some(current))
}

/// The gateway calldata of a signing session, once the current set signed it.
/// Refuses a session that signs anything but the prover's pending set.
pub(super) async fn signed_rotation(
    hub: &Hub,
    target: &Target,
    session: SessionId,
    pending: &VerifierSet,
) -> Result<String> {
    let proof = wait_for_proof(&hub.lcd, &target.prover, &session.to_string()).await?;
    let proof: ProofResponse = serde_json::from_value(proof)
        .wrap_err_with(|| format!("unexpected proof for session {session}"))?;
    eyre::ensure!(
        matches!(&proof.payload, ProofPayload::VerifierSet(signed) if signed == pending),
        "session {session} does not sign the prover's pending verifier set; nothing was sent"
    );
    match proof.status {
        ProofStatus::Completed { execute_data } => Ok(execute_data),
        ProofStatus::Pending => Err(eyre::eyre!("session {session} is not signed yet")),
    }
}

/// Start the voting-verifier poll on the gateway's rotation and wait for it.
pub(super) async fn verify_rotation(
    hub: &Hub,
    signer: &HubSigner,
    target: &Target,
    message_id: MessageId,
    next: &VerifierSet,
) -> Result<()> {
    let msg = json!({
        "verify_verifier_set": {
            "message_id": message_id.to_string(),
            "new_verifier_set": next
        }
    });
    execute(hub, signer, &target.voting_verifier, &msg).await?;
    let status = wait_for_verification(hub, target, next).await?;
    eyre::ensure!(
        status == VerificationStatus::SucceededOnSourceChain,
        "verifiers did not confirm the rotation {message_id}: {status:?}"
    );
    ui::success("verifiers confirmed the rotation");
    Ok(())
}

pub(super) async fn verification_status(
    hub: &Hub,
    target: &Target,
    set: &VerifierSet,
) -> Result<VerificationStatus> {
    let msg = json!({ "verifier_set_status": set });
    query(hub, &target.voting_verifier, &msg).await
}

/// The poll's result. Right after `verify_verifier_set` a lagging node can
/// still answer `Unknown`, so that counts as not decided yet, like a failed
/// query.
async fn wait_for_verification(
    hub: &Hub,
    target: &Target,
    next: &VerifierSet,
) -> Result<VerificationStatus> {
    let spinner = ui::wait_spinner("Waiting for verifier votes...");
    let mut last_error = None;
    for _ in 0..AMPLIFIER_POLL_ATTEMPTS_10MIN {
        tokio::time::sleep(AMPLIFIER_POLL_INTERVAL).await;
        match verification_status(hub, target, next).await {
            Ok(VerificationStatus::InProgress | VerificationStatus::Unknown) => {}
            Ok(status) => {
                spinner.finish_and_clear();
                return Ok(status);
            }
            Err(error) => last_error = Some(error),
        }
    }
    spinner.finish_and_clear();
    let timed_out = "the rotation poll has no result after 10 minutes";
    Err(match last_error {
        Some(error) => error.wrap_err(timed_out),
        None => eyre::eyre!(timed_out),
    })
}

/// `confirm_verifier_set` on the prover: the pending set becomes current.
pub(super) async fn confirm_rotation(hub: &Hub, signer: &HubSigner, target: &Target) -> Result<()> {
    execute(hub, signer, &target.prover, &json!("confirm_verifier_set")).await?;
    Ok(())
}
