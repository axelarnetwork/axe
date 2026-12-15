//! Destination capabilities for GMP polling.

use futures::stream::iter;
use solana_client::rpc_client::RpcClient;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio::task;

use alloy::providers::Provider;
use eyre::{Result, WrapErr};
use futures::StreamExt;

use super::required_payload_hash;
use crate::commands::load_test::verify::PendingTx;
use crate::commands::load_test::verify::checks::{
    batch_check_solana_incoming_messages, check_evm_command_executed,
    check_evm_is_message_approved, check_evm_is_message_executed,
};
use crate::commands::load_test::verify::legacy;
use crate::commands::load_test::verify::state::Phase;
use crate::evm::AxelarAmplifierGateway;
use crate::stellar::{MessageApprovalQuery, StellarClient};
use crate::sui::SuiClient;
use crate::types::Network;
use crate::ui;

/// Typed result of one destination-chain observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::commands::load_test::verify) enum DestinationStatus {
    Pending,
    Approved { command_id: Option<[u8; 32]> },
    Executed { command_id: Option<[u8; 32]> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::commands::load_test::verify) struct DestinationObservation {
    pub(in crate::commands::load_test::verify) index: usize,
    pub(in crate::commands::load_test::verify) status: DestinationStatus,
}

pub(in crate::commands::load_test::verify) type DestinationCheckFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<DestinationObservation>>> + Send + 'a>>;

/// Chain-specific capability required by the shared GMP polling loop.
pub(in crate::commands::load_test::verify) trait DestinationVerifier {
    fn approval_label(&self) -> &str;
    fn execution_label(&self) -> &str;

    /// Whether this destination needs `PendingTx::contract_addr` backfilled
    /// from the route.  Streaming senders cannot populate it themselves, so
    /// the pipeline parses the address from its typed arguments and fills in
    /// any `Address::ZERO` it receives.
    fn needs_contract_address(&self) -> bool {
        false
    }

    fn check<'a>(
        &'a self,
        source_chain: &'a str,
        txs: &'a [PendingTx],
        indices: &'a [usize],
    ) -> DestinationCheckFuture<'a>;
}

/// EVM destination adapter. Amplifier and legacy gateways expose different
/// approval APIs, but both satisfy the same destination verification
/// capability.
pub(in crate::commands::load_test::verify) enum EvmDestinationVerifier<'a, P: Provider> {
    Amplifier {
        gw_contract: &'a AxelarAmplifierGateway::AxelarAmplifierGatewayInstance<&'a P>,
        /// When true, only conclude execution after the approval has actually
        /// been observed (`isMessageApproved == true`) at least once. The
        /// amplifier fast-path otherwise reads an unapproved result as
        /// "approved+executed between polls" — valid only once the message is
        /// known to be en route (it passed the `routed` phase). A
        /// consensus→amplifier route enters the Approved phase immediately, so
        /// it must observe the real approval or it would false-positive on the
        /// first poll.
        require_observed_approval: bool,
    },
    /// Legacy (consensus) EVM destination — verified via the old
    /// `AxelarGateway`: locate the emitted `ContractCallApproved` (authoritative
    /// `commandId`) then confirm `isCommandExecuted`. `from_block` bounds the
    /// approval-event scan to blocks produced since verification started.
    /// `match_by_payload` selects how the approval log is matched: an EVM source
    /// pins it with the exact `sourceTxHash` (precise); a non-EVM source has no
    /// EVM tx hash, so it matches on the (unique) `payloadHash` + dest address.
    Legacy {
        gw_contract: &'a AxelarAmplifierGateway::AxelarAmplifierGatewayInstance<&'a P>,
        from_block: u64,
        match_by_payload: bool,
    },
}

