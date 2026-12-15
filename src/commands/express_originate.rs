//! Originate a transfer that Axelar's own express executor will front.
//!
//! The monitor in [`super::test_express`] only observes. To exercise the real
//! `gmp-express-executor` service end-to-end, a transfer has to match the
//! express registry in `gmp-api/config/projects.yml` (project `axelar-app`):
//!
//! - the **gateway** path (`ContractCallWithToken`). Express gates on that
//!   event, so ITS `interchainTransfer` never enters the express queue.
//! - source address **and** destination contract equal to the AxelarApp proxy,
//!   the only access-controlled address the service holds an allowance for.
//! - the registry's express asset (testnet `aUSDC`, mainnet `axlUSDC`),
//!   within the per-chain USD cap it sets.
//! - gas paid through `payNativeGasForExpressCallWithToken`, which AxelarApp
//!   does when `gatewaySend.enableExpress` is set.
//!
//! This module builds exactly that call. It does **not** express-execute
//! anything itself. The caller then watches the returned tx hash through the
//! ordinary two-phase monitor, so a pass means the service fronted the funds
//! and was reimbursed by the canonical `executeWithToken`.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use alloy::primitives::{Address, Bytes, FixedBytes, U256};
use alloy::rpc::types::TransactionRequest;
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use alloy::sol_types::SolCall;
use eyre::{Result, eyre};

use crate::evm::{EvmEndpoints, send_tx_robust};
use crate::retry::retry_with_fallback_all;
use crate::rpc_liveness::{RpcFamily, skip_unreachable};
use crate::timing::EVM_TX_RECEIPT_TIMEOUT;
use crate::types::Network;
use crate::ui;

/// The AxelarApp proxy registered under the `axelar-app` project in
/// `gmp-api/config/projects.yml`. One deterministic address per network,
/// identical across every chain that carries it. Override with
/// `--app-address` if the registry moves.
pub fn default_app_proxy(network: Network) -> &'static str {
    match network {
        Network::Mainnet => "0x77Accd23cC3Ccc5E36a543CEdcD03764BF6AD401",
        _ => "0xe4f05a0D5541C03d07f5175147E92D796Cae8db6",
    }
}

/// Gateway symbol to send by default.
///
/// The mainnet registry also covers `USDC`, but that one is registered
/// per-chain and unevenly - mainnet `base`, for instance, carries `axlUSDC`
/// and no `USDC`. Since this side only sees the *source* gateway, defaulting
/// to `USDC` could pick a symbol the destination cannot mint and fail late, on
/// the destination execute. `axlUSDC` is the canonical Axelar asset present on
/// every gateway, so it is the safe default. Pass `--symbol USDC` for a pair
/// known to carry it.
pub fn default_symbols(network: Network) -> Vec<String> {
    match network {
        Network::Mainnet => vec!["axlUSDC".to_string()],
        _ => vec!["aUSDC".to_string()],
    }
}

/// `SendKind::GatewayToken` - the express-capable branch of `callAndSend`.
const SEND_KIND_GATEWAY_TOKEN: u8 = 1;
/// `IntakeMode::Approval` - a plain ERC20 allowance granted to AxelarApp.
const INTAKE_MODE_APPROVAL: u8 = 2;

/// How long the transfer stays valid before AxelarApp rejects it with
/// `QuoteExpired`. No quote stands behind it, so this only bounds a
/// broadcast that sits unmined.
const ACTION_DEADLINE: Duration = Duration::from_secs(60 * 60);

