//! The Axelar-hub half of a rotation: prover and voting-verifier queries and
//! the three cosmos transactions.

use std::collections::BTreeSet;

use eyre::{Result, WrapErr};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::types::{
    ActiveVerifier, Hub, HubSigner, Target, VerificationStatus, VerifierSet, VerifierSetResponse,
};
use crate::commands::test_helpers::{extract_event_attr, wait_for_proof};
use crate::cosmos::{
    build_execute_msg_any, derive_axelar_wallet, lcd_cosmwasm_smart_query,
    sign_and_broadcast_cosmos_tx,
};
use crate::timing::{AMPLIFIER_POLL_ATTEMPTS_10MIN, AMPLIFIER_POLL_INTERVAL};
use crate::ui;

pub(super) const SIGNER_ENV: &str = "MULTISIG_PROVER_MNEMONIC";

/// The amplifier service name on stagenet, testnet and mainnet.
const SERVICE_NAME: &str = "amplifier";

/// Polls of the relayer wait: 35 minutes, past the finality of the slowest
/// chain seen so far (about 30 minutes on Robinhood).
const RELAYER_WAIT_ATTEMPTS: usize = 420;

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

/// The verifiers the ServiceRegistry counts as active for the chain. The
/// prover additionally drops any without a registered public key.
pub(super) async fn active_verifiers(hub: &Hub, target: &Target) -> Result<BTreeSet<String>> {
    let msg = json!({
        "active_verifiers": { "service_name": SERVICE_NAME, "chain_name": target.axelar_id }
    });
    let active: Vec<ActiveVerifier> = query(hub, &hub.service_registry, &msg).await?;
    Ok(active
        .into_iter()
        .map(|verifier| verifier.verifier_info.address)
        .collect())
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
) -> Result<String> {
    let response = execute(hub, signer, &target.prover, &json!("update_verifier_set")).await?;
    let session = extract_event_attr(&response, "multisig_session_id")?;
    ui::kv("multisig session", &session);
    Ok(session)
}

/// Wait for a relayer to finish the rotation: the pending set is gone and the
/// current set changed. `None` when that did not happen in 35 minutes.
pub(super) async fn wait_for_confirmation(
    hub: &Hub,
    target: &Target,
    previous: &VerifierSet,
) -> Result<Option<VerifierSet>> {
    let spinner = ui::wait_spinner("Waiting for the relayer to rotate the gateway and confirm...");
    for _ in 0..RELAYER_WAIT_ATTEMPTS {
        tokio::time::sleep(AMPLIFIER_POLL_INTERVAL).await;
        if pending_set(hub, target).await?.is_some() {
            continue;
        }
        let current = current_set(hub, target).await?;
        if current != *previous {
            spinner.finish_and_clear();
            return Ok(Some(current));
        }
    }
    spinner.finish_and_clear();
    Ok(None)
}

/// The gateway calldata of a signing session, once the current set signed it.
pub(super) async fn signed_rotation(hub: &Hub, target: &Target, session: &str) -> Result<String> {
    let proof = wait_for_proof(&hub.lcd, &target.prover, session).await?;
    proof
        .pointer("/status/completed/execute_data")
        .and_then(Value::as_str)
        .map(String::from)
        .ok_or_else(|| eyre::eyre!("no execute_data in the proof of session {session}"))
}

/// Start the voting-verifier poll on the gateway's rotation and wait for it.
pub(super) async fn verify_rotation(
    hub: &Hub,
    signer: &HubSigner,
    target: &Target,
    message_id: &str,
    next: &VerifierSet,
) -> Result<()> {
    let msg = json!({
        "verify_verifier_set": { "message_id": message_id, "new_verifier_set": next }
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

async fn wait_for_verification(
    hub: &Hub,
    target: &Target,
    next: &VerifierSet,
) -> Result<VerificationStatus> {
    let spinner = ui::wait_spinner("Waiting for verifier votes...");
    for _ in 0..AMPLIFIER_POLL_ATTEMPTS_10MIN {
        let status = verification_status(hub, target, next).await?;
        if status != VerificationStatus::InProgress {
            spinner.finish_and_clear();
            return Ok(status);
        }
        tokio::time::sleep(AMPLIFIER_POLL_INTERVAL).await;
    }
    spinner.finish_and_clear();
    Err(eyre::eyre!(
        "the rotation poll is still in progress after 10 minutes"
    ))
}

/// `confirm_verifier_set` on the prover: the pending set becomes current.
pub(super) async fn confirm_rotation(hub: &Hub, signer: &HubSigner, target: &Target) -> Result<()> {
    execute(hub, signer, &target.prover, &json!("confirm_verifier_set")).await?;
    Ok(())
}