async fn check_evm_amplifier_destination<P: Provider>(
    gw_contract: &AxelarAmplifierGateway::AxelarAmplifierGatewayInstance<&P>,
    require_observed_approval: bool,
    source_chain: &str,
    txs: &[PendingTx],
    indices: &[usize],
) -> Result<Vec<DestinationObservation>> {
    let mut futures = Vec::with_capacity(indices.len());
    for &index in indices {
        let Some(phase) = txs[index].phase() else {
            continue;
        };
        let message_id = txs[index].message_id.clone();
        let source_address = txs[index].source_address.clone();
        let contract_address = txs[index].contract_addr;
        let payload_hash = required_payload_hash(&txs[index])?;
        futures.push(async move {
            let approved = check_evm_is_message_approved(
                gw_contract,
                source_chain,
                &message_id,
                &source_address,
                contract_address,
                payload_hash,
            )
            .await?;
            let executed =
                check_evm_is_message_executed(gw_contract, source_chain, &message_id).await?;
            let status = match phase {
                Phase::Approved if executed => DestinationStatus::Executed { command_id: None },
                Phase::Approved if approved => DestinationStatus::Approved { command_id: None },
                Phase::Approved if !require_observed_approval => {
                    DestinationStatus::Executed { command_id: None }
                }
                Phase::Executed if !approved => DestinationStatus::Executed { command_id: None },
                _ => DestinationStatus::Pending,
            };
            Ok(DestinationObservation { index, status })
        });
    }
    let results: Vec<Result<_>> = iter(futures).buffer_unordered(20).collect().await;
    let mut observations = Vec::with_capacity(results.len());
    for result in results {
        match result {
            Ok(observation) => observations.push(observation),
            Err(error) => ui::warn(&format!(
                "destination check RPC error (keeping in-flight for GMP-API recheck): {error}"
            )),
        }
    }
    Ok(observations)
}

async fn legacy_approval_status<P: Provider>(
    gw_contract: &AxelarAmplifierGateway::AxelarAmplifierGatewayInstance<&P>,
    tx: &PendingTx,
    from_block: u64,
    match_by_payload: bool,
) -> Result<DestinationStatus> {
    let payload_hash = required_payload_hash(tx)?;
    let found = if match_by_payload {
        legacy::find_contract_call_approved_by_payload(
            gw_contract.provider(),
            *gw_contract.address(),
            tx.contract_addr,
            payload_hash,
            from_block,
        )
        .await?
    } else {
        let source_tx_hash = legacy::source_tx_hash_from_message_id(&tx.message_id)?;
        legacy::find_contract_call_approved(
            gw_contract.provider(),
            *gw_contract.address(),
            tx.contract_addr,
            payload_hash,
            source_tx_hash,
            from_block,
        )
        .await?
    };
    let Some(command_id) = found else {
        return Ok(DestinationStatus::Pending);
    };
    if check_evm_command_executed(gw_contract, command_id.into()).await? {
        Ok(DestinationStatus::Executed {
            command_id: Some(command_id),
        })
    } else {
        Ok(DestinationStatus::Approved {
            command_id: Some(command_id),
        })
    }
}

async fn check_evm_legacy_destination<P: Provider>(
    gw_contract: &AxelarAmplifierGateway::AxelarAmplifierGatewayInstance<&P>,
    from_block: u64,
    match_by_payload: bool,
    txs: &[PendingTx],
    indices: &[usize],
) -> Result<Vec<DestinationObservation>> {
    let mut observations = Vec::with_capacity(indices.len());
    for &index in indices {
        let tx = &txs[index];
        // Per-tx tolerance: a destination-RPC failure on one poll cycle must
        // not abort the whole run — report Pending and let the next cycle (or
        // the GMP-API recheck after the inactivity timeout) resolve it.
        let status = match legacy_tx_status(gw_contract, tx, from_block, match_by_payload).await {
            Ok(status) => status,
            Err(error) => {
                ui::warn(&format!(
                    "legacy destination check failed for {} (keeping in-flight): {error}",
                    tx.message_id
                ));
                DestinationStatus::Pending
            }
        };
        observations.push(DestinationObservation { index, status });
    }
    Ok(observations)
}

/// Status of one legacy-destination tx for this poll cycle.
async fn legacy_tx_status<P: Provider>(
    gw_contract: &AxelarAmplifierGateway::AxelarAmplifierGatewayInstance<&P>,
    tx: &PendingTx,
    from_block: u64,
    match_by_payload: bool,
) -> Result<DestinationStatus> {
    Ok(match tx.phase() {
        Some(Phase::Approved) => {
            legacy_approval_status(gw_contract, tx, from_block, match_by_payload).await?
        }
        Some(Phase::Executed) => {
            let command_id = tx.command_id().ok_or_else(|| {
                eyre::eyre!(
                    "legacy tx {} in Executed phase without a commandId",
                    tx.message_id
                )
            })?;
            if check_evm_command_executed(gw_contract, command_id.into()).await? {
                DestinationStatus::Executed {
                    command_id: Some(command_id),
                }
            } else {
                DestinationStatus::Pending
            }
        }
        _ => DestinationStatus::Pending,
    })
}