sol! {
    #[sol(rpc)]
    interface IGatewayTokens {
        function tokenAddresses(string symbol) external view returns (address);
    }

    #[sol(rpc)]
    interface IERC20Approve {
        function balanceOf(address owner) external view returns (uint256);
        function allowance(address owner, address spender) external view returns (uint256);
        function approve(address spender, uint256 amount) external returns (bool);
    }

    struct TokenPermissions { address token; uint256 amount; }
    struct PermitTransferFrom { TokenPermissions permitted; uint256 nonce; uint256 deadline; }
    struct InterchainSendParams {
        bytes32 tokenId;
        string destinationChain;
        bytes destinationAddress;
        bytes destinationPayload;
    }
    struct GatewaySendParams {
        string tokenSymbol;
        string destinationChain;
        string destinationContractAddress;
        address gasRefundRecipient;
        bool enableExpress;
        bytes destinationPayload;
    }
    struct SameChainSendParams { address outputToken; address recipient; }
    // The quote-aware layout from axelar-app `IAxelarApp.sol`, the only one
    // the upgraded mainnet and testnet proxies dispatch.
    struct CallAndSendParams {
        uint8 kind;
        uint8 intakeMode;
        uint256 inputAmount;
        uint256 minOutputAmount;
        uint256 gasValue;
        uint64 deadline;
        bytes32 actionNonce;
        PermitTransferFrom permit;
        bytes signature;
        bytes sourcePayload;
        InterchainSendParams interchainSend;
        GatewaySendParams gatewaySend;
        SameChainSendParams sameChainSend;
    }

    #[sol(rpc)]
    interface IAxelarApp {
        function callAndSend(CallAndSendParams params) external payable;
    }
}

/// Everything `originate` needs, owned so the struct carries no lifetime.
pub struct OriginateArgs {
    pub source_rpc_urls: Vec<String>,
    pub source_gateway: Address,
    pub app_address: Address,
    pub destination_chain: String,
    /// Gateway symbols to probe, in order. See [`default_symbols`].
    pub symbols: Vec<String>,
    /// Token base units (USDC-family is 6 decimals). Must sit inside the
    /// registry's per-chain cap.
    pub amount: U256,
    /// Final recipient of the delivered tokens on the destination chain.
    pub recipient: Address,
    pub gas_value_wei: U256,
}

/// Send the AxelarApp `callAndSend` that the express service will pick up.
/// Returns the source transaction hash.
pub async fn originate(signer: &PrivateKeySigner, args: OriginateArgs) -> Result<FixedBytes<32>> {
    let endpoints = EvmEndpoints::connect(&args.source_rpc_urls)?;
    let sender = signer.address();

    let (symbol, token) = gateway_token(
        &endpoints,
        args.source_gateway,
        &args.symbols,
        sender,
        args.amount,
    )
    .await?;
    ui::address(&format!("{symbol} (source)"), &format!("{token}"));

    ensure_allowance(&endpoints, signer, token, args.app_address, args.amount).await?;

    let params = express_call_params(
        &args,
        sender,
        token,
        symbol,
        action_deadline()?,
        random_action_nonce(),
    );
    let call = IAxelarApp::callAndSendCall { params };
    let tx = TransactionRequest::default()
        .to(args.app_address)
        .from(sender)
        .value(args.gas_value_wei)
        .input(call.abi_encode().into());

    ui::info(&format!(
        "callAndSend -> {} via AxelarApp (enableExpress=true)",
        args.destination_chain
    ));
    let receipt = send_tx_robust(
        &endpoints,
        signer,
        tx,
        "express originate",
        EVM_TX_RECEIPT_TIMEOUT,
    )
    .await?;
    if !receipt.status() {
        return Err(eyre!(
            "express originate tx {:#x} reverted",
            receipt.transaction_hash
        ));
    }
    Ok(receipt.transaction_hash)
}

