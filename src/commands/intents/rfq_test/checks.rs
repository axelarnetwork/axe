use std::str::FromStr;

use alloy::hex;
use alloy::primitives::{Address, TxHash, U256};
use alloy::rpc::types::TransactionRequest;
use alloy::sol_types::SolCall;
use eyre::{Result, WrapErr, bail, eyre};
use xrpl_types::{Amount, Blob, Memo, PaymentTransaction};

use super::routes::{RoutePlan, XrplDoor};
use crate::commands::intents::execution::action_request;
use crate::commands::intents::types::{
    Action, ActionKind, ActionPayload, Fees, PaymentMethod, Quote, QuoteRequest, StatusResponse,
    XrplAmount, XrplMemo, XrplPaymentTransaction, parse_amount,
};
use crate::evm::ERC20;
use crate::xrpl::parse_address;

/// The memo keys of an XRPL interchain transfer without a payload, in order.
const TRANSFER_MEMO_KEYS: [&str; 4] = [
    "type",
    "destination_address",
    "destination_chain",
    "gas_fee_amount",
];

/// A memo's key and value.
type MemoBytes = (Vec<u8>, Vec<u8>);

/// A quote's XRPL payment, checked and ready to sign.
#[derive(Debug)]
pub struct CheckedPayment {
    /// The id of the quote action it carries out.
    pub action: String,
    pub transaction: PaymentTransaction,
}

/// The quote's actions as transaction requests, in order. Refused unless
/// they move exactly the requested input through the route's AxelarApp, from
/// the sender, for no more native gas than the route's fee cap.
pub fn checked_requests(
    quote: &Quote,
    plan: &RoutePlan,
    app: Address,
    request: &QuoteRequest,
    sender: Address,
) -> Result<Vec<TransactionRequest>> {
    check_quoted_route(quote, plan, request)?;
    let amount = parse_amount(&request.amount)?;
    let (approval, transfer) = split_actions(quote, plan)?;
    let transfer_request = sendable(transfer, sender, plan)?;
    check_transfer(&transfer_request, transfer, plan, app, amount, &quote.fees)?;
    let mut requests = Vec::with_capacity(2);
    if let Some(approval) = approval {
        let approval_request = sendable(approval, sender, plan)?;
        check_approval(&approval_request, approval, plan, app, amount)?;
        requests.push(approval_request);
    }
    requests.push(transfer_request);
    Ok(requests)
}

/// The quote's single action as the XRPL payment to sign. Refused unless it
/// pays exactly the requested drops from the sender to the door account,
/// without flags, and its memos send them to the recipient on the
/// destination chain for no more relayer fee than the route's cap.
pub fn checked_payment(
    quote: &Quote,
    plan: &RoutePlan,
    door: XrplDoor,
    request: &QuoteRequest,
) -> Result<CheckedPayment> {
    check_quoted_route(quote, plan, request)?;
    let (action, payment) = single_payment(quote, plan)?;
    let drops = check_payment(action, payment, door, request)?;
    let memos = decoded_memos(action, &payment.memos)?;
    check_transfer_memos(action, &memos, door, request, plan.max_fee)?;
    Ok(CheckedPayment {
        action: action.id.clone(),
        transaction: payment_transaction(&payment.account, door, drops, memos)?,
    })
}

/// A DONE status passes only when it reports the route's destination asset,
/// at least the quoted output, and a source transaction this run sent.
pub fn check_delivery(
    status: &StatusResponse,
    plan: &RoutePlan,
    quote: &Quote,
    sent: &[TxHash],
) -> Result<()> {
    if let Some(source) = &status.source {
        let ours = TxHash::from_str(&source.tx_hash).is_ok_and(|hash| sent.contains(&hash));
        if !ours {
            bail!(
                "rfq-api matched source transaction {}, which this run did not send",
                source.tx_hash
            );
        }
    }
    if let Some(destination) = &status.destination
        && destination.chain != plan.to.chain.caip2
    {
        bail!(
            "quote {} was delivered on {}, not {}",
            quote.quote_id,
            destination.chain,
            plan.to.chain.caip2
        );
    }
    let output = status
        .output
        .as_ref()
        .ok_or_else(|| eyre!("DONE status for quote {} reports no output", quote.quote_id))?;
    if output.chain != plan.to.chain.caip2 || !is_destination_token(plan, &output.token) {
        bail!(
            "quote {} delivered {} on {}, not {} on {}",
            quote.quote_id,
            output.token,
            output.chain,
            plan.to.token,
            plan.to.chain.caip2
        );
    }
    let promised = quote
        .output
        .minimum_amount
        .as_deref()
        .unwrap_or(&quote.output.amount);
    if parse_amount(&output.amount)? < parse_amount(promised)? {
        bail!(
            "quote {} delivered {}, below the quoted {promised}",
            quote.quote_id,
            output.amount
        );
    }
    Ok(())
}