impl<P: Provider> DestinationVerifier for EvmDestinationVerifier<'_, P> {
    fn approval_label(&self) -> &str {
        match self {
            Self::Amplifier { .. } => "EVM approval",
            Self::Legacy { .. } => "EVM(legacy) approval",
        }
    }

    fn execution_label(&self) -> &str {
        match self {
            Self::Amplifier { .. } => "EVM execution",
            Self::Legacy { .. } => "EVM(legacy) execution",
        }
    }

    fn needs_contract_address(&self) -> bool {
        true
    }

    fn check<'a>(
        &'a self,
        source_chain: &'a str,
        txs: &'a [PendingTx],
        indices: &'a [usize],
    ) -> DestinationCheckFuture<'a> {
        Box::pin(async move {
            match self {
                Self::Amplifier {
                    gw_contract,
                    require_observed_approval,
                } => {
                    check_evm_amplifier_destination(
                        gw_contract,
                        *require_observed_approval,
                        source_chain,
                        txs,
                        indices,
                    )
                    .await
                }
                Self::Legacy {
                    gw_contract,
                    from_block,
                    match_by_payload,
                } => {
                    check_evm_legacy_destination(
                        gw_contract,
                        *from_block,
                        *match_by_payload,
                        txs,
                        indices,
                    )
                    .await
                }
            }
        })
    }
}

pub(in crate::commands::load_test::verify) struct SolanaDestinationVerifier {
    pub rpc_client: Arc<RpcClient>,
    pub network: Network,
}

impl DestinationVerifier for SolanaDestinationVerifier {
    fn approval_label(&self) -> &str {
        "Solana approval"
    }

    fn execution_label(&self) -> &str {
        "Solana execution"
    }

    fn check<'a>(
        &'a self,
        _source_chain: &'a str,
        txs: &'a [PendingTx],
        indices: &'a [usize],
    ) -> DestinationCheckFuture<'a> {
        Box::pin(async move {
            let data = indices
                .iter()
                .map(|&index| {
                    let command_id = txs[index].command_id().ok_or_else(|| {
                        eyre::eyre!(
                            "tx {} missing Solana command_id for destination check",
                            txs[index].message_id
                        )
                    })?;
                    Ok((index, command_id))
                })
                .collect::<Result<Vec<_>>>()?;
            observe_solana_incoming_messages(Arc::clone(&self.rpc_client), self.network, data).await
        })
    }
}

/// Observe Solana IncomingMessage PDAs for `(tx_index, command_id)` pairs.
/// An RPC failure keeps the whole batch in flight for the next poll, the way
/// EVM destinations behave (mainnet arbitrum -> solana ITS died on one closed
/// connection otherwise).
pub(super) async fn observe_solana_incoming_messages(
    client: Arc<RpcClient>,
    network: Network,
    data: Vec<(usize, [u8; 32])>,
) -> Result<Vec<DestinationObservation>> {
    let checked =
        task::spawn_blocking(move || batch_check_solana_incoming_messages(&client, network, &data))
            .await
            .wrap_err("Solana destination check task failed")?;
    let results = match checked {
        Ok(results) => results,
        Err(error) => {
            ui::warn(&format!(
                "Solana destination check failed (keeping in-flight): {error}"
            ));
            return Ok(Vec::new());
        }
    };
    Ok(results
        .into_iter()
        .map(|(index, status)| DestinationObservation {
            index,
            status: match status {
                None => DestinationStatus::Pending,
                Some(0) => DestinationStatus::Approved { command_id: None },
                Some(_) => DestinationStatus::Executed { command_id: None },
            },
        })
        .collect())
}

pub(in crate::commands::load_test::verify) struct StellarDestinationVerifier {
    pub client: StellarClient,
    pub gateway_contract: String,
    pub signer_pk: [u8; 32],
}

impl DestinationVerifier for StellarDestinationVerifier {
    fn approval_label(&self) -> &str {
        "Stellar approval"
    }