/// The `callAndSend` parameters for an express gateway transfer with no swap:
/// what is pulled is what is sent, so the minimum output equals the input, and
/// `gasValue` must equal the native value the transaction carries.
fn express_call_params(
    args: &OriginateArgs,
    sender: Address,
    token: Address,
    symbol: String,
    deadline: u64,
    action_nonce: FixedBytes<32>,
) -> CallAndSendParams {
    CallAndSendParams {
        kind: SEND_KIND_GATEWAY_TOKEN,
        intakeMode: INTAKE_MODE_APPROVAL,
        inputAmount: args.amount,
        minOutputAmount: args.amount,
        gasValue: args.gas_value_wei,
        deadline,
        actionNonce: action_nonce,
        permit: PermitTransferFrom {
            permitted: TokenPermissions {
                token,
                amount: args.amount,
            },
            nonce: U256::ZERO,
            deadline: U256::ZERO,
        },
        signature: Bytes::new(),
        sourcePayload: Bytes::new(),
        interchainSend: InterchainSendParams {
            tokenId: FixedBytes::<32>::ZERO,
            destinationChain: String::new(),
            destinationAddress: Bytes::new(),
            destinationPayload: Bytes::new(),
        },
        gatewaySend: GatewaySendParams {
            tokenSymbol: symbol,
            destinationChain: args.destination_chain.clone(),
            destinationContractAddress: args.app_address.to_string(),
            gasRefundRecipient: sender,
            // Routes gas through payNativeGasForExpressCallWithToken, which is
            // what marks the call as express-eligible for the service.
            enableExpress: true,
            // AxelarApp's destination envelope: the recipient, a fallback
            // holder for a failed delivery, and an optional destination-side
            // multicall (empty here, so the tokens go straight to `recipient`).
            destinationPayload: encode_delivery_envelope(args.recipient, sender),
        },
        sameChainSend: SameChainSendParams {
            outputToken: Address::ZERO,
            recipient: Address::ZERO,
        },
    }
}

/// Latest `block.timestamp` at which AxelarApp still accepts the call.
fn action_deadline() -> Result<u64> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    Ok((now + ACTION_DEADLINE).as_secs())
}

/// A fresh nonce, so every run commits to a distinct action id.
fn random_action_nonce() -> FixedBytes<32> {
    FixedBytes::from(rand::random::<[u8; 32]>())
}

/// `abi.encode(recipient, leftoverRecipient, destinationPayload)` - the
/// envelope AxelarApp's `_deliver` decodes on the destination side.
fn encode_delivery_envelope(recipient: Address, leftover: Address) -> Bytes {
    use alloy::sol_types::SolValue;
    (recipient, leftover, Bytes::new())
        .abi_encode_params()
        .into()
}

/// Pick the express asset to send: the first candidate symbol the source
/// gateway carries *and* the sender holds enough of.
///
/// Both halves matter. The registry lists several symbols because different
/// chains register different ones (mainnet `base` has `axlUSDC` but no
/// `USDC`), and a wallet rarely holds all of them, so resolving on address
/// alone picks a symbol the run then fails on for balance.
async fn gateway_token(
    endpoints: &EvmEndpoints,
    gateway: Address,
    symbols: &[String],
    holder: Address,
    amount: U256,
) -> Result<(String, Address)> {
    let mut seen: Vec<String> = Vec::new();
    for symbol in symbols {
        let wanted = symbol.clone();
        let token = retry_with_fallback_all("gateway.tokenAddresses", endpoints.providers(), |p| {
            let wanted = wanted.clone();
            async move {
                IGatewayTokens::new(gateway, p)
                    .tokenAddresses(wanted)
                    .call()
                    .await
            }
        })
        .await
        .map_err(|e| eyre!("gateway.tokenAddresses({symbol}) failed: {e}"))?;
        if token.is_zero() {
            seen.push(format!("{symbol}: not registered"));
            continue;
        }
        let balance =
            retry_with_fallback_all("token.balanceOf", endpoints.providers(), |p| async move {
                IERC20Approve::new(token, p).balanceOf(holder).call().await
            })
            .await
            .map_err(|e| eyre!("balanceOf({symbol}) failed: {e}"))?;
        if balance >= amount {
            return Ok((symbol.clone(), token));
        }
        seen.push(format!("{symbol}: holds {balance}, needs {amount}"));
    }
    Err(eyre!(
        "no usable express asset on this chain ({}) - fund the wallet or pass --symbol",
        seen.join("; ")
    ))
}

