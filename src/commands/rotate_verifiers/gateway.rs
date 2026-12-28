//! The edge-chain half of a rotation: relay the signed proof to the gateway
//! and name the `SignersRotated` event for the voting verifier.

use alloy::network::TransactionBuilder;
use alloy::primitives::{Address, B256, Bytes};
use alloy::providers::Provider;
use alloy::rpc::types::{Log, TransactionReceipt, TransactionRequest};
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use alloy::sol_types::SolEvent;
use eyre::{Result, WrapErr};

use super::types::Target;
use crate::commands::decode;
use crate::evm::{broadcast_and_log, connect_evm, connect_evm_signed};
use crate::ui;

sol! {
    event SignersRotated(uint256 indexed epoch, bytes32 indexed signersHash, bytes signers);
}

fn relayer() -> Result<PrivateKeySigner> {
    let key = std::env::var("EVM_PRIVATE_KEY")
        .or_else(|_| std::env::var("PRIVATE_KEY"))
        .map_err(|_| eyre::eyre!("set EVM_PRIVATE_KEY to a funded key on the edge chain"))?;
    key.trim()
        .parse()
        .map_err(|_| eyre::eyre!("EVM_PRIVATE_KEY is not a valid private key"))
}

/// Send the signed rotation to the gateway after a y/N review. Returns the
/// message id of its `SignersRotated` event.
pub(super) async fn rotate_signers(target: &Target, execute_data_hex: &str) -> Result<String> {
    let signer = relayer()?;
    let relayer = signer.address();
    let provider = connect_evm_signed(std::slice::from_ref(&target.rpc), signer)?;
    let balance = provider.get_balance(relayer).await?;
    eyre::ensure!(
        !balance.is_zero(),
        "relayer {relayer} has zero balance on {}; fund it for gas",
        target.axelar_id
    );
    let input = alloy::hex::decode(execute_data_hex).wrap_err("proof execute_data is not hex")?;
    approve(target, relayer, &input).await?;
    let tx = TransactionRequest::default()
        .with_to(target.gateway)
        .with_input(Bytes::from(input));
    let pending = provider.send_transaction(tx).await?;
    let receipt = broadcast_and_log(pending, "rotateSigners tx").await?;
    eyre::ensure!(receipt.status(), "rotateSigners reverted");
    message_id(&receipt, target.gateway)
}

/// The message id of a rotation the gateway already executed.
pub(super) async fn rotation_message_id(target: &Target, tx_hash: B256) -> Result<String> {
    let provider = connect_evm(std::slice::from_ref(&target.rpc))?;
    let receipt = provider
        .get_transaction_receipt(tx_hash)
        .await?
        .ok_or_else(|| eyre::eyre!("no receipt for {tx_hash} on {}", target.axelar_id))?;
    eyre::ensure!(receipt.status(), "{tx_hash} reverted");
    message_id(&receipt, target.gateway)
}

fn message_id(receipt: &TransactionReceipt, gateway: Address) -> Result<String> {
    let index = signers_rotated_index(receipt.inner.logs(), gateway).ok_or_else(|| {
        eyre::eyre!(
            "{} has no SignersRotated event from the gateway {gateway}",
            receipt.transaction_hash
        )
    })?;
    Ok(format!("{:#x}-{index}", receipt.transaction_hash))
}

/// Verifiers look the event up by its position among the transaction's logs.
pub(super) fn signers_rotated_index(logs: &[Log], gateway: Address) -> Option<usize> {
    logs.iter().position(|log| {
        log.address() == gateway && log.topic0() == Some(&SignersRotated::SIGNATURE_HASH)
    })
}

/// Show the transaction in full and wait for `y`.
async fn approve(target: &Target, relayer: Address, input: &[u8]) -> Result<()> {
    ui::section("gateway rotateSigners");
    ui::kv("chain", &target.axelar_id);
    ui::address("signer", &relayer.to_string());
    ui::address("to (gateway)", &target.gateway.to_string());
    let calldata_hex = format!("0x{}", alloy::hex::encode(input));
    ui::kv("input", &calldata_hex);
    let _ = decode::run(&calldata_hex);
    eyre::ensure!(
        ui::confirm("Send this transaction?").await,
        "declined; the gateway was not rotated"
    );
    Ok(())
}