    fn execution_label(&self) -> &str {
        "Stellar execution"
    }

    fn check<'a>(
        &'a self,
        source_chain: &'a str,
        txs: &'a [PendingTx],
        indices: &'a [usize],
    ) -> DestinationCheckFuture<'a> {
        Box::pin(async move {
            let mut observations = Vec::with_capacity(indices.len());
            for &index in indices {
                let tx = &txs[index];
                let status = observe_stellar_message(
                    &self.client,
                    tx.phase(),
                    MessageApprovalQuery {
                        signer_account_pk: &self.signer_pk,
                        gateway_contract: &self.gateway_contract,
                        source_chain,
                        message_id: &tx.message_id,
                        source_address: &tx.source_address,
                        contract_address: &tx.gmp_destination_address,
                        payload_hash: required_payload_hash(tx)?.0,
                    },
                    &tx.message_id,
                )
                .await?;
                observations.push(DestinationObservation { index, status });
            }
            Ok(observations)
        })
    }
}

pub(in crate::commands::load_test::verify) struct SuiDestinationVerifier {
    pub client: SuiClient,
    pub gateway_pkg: String,
}

impl DestinationVerifier for SuiDestinationVerifier {
    fn approval_label(&self) -> &str {
        "Sui approval"
    }

    fn execution_label(&self) -> &str {
        "Sui execution"
    }

    fn check<'a>(
        &'a self,
        source_chain: &'a str,
        txs: &'a [PendingTx],
        indices: &'a [usize],
    ) -> DestinationCheckFuture<'a> {
        Box::pin(async move {
            let approved_event_type = format!("{}::events::MessageApproved", self.gateway_pkg);
            let executed_event_type = format!("{}::events::MessageExecuted", self.gateway_pkg);
            let mut observations = Vec::with_capacity(indices.len());
            for &index in indices {
                let tx = &txs[index];
                let approved = self
                    .client
                    .has_message_approved(&approved_event_type, source_chain, &tx.message_id)
                    .await?;
                let executed = self
                    .client
                    .has_message_executed(&executed_event_type, source_chain, &tx.message_id)
                    .await?;
                let status = if executed {
                    DestinationStatus::Executed { command_id: None }
                } else if tx.is_phase(Phase::Approved) && approved {
                    DestinationStatus::Approved { command_id: None }
                } else {
                    DestinationStatus::Pending
                };
                observations.push(DestinationObservation { index, status });
            }
            Ok(observations)
        })
    }
}

/// Observe a Stellar gateway message without missing fast approve-then-execute
/// transitions: `is_message_approved` flips back to false once executed, so
/// `Phase::Approved` checks `is_message_executed` first. `Phase::Executed`
/// skips `is_message_approved` altogether.
pub(super) async fn observe_stellar_message(
    client: &StellarClient,
    phase: Option<Phase>,
    query: MessageApprovalQuery<'_>,
    tx_message_id: &str,
) -> Result<DestinationStatus> {
    match phase {
        Some(Phase::Approved | Phase::Executed) => {
            let executed = stellar_view_or_retry(
                client
                    .gateway_is_message_executed(
                        query.signer_account_pk,
                        query.gateway_contract,
                        query.source_chain,
                        query.message_id,
                    )
                    .await,
                "execution",
                tx_message_id,
            )?;
            if executed == Some(true) {
                return Ok(DestinationStatus::Executed { command_id: None });
            }
            if phase == Some(Phase::Executed) {
                return Ok(DestinationStatus::Pending);
            }
            let approved = stellar_view_or_retry(
                client.gateway_is_message_approved(query).await,
                "approval",
                tx_message_id,
            )?;
            if approved == Some(true) {
                Ok(DestinationStatus::Approved { command_id: None })
            } else {
                Ok(DestinationStatus::Pending)
            }
        }
        _ => Ok(DestinationStatus::Pending),
    }
}

/// A Stellar gateway view answered `Some(bool)`, or `None` when the RPC call
/// failed: the message stays in flight and is checked again next poll, the
/// way EVM destinations already behave (mainnet solana -> stellar died on a
/// connection loss after the message had executed). A non-bool answer is a
/// real error.
fn stellar_view_or_retry(
    result: Result<Option<bool>>,
    what: &str,
    message_id: &str,
) -> Result<Option<bool>> {
    match result {
        Ok(Some(value)) => Ok(Some(value)),
        Ok(None) => Err(eyre::eyre!(
            "Stellar gateway returned non-bool {what} result for tx {message_id}"
        )),
        Err(error) => {
            ui::warn(&format!(
                "Stellar {what} check failed for {message_id} (keeping in-flight): {error}"
            ));
            Ok(None)
        }
    }
}