/// AxelarApp pulls the token with a plain `transferFrom`, so it needs an
/// allowance. Approve once and reuse it on later runs.
async fn ensure_allowance(
    endpoints: &EvmEndpoints,
    signer: &PrivateKeySigner,
    token: Address,
    spender: Address,
    amount: U256,
) -> Result<()> {
    let owner = signer.address();
    let current =
        retry_with_fallback_all("token.allowance", endpoints.providers(), |p| async move {
            IERC20Approve::new(token, p)
                .allowance(owner, spender)
                .call()
                .await
        })
        .await
        .map_err(|e| eyre!("token.allowance failed: {e}"))?;
    if current >= amount {
        return Ok(());
    }

    let call = IERC20Approve::approveCall {
        spender,
        amount: U256::MAX,
    };
    let tx = TransactionRequest::default()
        .to(token)
        .from(owner)
        .input(call.abi_encode().into());
    let receipt = send_tx_robust(
        endpoints,
        signer,
        tx,
        "approve AxelarApp",
        EVM_TX_RECEIPT_TIMEOUT,
    )
    .await?;
    if !receipt.status() {
        return Err(eyre!("approve tx {:#x} reverted", receipt.transaction_hash));
    }
    Ok(())
}

/// Express-asset base units to send when the caller does not say. Five units
/// at the USDC family's six decimals, comfortably inside the registry's
/// per-chain cap.
pub const DEFAULT_AMOUNT: &str = "5000000";

/// Native gas, in wei, to attach when the caller does not say.
pub const DEFAULT_GAS_VALUE_WEI: &str = "350000000000000000";

/// What a caller must choose to originate; everything else is resolved from
/// the network's chains config or defaulted from the express registry.
pub struct OriginateInputs {
    pub source_chain: String,
    pub destination_chain: String,
    pub amount: String,
    pub gas_value: String,
    pub app_address: Option<String>,
    pub symbol: Option<String>,
    pub private_key: String,
    pub source_rpc: Option<String>,
}

/// Build and send the AxelarApp express transfer, returning its source tx hash
/// for the two-phase monitor to watch.
pub async fn originate_from_config(
    network: Network,
    config: Option<&std::path::Path>,
    inputs: OriginateInputs,
) -> Result<String> {
    let source_chain = inputs.source_chain;
    let config_path = match config {
        Some(path) => path.to_path_buf(),
        None => crate::config_source::resolve(network, None)
            .await?
            .into_path(),
    };
    let chains = crate::config::ChainsConfig::load(&config_path).await?;
    let chain = chains.chain(&source_chain)?;
    let gateway: Address = chain
        .contract_address(crate::config::ChainContract::AxelarGateway, &source_chain)?
        .parse()?;

    let source_rpc_urls = skip_unreachable(
        RpcFamily::Evm,
        &source_chain,
        rpc_candidates(inputs.source_rpc, chain.rpc.clone()),
    )
    .await;
    if source_rpc_urls.is_empty() {
        return Err(eyre!("no RPC for source chain '{source_chain}'"));
    }

    let signer: PrivateKeySigner = inputs.private_key.trim_start_matches("0x").parse()?;
    let recipient = signer.address();

    let hash = originate(
        &signer,
        OriginateArgs {
            source_rpc_urls,
            source_gateway: gateway,
            app_address: inputs
                .app_address
                .as_deref()
                .unwrap_or_else(|| default_app_proxy(network))
                .parse()?,
            destination_chain: inputs.destination_chain,
            symbols: inputs
                .symbol
                .map(|s| vec![s])
                .unwrap_or_else(|| default_symbols(network)),
            amount: inputs.amount.parse()?,
            recipient,
            gas_value_wei: inputs.gas_value.parse()?,
        },
    )
    .await?;
    Ok(format!("{hash:#x}"))
}

