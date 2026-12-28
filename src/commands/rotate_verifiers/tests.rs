use std::collections::BTreeSet;

use alloy::primitives::{Address, B256, Bytes, LogData, address};
use alloy::rpc::types::Log;
use alloy::sol_types::SolEvent;
use clap::Parser;
use serde_json::json;

use super::gateway::{SignersRotated, signers_rotated_index};
use super::types::{Resume, SetChange, VerificationStatus, VerifierSetResponse};
use crate::cli::{Cli, Commands};

const GATEWAY: Address = address!("0xD8346AEAaE536e2A98A7B2992CE32E58bd76EC3c");

fn set(addresses: &[&str]) -> BTreeSet<String> {
    addresses.iter().map(|a| (*a).to_string()).collect()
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
    let change = SetChange::between(&set(&["a", "b"]), &set(&["b", "c"]));
    assert_eq!(change.added, ["c"]);
    assert_eq!(change.removed, ["a"]);
    assert!(!change.is_empty());
    assert!(SetChange::between(&set(&["a"]), &set(&["a"])).is_empty());
}

#[test]
fn verifier_set_keeps_the_prover_wire_shape() {
    let wire = json!({
        "signers": {
            "axelar1a": {
                "address": "axelar1a",
                "weight": "1",
                "pub_key": { "ecdsa": "02ab" }
            }
        },
        "threshold": "1",
        "created_at": 36_850_580_u64
    });
    let response: VerifierSetResponse =
        serde_json::from_value(json!({ "id": "ff", "verifier_set": wire })).unwrap();
    assert_eq!(serde_json::to_value(&response.verifier_set).unwrap(), wire);
    let absent: Option<VerifierSetResponse> = serde_json::from_value(json!(null)).unwrap();
    assert!(absent.is_none());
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
fn cli_reports_by_default_and_resumes_from_one_flag() {
    let parse = |extra: &[&str]| {
        let mut args = vec!["axe", "rotate-verifiers", "mainnet", "arc", "robinhood"];
        args.extend(extra);
        Cli::try_parse_from(args)
    };
    let Commands::RotateVerifiers {
        chains,
        apply,
        session,
        rotation_tx,
        ..
    } = parse(&[]).unwrap().command
    else {
        panic!("wrong command")
    };
    assert_eq!(chains, ["arc", "robinhood"]);
    assert!(!apply);
    assert_eq!(Resume::from_flags(session, rotation_tx), Resume::Fresh);

    let Commands::RotateVerifiers { session, .. } = parse(&["--session", "44782"]).unwrap().command
    else {
        panic!("wrong command")
    };
    assert_eq!(
        Resume::from_flags(session, None),
        Resume::Session("44782".to_string())
    );

    let tx = format!("{:#x}", B256::repeat_byte(1));
    assert!(parse(&["--session", "1", "--rotation-tx", &tx]).is_err());
    assert!(Cli::try_parse_from(["axe", "rotate-verifiers", "mainnet"]).is_err());
}