#[cfg(test)]
pub(super) mod stellar_test_rpc {
    use std::sync::{Arc, Mutex};

    use serde_json::{Value, json};
    use stellar_xdr::curr::{
        HostFunction, InvokeHostFunctionOp, Limits, OperationBody, ReadXdr, ScVal,
        TransactionEnvelope, WriteXdr,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::task::JoinHandle;

    pub(in crate::commands::load_test::verify) fn sample_contract_id(byte: u8) -> String {
        stellar_strkey::Contract([byte; 32]).to_string()
    }

    fn invoked_function_name(request: &Value) -> String {
        let tx_xdr = request["params"]["transaction"]
            .as_str()
            .expect("simulateTransaction request must include transaction XDR");
        let TransactionEnvelope::Tx(env) =
            TransactionEnvelope::from_xdr_base64(tx_xdr, Limits::none()).unwrap()
        else {
            panic!("expected V1 Stellar TransactionEnvelope");
        };
        let OperationBody::InvokeHostFunction(InvokeHostFunctionOp {
            host_function: HostFunction::InvokeContract(invoke),
            ..
        }) = &env.tx.operations[0].body
        else {
            panic!("expected InvokeContract operation");
        };
        String::from_utf8_lossy(invoke.function_name.0.as_slice()).into_owned()
    }

    async fn read_json_rpc_request(stream: &mut TcpStream) -> Option<Value> {
        let mut bytes = Vec::new();
        let header_end = loop {
            let Ok(byte) = stream.read_u8().await else {
                return None;
            };
            bytes.push(byte);
            if bytes.ends_with(b"\r\n\r\n") {
                break bytes.len();
            }
        };
        let headers = String::from_utf8_lossy(&bytes);
        let length: usize = headers
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap())
            })
            .unwrap();
        bytes.resize(header_end + length, 0);
        stream.read_exact(&mut bytes[header_end..]).await.ok()?;
        serde_json::from_slice(&bytes[header_end..]).ok()
    }

    /// Minimal Soroban JSON-RPC server answering `is_message_approved` and
    /// `is_message_executed` view simulations with scripted booleans while
    /// recording every invoked function name.
    pub(in crate::commands::load_test::verify) async fn serve_gateway_views(
        approved: bool,
        executed: bool,
    ) -> (String, Arc<Mutex<Vec<String>>>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&calls);
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let Some(request) = read_json_rpc_request(&mut stream).await else {
                    continue;
                };
                let function = invoked_function_name(&request);
                let answer = match function.as_str() {
                    "is_message_approved" => approved,
                    "is_message_executed" => executed,
                    other => panic!("unexpected Stellar gateway view call: {other}"),
                };
                recorded.lock().unwrap().push(function);
                let xdr = ScVal::Bool(answer).to_xdr_base64(Limits::none()).unwrap();
                let body = json!({
                    "jsonrpc": "2.0",
                    "id": request["id"],
                    "result": {
                        "latestLedger": 1,
                        "results": [{ "auth": [], "xdr": xdr }],
                    }
                })
                .to_string();
                let wire = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(wire.as_bytes()).await;
            }
        });
        (url, calls, task)
    }
}

#[cfg(test)]
mod stellar_view_tests {
    use std::time::Instant;

    use alloy::primitives::{Address, FixedBytes};

    use super::stellar_test_rpc::{sample_contract_id, serve_gateway_views};
    use super::{
        DestinationStatus, DestinationVerifier, StellarDestinationVerifier, stellar_view_or_retry,
    };
    use crate::commands::load_test::identifiers::PayloadHash;
    use crate::commands::load_test::verify::PendingTx;
    use crate::commands::load_test::verify::state::{PendingTxInput, Phase};
    use crate::stellar::StellarClient;