/// The private RPC first, when set, then the chains-config RPC as failover.
fn rpc_candidates(private: Option<String>, config: Option<String>) -> Vec<String> {
    let mut urls: Vec<String> = private.into_iter().filter(|url| !url.is_empty()).collect();
    if let Some(url) = config
        && !urls.contains(&url)
    {
        urls.push(url);
    }
    urls
}

#[cfg(test)]
mod tests {
    use alloy::primitives::{Address, Bytes, FixedBytes, U256, address};
    use alloy::sol_types::SolCall;

    use super::{
        IAxelarApp, INTAKE_MODE_APPROVAL, OriginateArgs, SEND_KIND_GATEWAY_TOKEN,
        encode_delivery_envelope, express_call_params, rpc_candidates,
    };

    #[test]
    fn the_private_rpc_leads_and_the_config_rpc_is_the_failover() {
        let private = Some("https://private".to_owned());
        let config = Some("https://public".to_owned());

        assert_eq!(
            rpc_candidates(private, config.clone()),
            ["https://private", "https://public"]
        );
        assert_eq!(rpc_candidates(None, config.clone()), ["https://public"]);
        assert_eq!(
            rpc_candidates(Some(String::new()), config.clone()),
            ["https://public"]
        );
        assert_eq!(rpc_candidates(config.clone(), config), ["https://public"]);
    }

    #[test]
    fn call_and_send_matches_the_deployed_quote_aware_selector() {
        // The selector the upgraded AxelarApp implementations dispatch on
        // avalanche, ethereum and fuji. The pre-upgrade layout was 0x9a985d99.
        assert_eq!(
            IAxelarApp::callAndSendCall::SELECTOR,
            [0x71, 0x79, 0x5e, 0x0a]
        );
    }

    #[test]
    fn express_params_send_exactly_the_input_and_pay_the_attached_gas() {
        let app = address!("0x77Accd23cC3Ccc5E36a543CEdcD03764BF6AD401");
        let sender = address!("0x16A4E49030E2D07D1D58590533651b761841f316");
        let recipient = address!("0x00000000000000000000000000000000000000aa");
        let token = address!("0x00000000000000000000000000000000000000bb");
        let args = OriginateArgs {
            source_rpc_urls: Vec::new(),
            source_gateway: Address::ZERO,
            app_address: app,
            destination_chain: "base".to_string(),
            symbols: Vec::new(),
            amount: U256::from(1_000_000u64),
            recipient,
            gas_value_wei: U256::from(42u64),
        };
        let nonce = FixedBytes::<32>::repeat_byte(7);

        let params = express_call_params(&args, sender, token, "axlUSDC".to_string(), 99, nonce);

        assert_eq!(params.kind, SEND_KIND_GATEWAY_TOKEN);
        assert_eq!(params.intakeMode, INTAKE_MODE_APPROVAL);
        assert_eq!(params.inputAmount, args.amount);
        assert_eq!(params.minOutputAmount, args.amount);
        assert_eq!(params.permit.permitted.token, token);
        assert_eq!(params.permit.permitted.amount, args.amount);
        // AxelarApp requires msg.value == gasValue on approval intake, and
        // `originate` attaches exactly `gas_value_wei`.
        assert_eq!(params.gasValue, args.gas_value_wei);
        assert_eq!(params.deadline, 99);
        assert_eq!(params.actionNonce, nonce);
        assert!(params.sourcePayload.is_empty());

        let gateway = &params.gatewaySend;
        assert_eq!(gateway.tokenSymbol, "axlUSDC");
        assert_eq!(gateway.destinationChain, "base");
        assert_eq!(gateway.destinationContractAddress, app.to_string());
        assert_eq!(gateway.gasRefundRecipient, sender);
        assert!(gateway.enableExpress);
        assert_eq!(
            gateway.destinationPayload,
            encode_delivery_envelope(recipient, sender)
        );

        assert_eq!(params.interchainSend.destinationPayload, Bytes::new());
        assert_eq!(params.sameChainSend.recipient, Address::ZERO);
    }
}
