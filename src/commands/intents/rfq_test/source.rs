use std::path::PathBuf;

use alloy::primitives::{Address, Bytes, TxHash, U256};
use alloy::rpc::types::TransactionRequest;
use alloy::signers::local::PrivateKeySigner;
use alloy::sol;
use alloy::sol_types::SolCall;
use eyre::{Result, WrapErr, eyre};
use xrpl_types::PaymentTransaction;

use super::report::Output;
use super::routes::Chain;
use crate::commands::intents::execution::RECEIPT_TIMEOUT;
use crate::commands::intents::route::{DiscoveryFeedback, resolve_evm_rpc};
use crate::config::ChainsConfig;
use crate::evm::{ERC20, EvmEndpoints, send_tx_confirmed};
use crate::retry::retry_with_fallback_all;
use crate::types::Network;
use crate::ui;
use crate::xrpl::{XrplClient, XrplWallet};

/// The XRP Ledger's key in the chains config.
const XRPL_CONFIG_KEY: &str = "xrpl";

sol! {
    interface WrappedNative {
        function deposit() external payable;
    }
}

/// The EVM chain every route sends from, connected through its first working
/// RPC.
pub struct SourceChain {
    pub chain_id: u64,
    pub endpoints: EvmEndpoints,
}

impl SourceChain {
    pub async fn connect(network: Network, config: Option<PathBuf>, chain: Chain) -> Result<Self> {
        let chain_id = chain
            .caip2
            .strip_prefix("eip155:")
            .and_then(|id| id.parse::<u64>().ok())
            .ok_or_else(|| eyre!("{} is not an EVM chain", chain.caip2))?;
        let config_path = crate::config_source::resolve(network, config)
            .await?
            .into_path();
        let config = ChainsConfig::load(&config_path).await?;
        let rpc_url = resolve_evm_rpc(&config, chain_id, chain.label, DiscoveryFeedback::Detailed)
            .await
            .ok_or_else(|| eyre!("{} has no working RPC in the chains config", chain.label))?;
        Ok(Self {
            chain_id,
            endpoints: EvmEndpoints::connect(std::slice::from_ref(&rpc_url))?,
        })
    }

    /// Send `tx` from `signer` and wait for its receipt. A revert is an error.
    pub async fn send(
        &self,
        signer: &PrivateKeySigner,
        tx: TransactionRequest,
        label: &str,
    ) -> Result<TxHash> {
        send_tx_confirmed(
            &self.endpoints,
            signer,
            tx,
            label,
            RECEIPT_TIMEOUT,
            ui::warn,
        )
        .await
    }

    /// Wrap native gas into `token` to cover what the wallet's balance lacks
    /// of `amount`. Returns the wrap transaction when one was needed.
    pub async fn wrap_shortfall(
        &self,
        signer: &PrivateKeySigner,
        token: &str,
        amount: U256,
        output: Output,
    ) -> Result<Option<TxHash>> {
        let token: Address = token.parse().wrap_err("invalid wrapped token address")?;
        let balance = self.token_balance(token, signer.address()).await?;
        let Some(shortfall) = shortfall(amount, balance) else {
            return Ok(None);
        };
        output.kv(
            "wrap",
            &format!("{shortfall} base units of native gas (wallet holds {balance} wrapped)"),
        );
        let hash = self
            .send(
                signer,
                self.deposit(signer.address(), token, shortfall),
                "rfq wrap",
            )
            .await?;
        output.kv("wrap tx", &hash.to_string());
        Ok(Some(hash))
    }

    /// Fail unless `owner` holds at least `amount` of `token`, so a short
    /// wallet stops before it pays for an approval.
    pub async fn require_balance(&self, token: &str, owner: Address, amount: U256) -> Result<()> {
        let token: Address = token.parse().wrap_err("invalid source token address")?;
        let balance = self.token_balance(token, owner).await?;
        match shortfall(amount, balance) {
            Some(_) => Err(eyre!(
                "the wallet holds {balance} base units of {token}, less than the {amount} the route sends"
            )),
            None => Ok(()),
        }
    }

    async fn token_balance(&self, token: Address, owner: Address) -> Result<U256> {
        retry_with_fallback_all(
            "rfq token balance",
            self.endpoints.providers(),
            |provider| async move { ERC20::new(token, provider).balanceOf(owner).call().await },
        )
        .await
        .map_err(|error| eyre!("could not read the {token} balance: {error}"))
    }

    /// WETH9 `deposit()` on `token`, paying `amount` of native gas.
    fn deposit(&self, sender: Address, token: Address, amount: U256) -> TransactionRequest {
        TransactionRequest {
            chain_id: Some(self.chain_id),
            ..Default::default()
        }
        .from(sender)
        .to(token)
        .input(Bytes::from(WrappedNative::depositCall {}.abi_encode()).into())
        .value(amount)
    }
}

/// The XRP Ledger, which the xrpl route sends from, through the chains
/// config's RPC.
pub struct XrplSource {
    client: XrplClient,
}

impl XrplSource {
    pub async fn connect(network: Network, config: Option<PathBuf>) -> Result<Self> {
        let config_path = crate::config_source::resolve(network, config)
            .await?
            .into_path();
        let config = ChainsConfig::load(&config_path).await?;
        let rpc_url = config
            .chain(XRPL_CONFIG_KEY)?
            .rpc
            .as_deref()
            .ok_or_else(|| eyre!("the XRP Ledger has no RPC in the chains config"))?;
        Ok(Self {
            client: XrplClient::new(rpc_url),
        })
    }

    /// Sign `payment` with `wallet` and submit it. Returns its hash once the
    /// ledger accepts it, before validation.
    pub async fn submit(&self, wallet: &XrplWallet, payment: PaymentTransaction) -> Result<String> {
        self.client.submit_payment(wallet, payment).await
    }

    /// Whether the ledger validated the transaction as applied. An error
    /// means no validation was seen in time.
    pub async fn validated(&self, hash: &str) -> Result<bool> {
        Ok(self.client.wait_for_validated(hash).await?.success)
    }
}

fn shortfall(amount: U256, balance: U256) -> Option<U256> {
    amount
        .checked_sub(balance)
        .filter(|missing| !missing.is_zero())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_only_the_missing_part_of_the_amount() {
        let amount = U256::from(100u64);
        assert_eq!(shortfall(amount, U256::ZERO), Some(amount));
        assert_eq!(
            shortfall(amount, U256::from(40u64)),
            Some(U256::from(60u64))
        );
        assert_eq!(shortfall(amount, amount), None);
        assert_eq!(shortfall(amount, U256::from(500u64)), None);
    }

    #[test]
    fn the_wrap_is_a_payable_deposit_on_the_wrapped_token() {
        let source = SourceChain {
            chain_id: 43_113,
            endpoints: EvmEndpoints::connect(&["http://127.0.0.1:8545".to_owned()]).unwrap(),
        };
        let sender = Address::from([5u8; 20]);
        let token = Address::from([6u8; 20]);

        let request = source.deposit(sender, token, U256::from(60u64));

        assert_eq!(request.chain_id, Some(43_113));
        assert_eq!(request.from, Some(sender));
        assert_eq!(request.value, Some(U256::from(60u64)));
        assert_eq!(request.to.and_then(|to| to.to().copied()), Some(token));
        assert_eq!(
            request.input.input().map(|data| data.to_vec()),
            Some(vec![0xd0, 0xe3, 0x0d, 0xb0])
        );
    }
}