    fn gmp_pending_at(phase: Phase) -> PendingTx {
        PendingTx::new(PendingTxInput {
            idx: 0,
            message_id: "0xdeadbeef-0".into(),
            send_instant: Instant::now(),
            source_address: "0x1111111111111111111111111111111111111111".into(),
            contract_addr: Address::ZERO,
            payload_hash: Some(PayloadHash::from(FixedBytes::from([1; 32]))),
            payload_hash_hex: String::new(),
            command_id: None,
            gmp_destination_chain: "stellar".into(),
            gmp_destination_address: sample_contract_id(2),
            initial_phase: phase,
        })
    }

    #[test]
    fn rpc_failure_keeps_the_message_in_flight() {
        let failed = stellar_view_or_retry(Err(eyre::eyre!("dns error")), "execution", "m-1");
        assert_eq!(failed.unwrap(), None);
        assert_eq!(
            stellar_view_or_retry(Ok(Some(true)), "execution", "m-1").unwrap(),
            Some(true)
        );
    }

    #[test]
    fn non_bool_answer_is_an_error() {
        assert!(stellar_view_or_retry(Ok(None), "approval", "m-1").is_err());
    }

    #[tokio::test]
    async fn gmp_approved_phase_reports_executed_when_already_executed() {
        let (url, _calls, server) = serve_gateway_views(false, true).await;
        let verifier = StellarDestinationVerifier {
            client: StellarClient::new(&url, "testnet").unwrap(),
            gateway_contract: sample_contract_id(1),
            signer_pk: [3; 32],
        };
        let txs = vec![gmp_pending_at(Phase::Approved)];
        let observations = verifier.check("avalanche", &txs, &[0]).await.unwrap();
        server.abort();
        assert_eq!(
            observations[0].status,
            DestinationStatus::Executed { command_id: None }
        );
    }

    #[tokio::test]
    async fn gmp_executed_phase_skips_is_message_approved_rpc() {
        let (url, calls, server) = serve_gateway_views(false, true).await;
        let verifier = StellarDestinationVerifier {
            client: StellarClient::new(&url, "testnet").unwrap(),
            gateway_contract: sample_contract_id(1),
            signer_pk: [3; 32],
        };
        let txs = vec![gmp_pending_at(Phase::Executed)];
        let observations = verifier.check("avalanche", &txs, &[0]).await.unwrap();
        server.abort();
        assert_eq!(
            observations[0].status,
            DestinationStatus::Executed { command_id: None }
        );
        assert_eq!(*calls.lock().unwrap(), vec!["is_message_executed"]);
    }

    #[tokio::test]
    async fn gmp_approved_phase_reports_approved_when_only_approved() {
        let (url, _calls, server) = serve_gateway_views(true, false).await;
        let verifier = StellarDestinationVerifier {
            client: StellarClient::new(&url, "testnet").unwrap(),
            gateway_contract: sample_contract_id(1),
            signer_pk: [3; 32],
        };
        let txs = vec![gmp_pending_at(Phase::Approved)];
        let observations = verifier.check("avalanche", &txs, &[0]).await.unwrap();
        server.abort();
        assert_eq!(
            observations[0].status,
            DestinationStatus::Approved { command_id: None }
        );
    }

    #[tokio::test]
    async fn gmp_approved_phase_stays_pending_when_not_approved_or_executed() {
        let (url, _calls, server) = serve_gateway_views(false, false).await;
        let verifier = StellarDestinationVerifier {
            client: StellarClient::new(&url, "testnet").unwrap(),
            gateway_contract: sample_contract_id(1),
            signer_pk: [3; 32],
        };
        let txs = vec![gmp_pending_at(Phase::Approved)];
        let observations = verifier.check("avalanche", &txs, &[0]).await.unwrap();
        server.abort();
        assert_eq!(observations[0].status, DestinationStatus::Pending);
    }
}

#[cfg(test)]
mod solana_observation_tests {
    use std::sync::Arc;

    use solana_client::rpc_client::RpcClient;

    use super::observe_solana_incoming_messages;
    use crate::types::Network;

    #[tokio::test]
    async fn rpc_failure_keeps_the_batch_in_flight() {
        let unreachable = Arc::new(RpcClient::new("http://127.0.0.1:1".to_string()));
        let observations =
            observe_solana_incoming_messages(unreachable, Network::Mainnet, vec![(0, [7; 32])])
                .await
                .unwrap();
        assert!(observations.is_empty());
    }
}