fn check_quoted_route(quote: &Quote, plan: &RoutePlan, request: &QuoteRequest) -> Result<()> {
    let input = &quote.input;
    if input.chain != request.from_chain
        || !same_token(&input.token, &request.from_token)
        || parse_amount(&input.amount)? != parse_amount(&request.amount)?
    {
        bail!(
            "quote {} takes {} of {} on {}, not the requested {} of {} on {}",
            quote.quote_id,
            input.amount,
            input.token,
            input.chain,
            request.amount,
            request.from_token,
            request.from_chain
        );
    }
    let output = &quote.output;
    if output.chain != plan.to.chain.caip2 || !is_destination_token(plan, &output.token) {
        bail!(
            "quote {} delivers {} on {}, not {} on {}",
            quote.quote_id,
            output.token,
            output.chain,
            plan.to.token,
            plan.to.chain.caip2
        );
    }
    Ok(())
}

/// An optional approval followed by exactly one transaction.
fn split_actions<'a>(
    quote: &'a Quote,
    plan: &RoutePlan,
) -> Result<(Option<&'a Action>, &'a Action)> {
    let (approval, transfer) = match quote.actions.as_slice() {
        [transfer] if transfer.kind == ActionKind::Transaction => (None, transfer),
        [approval, transfer]
            if approval.kind == ActionKind::Approval
                && transfer.kind == ActionKind::Transaction =>
        {
            (Some(approval), transfer)
        }
        actions => {
            return Err(eyre!(
                "quote {} has actions [{}], expected an optional approval and then one transaction",
                quote.quote_id,
                actions
                    .iter()
                    .map(|action| action.kind.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    };
    if plan.spends_native() && approval.is_some() {
        bail!(
            "quote {} spends native gas but asks for a token approval",
            quote.quote_id
        );
    }
    Ok((approval, transfer))
}

/// The action as a transaction request from the sender on the source chain.
fn sendable(action: &Action, sender: Address, plan: &RoutePlan) -> Result<TransactionRequest> {
    if let ActionPayload::EvmTransaction(payload) = &action.payload
        && payload.from.is_none()
    {
        bail!("action '{}' names no sender", action.id);
    }
    action_request(action, sender, plan.from.chain.caip2)
}

fn check_transfer(
    request: &TransactionRequest,
    action: &Action,
    plan: &RoutePlan,
    app: Address,
    amount: U256,
    fees: &Fees,
) -> Result<()> {
    let target = request.to.and_then(|to| to.to().copied());
    if target != Some(app) {
        bail!(
            "transaction '{}' does not call the AxelarApp {app}",
            action.id
        );
    }
    let fee = transaction_value_fee(fees)?;
    if fee > plan.max_fee {
        bail!(
            "the quote charges {fee} wei of native gas, above the {} wei cap",
            plan.max_fee
        );
    }
    let deposit = if plan.spends_native() {
        amount
    } else {
        U256::ZERO
    };
    let value = request.value.unwrap_or_default();
    if value > deposit.saturating_add(fee) {
        bail!(
            "transaction '{}' sends {value} wei, more than the {deposit} wei deposit plus the {fee} wei fee",
            action.id
        );
    }
    Ok(())
}

fn check_approval(
    request: &TransactionRequest,
    action: &Action,
    plan: &RoutePlan,
    app: Address,
    amount: U256,
) -> Result<()> {
    let token: Address = plan.from.token.parse()?;
    let data = request
        .input
        .input()
        .map(|data| data.as_ref())
        .unwrap_or_default();
    let approve = (data.len() == 68)
        .then(|| ERC20::approveCall::abi_decode(data).ok())
        .flatten();
    let exact = approve.is_some_and(|call| call.spender == app && call.amount == amount);
    if !exact
        || request.to.and_then(|to| to.to().copied()) != Some(token)
        || !request.value.unwrap_or_default().is_zero()
    {
        bail!(
            "approval '{}' is not an approval of exactly {amount} of {token} to the AxelarApp {app}",
            action.id
        );
    }
    Ok(())
}

/// Exactly one transaction, an XRPL payment on the source chain.
fn single_payment<'a>(
    quote: &'a Quote,
    plan: &RoutePlan,
) -> Result<(&'a Action, &'a XrplPaymentTransaction)> {
    let action = match quote.actions.as_slice() {
        [action] if action.kind == ActionKind::Transaction => action,
        actions => {
            return Err(eyre!(
                "quote {} has actions [{}], expected one transaction",
                quote.quote_id,
                actions
                    .iter()
                    .map(|action| action.kind.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    };
    let ActionPayload::XrplPayment(payload) = &action.payload else {
        bail!("action '{}' is not an XRPL payment", action.id);
    };
    if action.chain != plan.from.chain.caip2 {
        bail!(
            "action '{}' runs on {}, not {}",
            action.id,
            action.chain,
            plan.from.chain.caip2
        );
    }
    Ok((action, &payload.transaction))
}

/// Check who pays whom how much, and that no flag is set: the bridge's
/// verifiers refuse a payment with any. Returns the drops it sends.
fn check_payment<'a>(
    action: &Action,
    payment: &'a XrplPaymentTransaction,
    door: XrplDoor,
    request: &QuoteRequest,
) -> Result<&'a str> {
    if payment.account != request.sender {
        bail!(
            "payment '{}' is from {}, not the sender {}",
            action.id,
            payment.account,
            request.sender
        );
    }
    if payment.destination != door.account {
        bail!(
            "payment '{}' pays {}, not the door account {}",
            action.id,
            payment.destination,
            door.account
        );
    }
    let XrplAmount::Drops(drops) = &payment.amount else {
        bail!("payment '{}' sends an issued token, not XRP", action.id);
    };
    if parse_amount(drops)? != parse_amount(&request.amount)? {
        bail!(
            "payment '{}' sends {drops} drops, not the requested {}",
            action.id,
            request.amount
        );
    }
    if payment.flags != 0 {
        bail!(
            "payment '{}' sets flags {:#x}, which the bridge refuses",
            action.id,
            payment.flags
        );
    }
    Ok(drops)
}

fn decoded_memos(action: &Action, memos: &[XrplMemo]) -> Result<Vec<MemoBytes>> {
    memos
        .iter()
        .map(|memo| {
            Ok((
                hex::decode(&memo.memo.memo_type)?,
                hex::decode(&memo.memo.memo_data)?,
            ))
        })
        .collect::<Result<_, hex::FromHexError>>()
        .wrap_err_with(|| format!("payment '{}' has a memo that is not hex", action.id))
}

/// An interchain transfer to the recipient on the door's destination chain,
/// for no more relayer fee than `max_fee` drops.
fn check_transfer_memos(
    action: &Action,
    memos: &[MemoBytes],
    door: XrplDoor,
    request: &QuoteRequest,
    max_fee: U256,
) -> Result<()> {
    let [(_, kind), (_, address), (_, chain), (_, fee)] = memos else {
        return Err(unexpected_memos(action, memos));
    };
    let keys = memos.iter().map(|(key, _)| key.as_slice());
    if keys.ne(TRANSFER_MEMO_KEYS.map(str::as_bytes)) || kind != b"interchain_transfer" {
        return Err(unexpected_memos(action, memos));
    }
    let recipient = request.recipient.parse::<Address>().ok();
    let named = std::str::from_utf8(address)
        .ok()
        .and_then(|address| address.parse::<Address>().ok());
    if named.is_none() || named != recipient {
        bail!(
            "payment '{}' sends to {}, not the recipient {}",
            action.id,
            String::from_utf8_lossy(address),
            request.recipient
        );
    }
    if chain != door.destination_chain.as_bytes() {
        bail!(
            "payment '{}' sends to chain {}, not {}",
            action.id,
            String::from_utf8_lossy(chain),
            door.destination_chain
        );
    }
    let fee = parse_amount(&String::from_utf8_lossy(fee))?;
    if fee > max_fee {
        bail!("the payment pays a {fee} drop relayer fee, above the {max_fee} drop cap");
    }
    Ok(())
}

fn unexpected_memos(action: &Action, memos: &[MemoBytes]) -> eyre::Report {
    eyre!(
        "payment '{}' carries memos [{}], expected an interchain transfer's {} without a payload",
        action.id,
        memos
            .iter()
            .map(|(key, _)| String::from_utf8_lossy(key))
            .collect::<Vec<_>>()
            .join(", "),
        TRANSFER_MEMO_KEYS.join(", ")
    )
}

/// The payment the sender signs: the checked fields and memos, and nothing
/// else, so the flags stay clear.
fn payment_transaction(
    sender: &str,
    door: XrplDoor,
    drops: &str,
    memos: Vec<MemoBytes>,
) -> Result<PaymentTransaction> {
    let drops: u64 = drops
        .parse()
        .wrap_err_with(|| format!("{drops} drops is not a payable amount"))?;
    let amount = Amount::drops(drops).map_err(|error| eyre!("{drops} drops: {error}"))?;
    let mut transaction =
        PaymentTransaction::new(parse_address(sender)?, amount, parse_address(door.account)?);
    transaction.common.memos = memos
        .into_iter()
        .map(|(key, value)| Memo {
            memo_type: Blob(key),
            memo_data: Blob(value),
            memo_format: None,
        })
        .collect();
    Ok(transaction)
}

/// The fees the quote charges as transaction value.
fn transaction_value_fee(fees: &Fees) -> Result<U256> {
    [&fees.gas, &fees.user, &fees.integrator]
        .into_iter()
        .flatten()
        .filter(|fee| fee.payment_method == PaymentMethod::TxValue)
        .try_fold(U256::ZERO, |total, fee| {
            Ok(total.saturating_add(parse_amount(&fee.amount)?))
        })
}

fn is_destination_token(plan: &RoutePlan, token: &str) -> bool {
    if plan.delivers_to_solana() {
        token == plan.to.token
    } else {
        same_evm_address(token, plan.to.token)
    }
}

/// The same string, or EVM addresses equal in any case.
fn same_token(left: &str, right: &str) -> bool {
    left == right || same_evm_address(left, right)
}

fn same_evm_address(left: &str, right: &str) -> bool {
    matches!(
        (left.parse::<Address>(), right.parse::<Address>()),
        (Ok(left), Ok(right)) if left == right
    )
}

#[cfg(test)]
mod tests {
    use alloy::hex;
    use alloy::primitives::address;
    use serde_json::{Value, json};

    use xrpl_types::AccountId;

    use super::*;
    use crate::commands::intents::rfq_test::routes::Intake;
    use crate::commands::intents::rfq_test::types::{Recipient, RfqRoute, RfqSource, Sender};
    use crate::types::Network;

    const FUJI: &str = "eip155:43113";
    const APP: Address = address!("0xe4f05a0D5541C03d07f5175147E92D796Cae8db6");
    const SENDER: Address = address!("0x000000000000000000000000000000000000dEaD");
    const FEE: u64 = 1_659_274_949_722_628;

    fn plan(route: RfqRoute) -> RoutePlan {
        RoutePlan::resolve(Network::Testnet, route, RfqSource::Avalanche).unwrap()
    }

    fn request(plan: &RoutePlan) -> QuoteRequest {
        let recipient = if plan.delivers_to_solana() {
            Recipient::Solana(
                "9WzDXwBbmkg8ZTbNMqUxvQRAyrZzDsGYdLVL9zYtAWWM"
                    .parse()
                    .unwrap(),
            )
        } else {
            Recipient::Evm(SENDER)
        };
        plan.quote_request(plan.amount(None), Sender::Evm(SENDER), recipient)
    }

    fn approve_data(spender: Address, amount: U256) -> String {
        format!(
            "0x{}",
            hex::encode(ERC20::approveCall { spender, amount }.abi_encode())
        )
    }

    fn action(id: &str, kind: &str, to: &str, data: &str, value: &str) -> Value {
        json!({
            "id": id,
            "label": id,
            "type": kind,
            "chain": FUJI,
            "payload": {
                "type": "evm_transaction",
                "from": SENDER.to_string(),
                "to": to,
                "data": data,
                "value": value
            }
        })
    }

    /// The quote rfq-api returns for the route: an approval when the source
    /// is a token, then the AxelarApp transaction paying the fee as value.
    fn quote_json(plan: &RoutePlan) -> Value {
        let request = request(plan);
        let amount = parse_amount(&request.amount).unwrap();
        let mut actions = Vec::new();
        let mut value = U256::from(FEE);
        if plan.spends_native() {
            value += amount;
        } else {
            actions.push(action(
                "approve",
                "approval",
                plan.from.token,
                &approve_data(APP, amount),
                "0",
            ));
        }
        actions.push(action(
            "transfer",
            "transaction",
            &APP.to_string(),
            "0x9a985d99",
            &value.to_string(),
        ));
        json!({
            "quoteId": "its_quote",
            "selectionReason": "only_route",
            "backend": { "type": "its", "name": "axelar", "tracking": {}, "metadata": {} },
            "estimatedTimeSeconds": 60,
            "validity": { "type": "expires_at", "quoteExpiresAt": "2026-11-13T23:02:45Z" },
            "input": { "chain": FUJI, "token": plan.from.token, "amount": request.amount },
            "output": {
                "chain": plan.to.chain.caip2,
                "token": plan.to.token,
                "amount": request.amount,
                "minimumAmount": request.amount
            },
            "fees": {
                "integrator": null,
                "user": {
                    "amount": FEE.to_string(),
                    "paymentMethod": "tx_value",
                    "quoteTreatment": "outside_quote",
                    "token": { "chain": FUJI, "symbol": "AVAX", "type": "native" }
                }
            },
            "actions": actions
        })
    }

    fn check(plan: &RoutePlan, quote: &Value) -> Result<Vec<TransactionRequest>> {
        let quote: Quote = serde_json::from_value(quote.clone()).unwrap();
        checked_requests(&quote, plan, APP, &request(plan), SENDER)
    }

    fn rejected(plan: &RoutePlan, edit: impl FnOnce(&mut Value)) -> String {
        let mut quote = quote_json(plan);
        edit(&mut quote);
        check(plan, &quote).unwrap_err().to_string()
    }

    #[test]
    fn accepts_the_quotes_rfq_api_returns_for_every_route() {
        for route in [
            RfqRoute::Its,
            RfqRoute::NativeWrap,
            RfqRoute::Gateway,
            RfqRoute::Solana,
        ] {
            let plan = plan(route);
            let requests = check(&plan, &quote_json(&plan)).unwrap();
            assert_eq!(requests.len(), if plan.spends_native() { 1 } else { 2 });
            assert_eq!(
                requests
                    .last()
                    .and_then(|request| request.to?.to().copied()),
                Some(APP)
            );
        }
    }

    #[test]
    fn refuses_a_quote_for_another_input_or_destination() {
        let its = plan(RfqRoute::Its);
        assert!(rejected(&its, |quote| quote["input"]["amount"] = json!("1")).contains("takes"));
        assert!(
            rejected(&its, |quote| quote["input"]["token"] =
                json!(APP.to_string()))
            .contains("takes")
        );
        assert!(
            rejected(&its, |quote| quote["output"]["token"] =
                json!(APP.to_string()))
            .contains("delivers")
        );
        let solana = plan(RfqRoute::Solana);
        assert!(
            rejected(&solana, |quote| {
                quote["output"]["token"] = json!(solana.to.token.to_lowercase());
            })
            .contains("delivers")
        );
    }

    #[test]
    fn refuses_any_other_action_shape() {
        let its = plan(RfqRoute::Its);
        assert!(
            rejected(&its, |quote| {
                let actions = quote["actions"].as_array_mut().unwrap();
                actions.reverse();
            })
            .contains("expected an optional approval")
        );
        assert!(
            rejected(&its, |quote| {
                let transfer = quote["actions"][1].clone();
                quote["actions"].as_array_mut().unwrap().push(transfer);
            })
            .contains("expected an optional approval")
        );
        assert!(
            rejected(&its, |quote| quote["actions"] = json!([])).contains("expected an optional")
        );
        let native = plan(RfqRoute::NativeWrap);
        assert!(
            rejected(&native, |quote| {
                let approval = action(
                    "approve",
                    "approval",
                    its.from.token,
                    &approve_data(APP, U256::from(1u8)),
                    "0",
                );
                quote["actions"].as_array_mut().unwrap().insert(0, approval);
            })
            .contains("native gas")
        );
    }

    #[test]
    fn every_action_must_come_from_the_sender() {
        let its = plan(RfqRoute::Its);
        assert!(
            rejected(&its, |quote| {
                quote["actions"][0]["payload"]
                    .as_object_mut()
                    .unwrap()
                    .remove("from");
            })
            .contains("names no sender")
        );
        assert!(
            rejected(&its, |quote| {
                quote["actions"][1]["payload"]["from"] = json!(APP.to_string());
            })
            .contains("does not match")
        );
    }

    #[test]
    fn the_transaction_must_call_the_axelar_app_within_the_fee_cap() {
        let its = plan(RfqRoute::Its);
        assert!(
            rejected(&its, |quote| {
                quote["actions"][1]["payload"]["to"] = json!(its.from.token);
            })
            .contains("AxelarApp")
        );
        assert!(
            rejected(&its, |quote| {
                quote["actions"][1]["payload"]["value"] = json!((FEE + 1).to_string());
            })
            .contains("more than")
        );
        assert!(
            rejected(&its, |quote| {
                quote["fees"]["user"]["amount"] = json!("250000000000000001");
                quote["actions"][1]["payload"]["value"] = json!("250000000000000001");
            })
            .contains("above the")
        );
        let native = plan(RfqRoute::NativeWrap);
        let deposit = native.amount(None);
        assert!(
            rejected(&native, |quote| {
                quote["actions"][0]["payload"]["value"] =
                    json!((deposit + U256::from(FEE + 1)).to_string());
            })
            .contains("more than")
        );
    }

    #[test]
    fn the_approval_must_be_exactly_the_input_to_the_axelar_app() {
        let its = plan(RfqRoute::Its);
        let amount = its.amount(None);
        for edit in [
            json!({ "data": approve_data(APP, amount + U256::from(1u8)) }),
            json!({ "data": approve_data(Address::from([7u8; 20]), amount) }),
            json!({ "to": APP.to_string() }),
            json!({ "value": "1" }),
            json!({ "data": "0x095ea7b3" }),
        ] {
            let message = rejected(&its, |quote| {
                for (key, value) in edit.as_object().unwrap() {
                    quote["actions"][0]["payload"][key] = value.clone();
                }
            });
            assert!(
                message.contains("is not an approval of exactly"),
                "{message}"
            );
        }
    }

    fn status(output: &Value, source_tx: &str) -> StatusResponse {
        serde_json::from_value(json!({
            "quoteId": "its_quote",
            "state": "DONE",
            "backend": { "type": "its", "name": "axelar", "tracking": {}, "metadata": {} },
            "source": {
                "chain": FUJI,
                "txHash": source_tx,
                "messageId": "0xmessage-1",
                "timestamp": "2026-11-13T23:02:45Z"
            },
            "destination": null,
            "output": output,
            "refund": null,
            "details": {}
        }))
        .unwrap()
    }

    #[test]
    fn done_must_report_our_transaction_and_the_quoted_output() {
        let solana = plan(RfqRoute::Solana);
        let quote: Quote = serde_json::from_value(quote_json(&solana)).unwrap();
        let sent = [TxHash::from([3u8; 32])];
        let ours = sent[0].to_string();
        let delivered = |token: &str, amount: &str| json!({ "chain": solana.to.chain.caip2, "token": token, "amount": amount });
        let amount = quote.output.amount.clone();

        let check = |status: &StatusResponse| check_delivery(status, &solana, &quote, &sent);
        assert!(check(&status(&delivered(solana.to.token, &amount), &ours)).is_ok());
        assert!(
            check(&status(
                &delivered(solana.to.token, &amount),
                &TxHash::ZERO.to_string()
            ))
            .is_err()
        );
        assert!(
            check(&status(
                &delivered(&solana.to.token.to_lowercase(), &amount),
                &ours
            ))
            .is_err()
        );
        assert!(check(&status(&delivered(solana.to.token, "1"), &ours)).is_err());
        assert!(check(&status(&Value::Null, &ours)).is_err());
    }

    const XRPL_SENDER: &str = "rBvQuuMB6DRd13LMaAyVEWY7eBk71BjC7U";
    const XRPL_RECIPIENT: Address = address!("0x0dc4d6b34a2d54c48c6dccd203e3de3f1f1ddb25");
    const XRPL_AMOUNT: u64 = 500_000_018;

    fn xrpl_plan() -> (RoutePlan, XrplDoor) {
        let plan =
            RoutePlan::resolve(Network::Mainnet, RfqRoute::Xrpl, RfqSource::Avalanche).unwrap();
        let Intake::XrplDoor(door) = plan.intake else {
            panic!("the xrpl route pays a door account");
        };
        (plan, door)
    }

    fn xrpl_request(plan: &RoutePlan) -> QuoteRequest {
        plan.quote_request(
            U256::from(XRPL_AMOUNT),
            Sender::Xrpl(AccountId::from_address(XRPL_SENDER).unwrap()),
            Recipient::Evm(XRPL_RECIPIENT),
        )
    }

    fn memo(key: &str, value: &str) -> Value {
        json!({ "Memo": { "MemoType": hex::encode(key), "MemoData": hex::encode(value) } })
    }

    /// rfq-api's quote for the live mainnet transfer its own tests replay
    /// (payment 216827714E...): 500000018 drops from rBvQ... to the door,
    /// 50000 of them the relayer fee, delivered to 0x0dc4...db25 on xrpl-evm.
    fn xrpl_quote_json() -> Value {
        json!({
            "quoteId": "its_xrpl_quote",
            "selectionReason": "only_route",
            "backend": { "type": "its", "name": "axelar", "tracking": {}, "metadata": {} },
            "estimatedTimeSeconds": 40,
            "validity": { "type": "expires_at", "quoteExpiresAt": "2026-11-13T23:02:45Z" },
            "input": { "chain": "xrpl:0", "token": "XRP", "amount": "500000018" },
            "output": {
                "chain": "eip155:1440000",
                "token": "0xEeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE",
                "amount": "499950018000000000000",
                "minimumAmount": "499950018000000000000"
            },
            "fees": {
                "integrator": null,
                "user": {
                    "amount": "50000",
                    "paymentMethod": "input_token",
                    "quoteTreatment": "included_in_quote",
                    "token": { "chain": "xrpl:0", "symbol": "XRP", "type": "native" }
                }
            },
            "actions": [{
                "id": "transfer",
                "label": "Bridge via Axelar",
                "type": "transaction",
                "chain": "xrpl:0",
                "payload": {
                    "type": "xrpl_payment",
                    "transaction": {
                        "TransactionType": "Payment",
                        "Account": XRPL_SENDER,
                        "Destination": "rfmS3zqrQrka8wVyhXifEeyTwe8AMz2Yhw",
                        "Amount": "500000018",
                        "Flags": 0,
                        "Memos": [
                            {
                                "Memo": {
                                    "MemoType": "74797065",
                                    "MemoData": "696e746572636861696e5f7472616e73666572"
                                }
                            },
                            {
                                "Memo": {
                                    "MemoType": "64657374696e6174696f6e5f61646472657373",
                                    "MemoData": "30646334643662333461326435346334386336646363643230336533646533663166316464623235"
                                }
                            },
                            {
                                "Memo": {
                                    "MemoType": "64657374696e6174696f6e5f636861696e",
                                    "MemoData": "7872706c2d65766d"
                                }
                            },
                            {
                                "Memo": {
                                    "MemoType": "6761735f6665655f616d6f756e74",
                                    "MemoData": "3530303030"
                                }
                            }
                        ]
                    }
                }
            }]
        })
    }

    fn check_xrpl(quote: &Value) -> Result<CheckedPayment> {
        let (plan, door) = xrpl_plan();
        let quote: Quote = serde_json::from_value(quote.clone()).unwrap();
        checked_payment(&quote, &plan, door, &xrpl_request(&plan))
    }

    fn xrpl_rejected(edit: impl FnOnce(&mut Value)) -> String {
        let mut quote = xrpl_quote_json();
        edit(&mut quote);
        check_xrpl(&quote).unwrap_err().to_string()
    }

    fn payment(quote: &mut Value) -> &mut Value {
        &mut quote["actions"][0]["payload"]["transaction"]
    }

    #[test]
    fn accepts_the_payment_rfq_api_returns_for_the_xrpl_route() {
        let checked = check_xrpl(&xrpl_quote_json()).unwrap();
        let transaction = checked.transaction;

        assert_eq!(checked.action, "transfer");
        assert_eq!(transaction.common.account.to_address(), XRPL_SENDER);
        assert_eq!(
            transaction.destination.to_address(),
            "rfmS3zqrQrka8wVyhXifEeyTwe8AMz2Yhw"
        );
        assert_eq!(transaction.amount, Amount::drops(XRPL_AMOUNT).unwrap());
        assert!(transaction.flags.is_empty());
        let memos: Vec<(Vec<u8>, Vec<u8>)> = transaction
            .common
            .memos
            .into_iter()
            .map(|memo| (memo.memo_type.0, memo.memo_data.0))
            .collect();
        assert_eq!(
            memos,
            [
                ("type", "interchain_transfer"),
                (
                    "destination_address",
                    "0dc4d6b34a2d54c48c6dccd203e3de3f1f1ddb25"
                ),
                ("destination_chain", "xrpl-evm"),
                ("gas_fee_amount", "50000"),
            ]
            .map(|(key, value)| (key.as_bytes().to_vec(), value.as_bytes().to_vec()))
        );
    }

    #[test]
    fn refuses_a_payment_from_another_account_or_to_another_door_or_amount() {
        for (edit, expected) in [
            (
                json!({ "Account": "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh" }),
                "not the sender",
            ),
            (
                json!({ "Destination": "rNrjh1KGZk2jBR3wPfAQnoidtFFYQKbQn2" }),
                "not the door account",
            ),
            (json!({ "Amount": "500000017" }), "not the requested"),
            (
                json!({ "Amount": { "currency": "XRP", "issuer": XRPL_SENDER, "value": "500" } }),
                "issued token",
            ),
            (json!({ "Flags": 2_147_483_648u32 }), "flags 0x80000000"),
        ] {
            let message = xrpl_rejected(|quote| {
                for (key, value) in edit.as_object().unwrap() {
                    payment(quote)[key] = value.clone();
                }
            });
            assert!(message.contains(expected), "{message}");
        }
    }

    #[test]
    fn refuses_memos_other_than_a_transfer_to_the_recipient_within_the_fee_cap() {
        for (index, memo, expected) in [
            (
                1,
                memo(
                    "destination_address",
                    "000000000000000000000000000000000000dead",
                ),
                "not the recipient",
            ),
            (
                1,
                memo("destination_address", "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh"),
                "not the recipient",
            ),
            (2, memo("destination_chain", "ethereum"), "not xrpl-evm"),
            (
                3,
                memo("gas_fee_amount", "500001"),
                "above the 500000 drop cap",
            ),
            (
                0,
                memo("type", "interchain_transfer_with_data"),
                "expected an interchain transfer",
            ),
            (
                2,
                memo("destination_address", "xrpl-evm"),
                "expected an interchain transfer",
            ),
        ] {
            let message = xrpl_rejected(|quote| payment(quote)["Memos"][index] = memo);
            assert!(message.contains(expected), "{message}");
        }
        let with_payload = xrpl_rejected(|quote| {
            payment(quote)["Memos"]
                .as_array_mut()
                .unwrap()
                .push(memo("payload", "data"));
        });
        assert!(with_payload.contains("without a payload"), "{with_payload}");
        let short = xrpl_rejected(|quote| {
            payment(quote)["Memos"].as_array_mut().unwrap().pop();
        });
        assert!(short.contains("carries memos [type, destination_address, destination_chain]"));
        let not_hex =
            xrpl_rejected(|quote| payment(quote)["Memos"][0]["Memo"]["MemoData"] = json!("zz"));
        assert!(not_hex.contains("not hex"), "{not_hex}");
    }

    #[test]
    fn refuses_anything_but_one_xrpl_payment_on_the_xrp_ledger() {
        let evm = xrpl_rejected(|quote| {
            quote["actions"][0]["payload"] = json!({
                "type": "evm_transaction",
                "to": APP.to_string(),
                "data": "0x",
                "value": "0"
            });
        });
        assert!(evm.contains("not an XRPL payment"), "{evm}");
        let twice = xrpl_rejected(|quote| {
            let action = quote["actions"][0].clone();
            quote["actions"].as_array_mut().unwrap().push(action);
        });
        assert!(twice.contains("expected one transaction"), "{twice}");
        let elsewhere = xrpl_rejected(|quote| quote["actions"][0]["chain"] = json!("xrpl:1"));
        assert!(elsewhere.contains("runs on xrpl:1"), "{elsewhere}");
        let other_input = xrpl_rejected(|quote| quote["input"]["token"] = json!("xrp"));
        assert!(other_input.contains("takes"), "{other_input}");
    }

    #[test]
    fn done_matches_the_xrpl_payment_by_its_hash_in_any_case() {
        let (plan, _) = xrpl_plan();
        let quote: Quote = serde_json::from_value(xrpl_quote_json()).unwrap();
        let sent: TxHash = "216827714EB127FA6167AC19D0A359B14C2770CDB408474E0280219D14DB81A9"
            .parse()
            .unwrap();
        let status = |source_tx: &str| -> StatusResponse {
            serde_json::from_value(json!({
                "quoteId": "its_xrpl_quote",
                "state": "DONE",
                "backend": { "type": "its", "name": "axelar", "tracking": {}, "metadata": {} },
                "source": {
                    "chain": "xrpl:0",
                    "txHash": source_tx,
                    "messageId": "0x216827714eb127fa6167ac19d0a359b14c2770cdb408474e0280219d14db81a9",
                    "timestamp": "2026-11-13T23:02:45Z"
                },
                "destination": null,
                "output": quote.output,
                "refund": null,
                "details": {}
            }))
            .unwrap()
        };

        let axelarscan = "216827714eb127fa6167ac19d0a359b14c2770cdb408474e0280219d14db81a9";
        assert!(check_delivery(&status(axelarscan), &plan, &quote, &[sent]).is_ok());
        let other = "316827714eb127fa6167ac19d0a359b14c2770cdb408474e0280219d14db81a9";
        assert!(check_delivery(&status(other), &plan, &quote, &[sent]).is_err());
    }
}
