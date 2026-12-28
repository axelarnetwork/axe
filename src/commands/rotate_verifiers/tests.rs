use std::collections::BTreeMap;

use alloy::primitives::{Address, B256, Bytes, LogData, address};
use alloy::rpc::types::Log;
use alloy::sol_types::SolEvent;
use clap::Parser;
use serde_json::json;

use super::gateway::{SignersRotated, signers_rotated_index};
use super::prover::is_missing_key;
use super::types::{
    MessageId, ProofPayload, ProofResponse, ProofStatus, PubKey, Relay, Resume, SessionId,
    SetChange, Signer, VerificationStatus, VerifierSetResponse,
};
use crate::cli::{Cli, Commands};

const GATEWAY: Address = address!("0xD8346AEAaE536e2A98A7B2992CE32E58bd76EC3c");

/// Signers keyed by address, each `(address, public key)` with weight 1.
fn signers(entries: &[(&str, &str)]) -> BTreeMap<String, Signer> {
    entries
        .iter()
        .map(|(address, key)| {
            let signer = Signer {
                address: (*address).to_string(),
                weight: "1".to_string(),
                pub_key: PubKey::Ecdsa((*key).to_string()),
            };
            ((*address).to_string(), signer)
        })
        .collect()
}

fn verifier_set_wire() -> serde_json::Value {
    json!({
        "signers": {
            "axelar1a": {
                "address": "axelar1a",
                "weight": "1",
                "pub_key": { "ecdsa": "02ab" }
            }
        },
        "threshold": "1",
        "created_at": 36_850_580_u64
    })
}

fn log(emitter: Address, topic0: B256) -> Log {
    Log {
        inner: alloy::primitives::Log {
            address: emitter,
            data: LogData::new_unchecked(vec![topic0], Bytes::new()),
        },
        ..Default::default()
    }
}

#[test]
fn change_lists_added_and_removed_verifiers() {
    let current = signers(&[("a", "01"), ("b", "02")]);
    let change = SetChange::between(&current, &signers(&[("b", "02"), ("c", "03")]));
    assert_eq!(change.added, ["c"]);
    assert_eq!(change.removed, ["a"]);
    assert!(change.changed.is_empty());
    assert!(!change.is_empty());
    assert!(SetChange::between(&current, &current).is_empty());
}

#[test]
fn change_sees_a_new_key_under_the_same_address() {
    let current = signers(&[("a", "01"), ("b", "02")]);
    let change = SetChange::between(&current, &signers(&[("a", "01"), ("b", "ff")]));
    assert!(change.added.is_empty() && change.removed.is_empty());
    assert_eq!(change.changed, ["b"]);
    assert!(!change.is_empty());
}

#[test]
fn verifier_set_keeps_the_prover_wire_shape() {
    let wire = verifier_set_wire();
    let response: VerifierSetResponse =
        serde_json::from_value(json!({ "id": "ff", "verifier_set": wire })).unwrap();
    assert_eq!(serde_json::to_value(&response.verifier_set).unwrap(), wire);
    let absent: Option<VerifierSetResponse> = serde_json::from_value(json!(null)).unwrap();
    assert!(absent.is_none());
}

#[test]
fn proof_tells_a_rotation_from_a_message_batch() {
    let rotation: ProofResponse = serde_json::from_value(json!({
        "multisig_session_id": "44782",
        "message_ids": [],
        "payload": { "verifier_set": verifier_set_wire() },
        "status": { "completed": { "execute_data": "abcd" } }
    }))
    .unwrap();
    assert!(matches!(rotation.payload, ProofPayload::VerifierSet(_)));
    assert!(matches!(
        rotation.status,
        ProofStatus::Completed { execute_data } if execute_data == "abcd"
    ));
    let batch: ProofResponse = serde_json::from_value(json!({
        "multisig_session_id": "44783",
        "message_ids": [{ "source_chain": "arc", "message_id": "0x01-0" }],
        "payload": { "messages": [{ "cc_id": { "source_chain": "arc" } }] },
        "status": "pending"
    }))
    .unwrap();
    assert!(matches!(batch.payload, ProofPayload::Messages(_)));
    assert!(matches!(batch.status, ProofStatus::Pending));
}

#[test]
fn missing_key_is_told_from_other_query_failures() {
    // The multisig's answer for a verifier with no key, cut as the LCD client cuts it.
    assert!(is_missing_key(
        r#"{"code":2,"message":"type: cosmwasm_std::hex_binary::HexBinary; key: [00, 08, 70"#
    ));
    assert!(!is_missing_key("<html>502 Bad Gateway</html>"));
}

#[test]
fn ids_keep_the_spelling_the_hub_expects() {
    let session: SessionId = "44782".parse().unwrap();
    assert_eq!(session.to_string(), "44782");
    assert!("0x1f".parse::<SessionId>().is_err());
    let message_id = MessageId {
        tx_hash: B256::repeat_byte(0xab),
        log_index: 3,
    };
    assert_eq!(message_id.to_string(), format!("0x{}-3", "ab".repeat(32)));
}

#[test]
fn verification_status_reads_the_contract_spelling() {
    for (wire, status) in [
        (
            "succeeded_on_source_chain",
            VerificationStatus::SucceededOnSourceChain,
        ),
        ("in_progress", VerificationStatus::InProgress),
        ("unknown", VerificationStatus::Unknown),
    ] {
        let parsed: VerificationStatus = serde_json::from_value(json!(wire)).unwrap();
        assert_eq!(parsed, status);
    }
}

#[test]
fn rotation_event_is_found_by_its_position_in_the_transaction() {
    let other_topic = B256::repeat_byte(7);
    let logs = [
        log(GATEWAY, other_topic),
        log(Address::ZERO, SignersRotated::SIGNATURE_HASH),
        log(GATEWAY, SignersRotated::SIGNATURE_HASH),
    ];
    assert_eq!(signers_rotated_index(&logs, GATEWAY), Some(2));
    assert_eq!(signers_rotated_index(&logs[..2], GATEWAY), None);
}

#[test]
fn cli_waits_for_the_relayer_unless_told_to_relay() {
    let relay_of = |extra: &[&str]| {
        let mut args = vec!["axe", "rotate-verifiers", "mainnet", "arc", "robinhood"];
        args.extend(extra);
        let Commands::RotateVerifiers {
            chains,
            apply,
            relay,
            session,
            rotation_tx,
            ..
        } = Cli::try_parse_from(args)?.command
        else {
            panic!("wrong command")
        };
        assert_eq!(chains, ["arc", "robinhood"]);
        Ok::<_, clap::Error>((apply, Relay::from_flags(relay, session, rotation_tx)))
    };
    assert_eq!(relay_of(&[]).unwrap(), (false, Relay::Network));
    assert_eq!(relay_of(&["--apply"]).unwrap(), (true, Relay::Network));
    assert_eq!(
        relay_of(&["--relay"]).unwrap().1,
        Relay::Manual(Resume::Fresh)
    );
    assert_eq!(
        relay_of(&["--session", "44782"]).unwrap().1,
        Relay::Manual(Resume::Session("44782".parse().unwrap()))
    );
    let tx = B256::repeat_byte(1);
    assert_eq!(
        relay_of(&["--rotation-tx", &format!("{tx:#x}")]).unwrap().1,
        Relay::Manual(Resume::RotationTx(tx))
    );
    assert!(relay_of(&["--session", "1", "--rotation-tx", &format!("{tx:#x}")]).is_err());
    assert!(relay_of(&["--session", "not-a-session"]).is_err());
    assert!(Cli::try_parse_from(["axe", "rotate-verifiers", "mainnet"]).is_err());
}
