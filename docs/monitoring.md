# Monitoring (`axe verifiers`, `axe verifier-votes`, `axe rotate-verifiers`, `axe its-ownership`)

### List active verifiers for a chain

```bash
axe verifiers mainnet solana
axe verifiers testnet xrpl --json
```

Lists the verifier set currently authorised to vote on the given chain's `VotingVerifier`, with a known-name lookup (e.g. "Inter Blockchain Services") where available. Networks: `devnet-amplifier`, `stagenet`, `testnet`, `mainnet`.

### Show a verifier's recent votes

```bash
axe verifier-votes mainnet solana axelar1s2cf963rm0u6kxgker95dh5urmq0utqq3rezdn
axe verifier-votes mainnet solana axelar1... --limit 50 --json
```

Walks `wasm-voted` events for the given voter on a chain's `VotingVerifier` and prints each poll they participated in along with the vote value: `Y` (succeeded), `F` (failed), `?` (not_found). Useful for diagnosing a single verifier's behaviour after a stuck poll. Networks: `testnet`, `mainnet`.

To investigate a *specific* poll's full participation (who voted, who skipped), query the contract directly:

```bash
axelard q wasm contract-state smart <voting-verifier-addr> '{"poll":{"poll_id":"<id>"}}' \
  --node <axelar-rpc> --chain-id <axelar-chain-id> -o json | jq
```

The `participation` map shows each verifier and whether they voted; the `tallies` show the aggregate. To get the actual vote value per voter on a specific poll, fetch the voter's `wasm-voted` tx by hash with `axelard q tx <hash>`.

## ITS ownership

```bash
axe its-ownership devnet-amplifier
axe its-ownership stagenet
axe its-ownership testnet
axe its-ownership mainnet
axe its-ownership stagenet --json
```

Reads the network's chains-config (see [Config resolution](../Readme.md#configuration))
and prints a compact table of ITS owner/operator addresses. EVM rows query
`owner()` and verify configured candidates with `isOperator(address)`; Sui,
Solana, and Stellar are included where their config/RPC data exposes the same
fields. The Owner Type column makes the ITS owner explicit as `gov: <contract>`,
`EOA`, `contract`, `account`, or `-`; the Gov column shows deployed
governance contract addresses. The summary still counts governance deployments
and owner matches. Address cells use terminal hyperlinks when the chain config
has an explorer URL. Use `--json` for full uncompressed addresses, explorer
URLs, owner type, query sources, and governance contract details.

## Rotate a chain's signer set (`axe rotate-verifiers`)

```bash
axe rotate-verifiers testnet arc-8 robinhood           # report only
axe rotate-verifiers mainnet arc robinhood --apply     # start it, after a y/N
```

Brings an amplifier EVM chain's signer set in line with the verifiers the
ServiceRegistry counts as active for it and that registered a key with the
multisig. Without `--apply` it prints the current set and the verifiers a
rotation would add, remove or re-key. The prover only rotates once the change
exceeds its `verifier_set_diff_threshold` or the threshold moves, and says so
when it refuses.

With `--apply` it sends `update_verifier_set` to the MultisigProver, signed by
the prover admin (`MULTISIG_PROVER_MNEMONIC`), chain by chain. The current
signers sign the rotation, and the network's relayer rotates the gateway,
starts the verifier poll and confirms the new set on the prover. The command
waits up to 35 minutes for that and prints the confirmed set. The relayer
starts the poll only once the gateway transaction is final, which takes about
30 minutes on Robinhood testnet. If the wait still runs out, the rotation may
complete later: a rerun without `--apply` shows it. A failure or a declined
prompt on one chain does not stop the chains after it; the command lists the
chains that did not complete and exits non-zero.

Before rotating, check that every added verifier votes and signs for the
chain (`axe verifier-votes`): the new set signs every later proof, and a set
that cannot reach its threshold stalls the chain.

### Relaying by hand

Where no relayer completes the rotation, the command can do it, one chain at
a time. It sends the signed proof to the chain's gateway (`EVM_PRIVATE_KEY`,
after a y/N), waits for that transaction to finalize, sends
`verify_verifier_set` to the VotingVerifier for its `SignersRotated` event,
waits for the poll and sends `confirm_verifier_set` to the prover. `--session`
only relays a session that signs the prover's pending set.

```bash
# the wait timed out: relay the session it printed
axe rotate-verifiers mainnet arc --apply --session 44782
# gateway rotated, prover not confirmed yet
axe rotate-verifiers mainnet arc --apply --rotation-tx 0x...
# start a rotation and relay it without waiting for a relayer
axe rotate-verifiers mainnet arc --apply --relay
```

The gateway refuses a second rotation inside its minimum rotation delay
unless its operator sends it. EVM chains only.
