//! `axe rotate-verifiers`: bring an amplifier EVM chain's signer set in line
//! with the active verifiers. Without `--apply` it only reports. With it, the
//! prover admin starts the rotation and the command waits for the network's
//! relayer to rotate the gateway and confirm it on the prover.
//!
//! Where no relayer does that, `--relay` sends the gateway transaction, the
//! verifier poll and the confirmation from here. An interrupted relay resumes
//! with `--session` (proof signed, gateway not rotated) or `--rotation-tx`
//! (gateway rotated, not confirmed).

mod gateway;
mod prover;
mod types;

#[cfg(test)]
mod tests;

use std::str::FromStr;

use alloy::primitives::Address;
use eyre::{Result, WrapErr};

use types::{
    Hub, HubSigner, MessageId, Resume, SetChange, Start, Target, VerificationStatus, VerifierSet,
};
pub use types::{Relay, SessionId};

use crate::config::{AxelarChainContract, AxelarGlobalContract, ChainContract, ChainsConfig};
use crate::config_source;
use crate::types::Network;
use crate::ui;

pub async fn run(network: Network, chains: &[String], apply: bool, relay: Relay) -> Result<()> {
    if apply {
        ui::require_interactive("axe rotate-verifiers --apply")?;
    }
    eyre::ensure!(
        matches!(relay, Relay::Network | Relay::Manual(Resume::Fresh)) || chains.len() == 1,
        "--session and --rotation-tx resume one chain; pass a single chain"
    );
    let config_path = config_source::resolve(network, None).await?.into_path();
    let config = ChainsConfig::load(&config_path).await?;
    let hub = resolve_hub(&config)?;
    let mut failed = Vec::new();
    for chain in chains {
        ui::section(&format!("verifier rotation: {chain} on {network}"));
        if let Err(error) = rotate_chain(&config, &hub, chain, apply, &relay).await {
            ui::error(&format!("{chain}: {error:#}"));
            failed.push(chain.as_str());
        }
    }
    eyre::ensure!(
        failed.is_empty(),
        "rotation did not complete on: {}",
        failed.join(", ")
    );
    Ok(())
}

async fn rotate_chain(
    config: &ChainsConfig,
    hub: &Hub,
    chain: &str,
    apply: bool,
    relay: &Relay,
) -> Result<()> {
    let target = resolve_target(config, chain)?;
    rotate(hub, &target, apply, relay).await
}

async fn rotate(hub: &Hub, target: &Target, apply: bool, relay: &Relay) -> Result<()> {
    let current = prover::current_set(hub, target).await?;
    let pending = prover::pending_set(hub, target).await?;
    let expected = match &pending {
        Some(pending) => pending.signers.clone(),
        None => prover::expected_signers(hub, target).await?,
    };
    let change = SetChange::between(&current.signers, &expected);
    report(&current, pending.is_some(), &change);
    if pending.is_none() && change.is_empty() {
        ui::success("signer set already matches the active verifiers");
        return Ok(());
    }
    if !apply {
        ui::info(&format!(
            "rerun with --apply ({} must be the prover admin)",
            prover::SIGNER_ENV
        ));
        return Ok(());
    }

    let signer = prover::load_signer()?;
    let start = Start {
        resume_pending: pending.is_some(),
    };
    let confirmed = match relay {
        Relay::Network => rotate_through_relayer(hub, &signer, target, &current, start).await?,
        Relay::Manual(resume) => rotate_by_hand(hub, &signer, target, resume, start).await?,
    };
    ui::success(&format!(
        "{} now has {} signers, threshold {}",
        target.axelar_id,
        confirmed.signers.len(),
        confirmed.threshold
    ));
    Ok(())
}

/// Start the rotation and let the network's relayer rotate the gateway and
/// confirm it on the prover.
async fn rotate_through_relayer(
    hub: &Hub,
    signer: &HubSigner,
    target: &Target,
    previous: &VerifierSet,
    start: Start,
) -> Result<VerifierSet> {
    let session = start_rotation(hub, signer, target, start).await?;
    prover::wait_for_confirmation(hub, target, previous)
        .await?
        .ok_or_else(|| {
            eyre::eyre!(
                "the rotation is not confirmed after 35 minutes. The relayer may still be \
                 waiting for the gateway transaction to finalize: rerun without --apply to \
                 check. If the gateway never rotated, relay session {session} with \
                 --apply --session {session}. If it rotated but the prover stays pending, \
                 finish with --apply --rotation-tx <gateway tx>"
            )
        })
}

/// Relay the rotation to the gateway, start the verifier poll and confirm.
async fn rotate_by_hand(
    hub: &Hub,
    signer: &HubSigner,
    target: &Target,
    resume: &Resume,
    start: Start,
) -> Result<VerifierSet> {
    let message_id = rotate_gateway(hub, signer, target, resume, start).await?;
    let next = prover::pending_set(hub, target)
        .await?
        .ok_or_else(|| eyre::eyre!("the prover holds no pending verifier set"))?;
    verify_and_confirm(hub, signer, target, message_id, &next)
        .await
        .wrap_err_with(|| {
            format!(
                "the gateway rotated but the prover is not confirmed; finish with \
                 --apply --rotation-tx {:#x}",
                message_id.tx_hash
            )
        })?;
    let confirmed = prover::current_set(hub, target).await?;
    eyre::ensure!(
        confirmed == next,
        "confirm_verifier_set landed but the prover's current set is not the rotated one"
    );
    Ok(confirmed)
}

