//! Drop RPC endpoints that do not answer before a run relies on them.
//!
//! A private RPC that silently stops answering (testnet endpoints unreachable
//! from the GitHub runners, cron run 49545205431) costs every call a full
//! request timeout, and fails outright any path that holds a single URL.
//! One short liveness call per candidate, in order, lets callers start from
//! the first endpoint that answers and keep the rest as failover.

use std::future::Future;
use std::time::Duration;

use serde_json::{Value, json};

/// Deadline for one liveness call. Well under the 30 s request timeout, so a
/// black-holed endpoint is detected without stalling the run.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// A healthy endpoint that blips once is still preferred.
const PROBE_ATTEMPTS: u32 = 2;

/// The RPC protocol an endpoint speaks, which decides the liveness call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RpcFamily {
    Evm,
    Solana,
    Sui,
    Stellar,
    Xrpl,
}

impl RpcFamily {
    /// The family for a chains-config `chainType`.
    pub fn from_chain_type(chain_type: &str) -> Option<Self> {
        match chain_type {
            "evm" => Some(Self::Evm),
            "svm" => Some(Self::Solana),
            "sui" => Some(Self::Sui),
            "stellar" => Some(Self::Stellar),
            "xrpl" => Some(Self::Xrpl),
            _ => None,
        }
    }
}

/// `candidates` starting from the first one that answers a liveness call.
/// Endpoints before it are dropped with a warning naming `chain` (never the
/// URL). When none answers, all are kept so the caller's own retries report
/// the real error.
pub async fn skip_unreachable(
    family: RpcFamily,
    chain: &str,
    candidates: Vec<String>,
) -> Vec<String> {
    skip_unreachable_with(chain, candidates, |url| async move {
        answers(family, &url).await
    })
    .await
}

async fn skip_unreachable_with<F, Fut>(
    chain: &str,
    candidates: Vec<String>,
    probe: F,
) -> Vec<String>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = bool>,
{
    for (index, url) in candidates.iter().enumerate() {
        if probe(url.clone()).await {
            if index > 0 {
                crate::ui::warn(&format!(
                    "{chain}: RPC endpoint 1 of {} did not answer; using endpoint {}",
                    candidates.len(),
                    index + 1,
                ));
            }
            return candidates.into_iter().skip(index).collect();
        }
    }
    candidates
}

async fn answers(family: RpcFamily, url: &str) -> bool {
    for _ in 0..PROBE_ATTEMPTS {
        let answered = match json_rpc_liveness_request(family) {
            Some(request) => json_rpc_answers(url, &request).await,
            None => crate::sui::endpoint_answers(url, PROBE_TIMEOUT).await,
        };
        if answered {
            return true;
        }
    }
    false
}

/// The cheapest read each JSON-RPC family serves. Sui speaks gRPC instead.
fn json_rpc_liveness_request(family: RpcFamily) -> Option<Value> {
    match family {
        RpcFamily::Evm => {
            Some(json!({"jsonrpc": "2.0", "id": 1, "method": "eth_chainId", "params": []}))
        }
        RpcFamily::Solana => Some(json!({"jsonrpc": "2.0", "id": 1, "method": "getSlot"})),
        RpcFamily::Stellar => Some(json!({"jsonrpc": "2.0", "id": 1, "method": "getLatestLedger"})),
        RpcFamily::Xrpl => Some(json!({"method": "server_info", "params": [{}]})),
        RpcFamily::Sui => None,
    }
}

async fn json_rpc_answers(url: &str, request: &Value) -> bool {
    let response = crate::http::client()
        .post(url)
        .timeout(PROBE_TIMEOUT)
        .json(request)
        .send()
        .await;
    match response {
        Ok(response) => response
            .json::<Value>()
            .await
            .is_ok_and(|body| carries_result(&body)),
        Err(_) => false,
    }
}

/// A JSON-RPC body with a `result`. XRPL reports failures inside `result`
/// with `status: "error"`.
fn carries_result(body: &Value) -> bool {
    match body.get("result") {
        None | Some(Value::Null) => false,
        Some(result) => result.get("status").and_then(Value::as_str) != Some("error"),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{carries_result, skip_unreachable_with};

    fn urls(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[tokio::test]
    async fn a_dead_private_endpoint_is_dropped_for_the_config_rpc() {
        let kept = skip_unreachable_with("chain", urls(&["private", "public"]), |url| async move {
            url == "public"
        })
        .await;

        assert_eq!(kept, urls(&["public"]));
    }

    #[tokio::test]
    async fn a_live_private_endpoint_keeps_the_config_rpc_as_failover() {
        let kept = skip_unreachable_with("chain", urls(&["private", "public"]), |url| async move {
            url == "private"
        })
        .await;

        assert_eq!(kept, urls(&["private", "public"]));
    }

    #[tokio::test]
    async fn endpoints_after_the_first_live_one_are_not_probed() {
        let probed = std::sync::Mutex::new(Vec::new());
        skip_unreachable_with("chain", urls(&["private", "public"]), |url| {
            probed.lock().unwrap().push(url.clone());
            async move { url == "private" }
        })
        .await;

        assert_eq!(*probed.lock().unwrap(), urls(&["private"]));
    }

    #[tokio::test]
    async fn every_endpoint_is_kept_when_none_answers() {
        let kept =
            skip_unreachable_with("chain", urls(&["private", "public"]), |_| async { false }).await;

        assert_eq!(kept, urls(&["private", "public"]));
    }

    #[test]
    fn a_result_counts_as_an_answer_unless_it_reports_an_error() {
        assert!(carries_result(
            &json!({"jsonrpc": "2.0", "id": 1, "result": "0x1"})
        ));
        assert!(carries_result(&json!({"result": {"status": "success"}})));
        assert!(!carries_result(&json!({"result": {"status": "error"}})));
        assert!(!carries_result(
            &json!({"jsonrpc": "2.0", "id": 1, "result": null})
        ));
        assert!(!carries_result(
            &json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32000, "message": "x"}})
        ));
    }
}