async fn verify_and_confirm(
    hub: &Hub,
    signer: &HubSigner,
    target: &Target,
    message_id: MessageId,
    next: &VerifierSet,
) -> Result<()> {
    if prover::verification_status(hub, target, next).await?
        != VerificationStatus::SucceededOnSourceChain
    {
        prover::verify_rotation(hub, signer, target, message_id, next).await?;
    }
    prover::confirm_rotation(hub, signer, target).await
}

/// Rotate the gateway's signers, or find the rotation it already executed.
/// Returns the message id verifiers vote on, once the transaction is final.
async fn rotate_gateway(
    hub: &Hub,
    signer: &HubSigner,
    target: &Target,
    resume: &Resume,
    start: Start,
) -> Result<MessageId> {
    let session = match resume {
        Resume::RotationTx(tx_hash) => return gateway::rotation_message_id(target, *tx_hash).await,
        Resume::Session(session) => *session,
        Resume::Fresh => start_rotation(hub, signer, target, start).await?,
    };
    let pending = prover::pending_set(hub, target)
        .await?
        .ok_or_else(|| eyre::eyre!("the prover holds no pending verifier set to relay"))?;
    let execute_data = prover::signed_rotation(hub, target, session, &pending).await?;
    gateway::rotate_signers(target, &execute_data).await
}

/// `update_verifier_set` after a y/N. Returns the session that signs the set.
async fn start_rotation(
    hub: &Hub,
    signer: &HubSigner,
    target: &Target,
    start: Start,
) -> Result<SessionId> {
    approve_start(signer, target, start).await?;
    prover::start_rotation(hub, signer, target).await
}

fn resolve_hub(config: &ChainsConfig) -> Result<Hub> {
    let (lcd, chain_id, fee_denom, gas_price) = config.axelar.cosmos_tx_params()?;
    let service_registry = config
        .axelar
        .global_contract_address(AxelarGlobalContract::ServiceRegistry)?
        .to_string();
    let multisig = config
        .axelar
        .global_contract_address(AxelarGlobalContract::Multisig)?
        .to_string();
    Ok(Hub {
        lcd,
        chain_id,
        fee_denom,
        gas_price,
        service_registry,
        multisig,
    })
}

/// The chain's gateway, prover and voting verifier, by config key or axelar ID.
fn resolve_target(config: &ChainsConfig, chain: &str) -> Result<Target> {
    let (key, cfg) = config
        .chains
        .iter()
        .find(|(key, cfg)| {
            key.eq_ignore_ascii_case(chain) || cfg.axelar_id_or(key).eq_ignore_ascii_case(chain)
        })
        .ok_or_else(|| eyre::eyre!("'{chain}' is not in the chains config"))?;
    eyre::ensure!(
        cfg.chain_type.as_deref() == Some("evm"),
        "'{chain}' is not an EVM chain; axe rotate-verifiers relays to EVM gateways only"
    );
    let axelar_id = cfg.axelar_id_or(key);
    let rpc = cfg
        .rpc
        .clone()
        .ok_or_else(|| eyre::eyre!("no rpc for '{chain}' in config"))?;
    let gateway = cfg.contract_address(ChainContract::AxelarGateway, &axelar_id)?;
    let gateway = Address::from_str(gateway).wrap_err("invalid gateway address in config")?;
    let prover = config
        .axelar
        .contract_address(AxelarChainContract::MultisigProver, &axelar_id)
        .wrap_err_with(|| format!("'{chain}' is not an amplifier chain"))?
        .to_string();
    let voting_verifier = config
        .axelar
        .contract_address(AxelarChainContract::VotingVerifier, &axelar_id)?
        .to_string();
    Ok(Target {
        axelar_id,
        rpc,
        gateway,
        prover,
        voting_verifier,
    })
}

fn report(current: &VerifierSet, pending: bool, change: &SetChange) {
    ui::kv(
        "current set",
        &format!(
            "{} signers, threshold {}",
            current.signers.len(),
            current.threshold
        ),
    );
    ui::kv(
        "rotation",
        if pending {
            "pending on the prover, not confirmed"
        } else {
            "none pending; comparing with the active verifiers"
        },
    );
    for address in &change.added {
        ui::kv("add", address);
    }
    for address in &change.removed {
        ui::kv("remove", address);
    }
    for address in &change.changed {
        ui::kv("new key or weight", address);
    }
}

/// Show the prover transaction and wait for `y`.
async fn approve_start(signer: &HubSigner, target: &Target, start: Start) -> Result<()> {
    ui::section("prover update_verifier_set");
    ui::kv("chain", &target.axelar_id);
    ui::address("signer (prover admin)", &signer.address);
    ui::address("to (MultisigProver)", &target.prover);
    ui::kv("msg", "\"update_verifier_set\"");
    if start.resume_pending {
        ui::warn(
            "a rotation is already pending: this opens a new signing session for the same \
             set. To relay a session that is already signed, use --session instead",
        );
    }
    ui::warn("the new set signs every later proof: check the added verifiers are live first");
    eyre::ensure!(
        ui::confirm("Start the rotation?").await,
        "declined; nothing was sent"
    );
    Ok(())
}
