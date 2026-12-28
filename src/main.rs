mod cli;
mod commands;
mod config;
mod config_source;
mod cosmos;
mod error;
mod evm;
mod gmp_api;
mod http;
mod hyperliquid;
mod its_hub;
mod mcp;
mod preflight;
mod retry;
mod rpc_liveness;
mod shutdown;
mod solana;
mod state;
mod stellar;
mod steps;
mod sui;
mod timing;
mod types;
pub mod ui;
mod utils;
mod xrpl;

use clap::Parser;
use eyre::Result;

async fn run_deploy(
    command: cli::DeployCommands,
    global_network: Option<types::Network>,
) -> Result<()> {
    match command {
        cli::DeployCommands::Init => {
            commands::deploy::hardened::loading::initialize(global_network).await
        }
        cli::DeployCommands::Status { axelar_id, votes } => {
            commands::status::run(axelar_id, global_network, votes).await
        }
        cli::DeployCommands::Run {
            deployment_options,
            axelar_id,
        } => commands::deploy::run(axelar_id, deployment_options, global_network).await,
        cli::DeployCommands::SenderReceiver {
            config,
            chain,
            rpc,
            private_key,
        } => {
            commands::deploy_sender_receiver::run(config, chain, rpc, private_key, global_network)
                .await
        }
    }
}

async fn run_decode(
    command: cli::DecodeCommands,
    global_network: Option<types::Network>,
) -> Result<()> {
    match command {
        cli::DecodeCommands::Calldata { hex } => commands::decode::run(&hex.join("")),
        cli::DecodeCommands::Tx {
            txid,
            config,
            chain,
        } => commands::decode_tx::run(&txid, config.as_deref(), chain.as_deref()).await,
        cli::DecodeCommands::SolActivity {
            program,
            network,
            limit,
            json,
        } => commands::decode_sol_activity::run(program, network, limit, json).await,
        cli::DecodeCommands::EvmActivity {
            contract,
            network,
            chain,
            limit,
            json,
        } => {
            let network = cli::network_or_default(network, global_network)?;
            commands::decode_evm_activity::run(contract, network, chain, limit, json).await
        }
    }
}

async fn resolve_test_config(
    global_network: Option<types::Network>,
    config: Option<std::path::PathBuf>,
) -> Result<(types::Network, std::path::PathBuf)> {
    let network = cli::resolve_network(global_network, config.as_deref())?;
    let config = match config {
        Some(path) => path,
        None => config_source::resolve(network, None).await?.into_path(),
    };
    Ok((network, config))
}

/// CLI inputs for `--originate`, grouped so the glue function stays under the
/// argument ceiling.
struct OriginateInputs {
    source_chain: Option<String>,
    destination_chain: Option<String>,
    amount: String,
    gas_value: String,
    app_address: Option<String>,
    symbol: Option<String>,
    private_key: Option<String>,
    source_rpc: Option<String>,
}

/// Build and send the AxelarApp express transfer, returning its source tx hash
/// for the two-phase monitor to watch.
async fn originate_express_transfer(
    network: types::Network,
    config: Option<&std::path::Path>,
    inputs: OriginateInputs,
) -> Result<String> {
    let source_chain = inputs
        .source_chain
        .ok_or_else(|| eyre::eyre!("--originate requires --source-chain"))?;
    let destination_chain = inputs
        .destination_chain
        .ok_or_else(|| eyre::eyre!("--originate requires --destination-chain"))?;
    let private_key = inputs
        .private_key
        .ok_or_else(|| eyre::eyre!("--originate requires EVM_PRIVATE_KEY or --private-key"))?;

    commands::express_originate::originate_from_config(
        network,
        config,
        commands::express_originate::OriginateInputs {
            source_chain,
            destination_chain,
            amount: inputs.amount,
            gas_value: inputs.gas_value,
            app_address: inputs.app_address,
            symbol: inputs.symbol,
            private_key,
            source_rpc: inputs.source_rpc,
        },
    )
    .await
}

async fn run_gmp_test(
    command: cli::TestCommands,
    global_network: Option<types::Network>,
) -> Result<()> {
    let cli::TestCommands::Gmp {
        axelar_id,
        config,
        source_chain,
        destination_chain,
        destination_address,
        mnemonic,
    } = command
    else {
        unreachable!("run_gmp_test called with another test command")
    };
    if config.is_some() || source_chain.is_some() || destination_chain.is_some() {
        let (network, config) = resolve_test_config(global_network, config).await?;
        commands::test_gmp::run_config(
            config,
            network,
            source_chain,
            destination_chain,
            destination_address,
            mnemonic,
        )
        .await
        // The CLI reports through its printed output; the submitted
        // transactions matter to a caller that has to report a failure.
        .map(|_submitted| ())
    } else {
        commands::test_gmp::run(axelar_id).await
    }
}

async fn run_its_test(
    command: cli::TestCommands,
    global_network: Option<types::Network>,
) -> Result<()> {
    let cli::TestCommands::Its {
        axelar_id,
        config,
        source_chain,
        destination_chain,
        mnemonic,
        evm_private_key,
        amount,
        gas_value,
        fresh_token,
    } = command
    else {
        unreachable!("run_its_test called with another test command")
    };
    if config.is_some() || source_chain.is_some() || destination_chain.is_some() {
        let (network, config) = resolve_test_config(global_network, config).await?;
        commands::test_its::run_config(commands::test_its::ConfigArgs {
            config,
            network,
            source_chain,
            destination_chain,
            mnemonic_override: mnemonic,
            evm_private_key_override: evm_private_key,
            amount,
            gas_value,
            fresh_token,
        })
        .await
    } else {
        commands::test_its::run(axelar_id).await
    }
}

async fn run_load_test(
    command: cli::TestCommands,
    global_network: Option<types::Network>,
) -> Result<()> {
    let cli::TestCommands::LoadTest {
        config,
        test_type,
        num_txs,
        destination_chain,
        source_chain,
        private_key,
        keypair,
        source_rpc,
        destination_rpc,
        payload,
        protocol,
        gas_value,
        token_id,
        coin_type,
        tps,
        duration_secs,
        key_cycle,
        extra_accounts,
    } = command
    else {
        unreachable!("run_load_test called with another test command")
    };
    let (network, config) = resolve_test_config(global_network, config).await?;
    let resolved = commands::load_test::resolve_from_config(
        &config,
        test_type,
        source_chain,
        destination_chain,
        private_key,
        source_rpc,
        destination_rpc,
    )
    .await?;
    commands::load_test::run(commands::load_test::LoadTestArgs {
        config,
        network,
        test_type: resolved.test_type,
        protocol,
        destination_chain: resolved.destination_chain,
        source_chain: resolved.source_chain,
        source_axelar_id: resolved.source_axelar_id,
        destination_axelar_id: resolved.destination_axelar_id,
        source_rpc: resolved.source_rpc,
        destination_rpc: resolved.destination_rpc,
        private_key: resolved.private_key,
        num_txs,
        keypair,
        payload,
        gas_value,
        token_id,
        coin_type,
        tps,
        duration_secs,
        key_cycle,
        extra_accounts,
        // The CLI keeps the historical timestamp filename.
        run_id: None,
    })
    .await
}

async fn run_relay(
    command: cli::TestCommands,
    global_network: Option<types::Network>,
) -> Result<()> {
    let cli::TestCommands::Relay {
        config,
        source_chain,
        destination_chain,
        message_id,
        source_address,
        destination_address,
        payload_hash,
        mnemonic,
    } = command
    else {
        unreachable!("run_relay called with another test command")
    };
    let (_network, config) = resolve_test_config(global_network, config).await?;
    commands::test_gmp::run_relay(
        config,
        commands::test_gmp::RelayArgs {
            source_chain,
            destination_chain,
            message_id,
            source_address,
            destination_address,
            payload_hash,
            mnemonic,
        },
    )
    .await
}

async fn run_rfq_test(
    command: cli::TestCommands,
    global_network: Option<types::Network>,
) -> Result<()> {
    let cli::TestCommands::Rfq {
        routes,
        source,
        amount,
        recipient,
        solana_recipient,
        timeout_secs,
        api,
        config,
        private_key,
        sender,
        xrpl_private_key,
        xrpl_sender,
        dry_run,
        json,
    } = command
    else {
        unreachable!("run_rfq_test called with another test command")
    };
    let xrpl = rfq_xrpl_account(&routes, dry_run, xrpl_sender, xrpl_private_key)?;
    commands::intents::rfq_test(commands::intents::RfqTestArgs {
        network: cli::resolve_network(global_network, config.as_deref())?,
        routes,
        source,
        amount,
        recipient,
        solana_recipient,
        timeout: std::time::Duration::from_secs(timeout_secs),
        rfq_url: api.rfq_url,
        config,
        wallet: rfq_wallet(dry_run, sender, private_key)?,
        xrpl,
        json,
    })
    .await
}

/// The xrpl route's account: `--xrpl-sender` for a dry run, else the XRPL
/// key's. `None` when the xrpl route doesn't run or neither is given.
fn rfq_xrpl_account(
    routes: &[commands::intents::RfqRoute],
    dry_run: bool,
    sender: Option<xrpl_types::AccountId>,
    private_key: Option<String>,
) -> Result<Option<commands::intents::RfqXrplAccount>> {
    if !routes.contains(&commands::intents::RfqRoute::Xrpl) {
        return Ok(None);
    }
    if let Some(sender) = sender {
        return Ok(Some(commands::intents::RfqXrplAccount::DryRun(sender)));
    }
    let Some(private_key) = private_key else {
        return Ok(None);
    };
    let wallet = xrpl::XrplWallet::from_secret_str(&private_key)?;
    Ok(Some(if dry_run {
        commands::intents::RfqXrplAccount::DryRun(wallet.account_id)
    } else {
        commands::intents::RfqXrplAccount::Signer(wallet)
    }))
}

/// The signing key, or for a dry run the address quotes are requested for.
fn rfq_wallet(
    dry_run: bool,
    sender: Option<alloy::primitives::Address>,
    private_key: Option<String>,
) -> Result<commands::intents::RfqWallet> {
    // clap has already read EVM_PRIVATE_KEY into the flag.
    let private_key = commands::intents::resolve_private_key(
        private_key,
        None,
        std::env::var("PRIVATE_KEY").ok(),
    );
    if !dry_run {
        let signer = private_key?
            .parse()
            .map_err(|_| eyre::eyre!("the EVM private key is not valid hex"))?;
        return Ok(commands::intents::RfqWallet::Signer(signer));
    }
    let private_key = private_key.ok();
    if sender.is_none() && private_key.is_none() {
        return Err(eyre::eyre!(
            "a dry run needs --sender or an EVM key (EVM_PRIVATE_KEY, PRIVATE_KEY, or --private-key)"
        ));
    }
    Ok(commands::intents::RfqWallet::DryRun(
        commands::intents::resolve_quote_sender(sender, private_key)?,
    ))
}

async fn run_test(
    command: cli::TestCommands,
    global_network: Option<types::Network>,
) -> Result<()> {
    match command {
        command @ cli::TestCommands::Gmp { .. } => run_gmp_test(command, global_network).await,
        command @ cli::TestCommands::Relay { .. } => run_relay(command, global_network).await,
        command @ cli::TestCommands::Its { .. } => run_its_test(command, global_network).await,
        command @ cli::TestCommands::Rfq { .. } => run_rfq_test(command, global_network).await,
        command @ cli::TestCommands::LoadTest { .. } => {
            run_load_test(command, global_network).await
        }
        cli::TestCommands::ExpressExecution {
            chains,
            source_tx,
            config,
            recent,
            timeout_secs,
            originate,
            source_chain,
            destination_chain,
            amount,
            gas_value,
            app_address,
            symbol,
            private_key,
            source_rpc,
        } => {
            let network = cli::resolve_network(global_network, config.as_deref())?;
            let source_tx = if originate {
                Some(
                    originate_express_transfer(
                        network,
                        config.as_deref(),
                        OriginateInputs {
                            source_chain,
                            destination_chain,
                            amount,
                            gas_value,
                            app_address,
                            symbol,
                            private_key,
                            source_rpc,
                        },
                    )
                    .await?,
                )
            } else {
                source_tx
            };
            commands::test_express::run_config(network, chains, source_tx, recent, timeout_secs)
                .await
        }
    }
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    dotenvy::dotenv_override().ok();

    // Errors are printed through `ui::scrub_urls` so RPC URLs (which can come
    // from private/keyed secrets) never reach stderr — upstream-crate errors
    // (reqwest, alloy transports) embed the full request URL in their Display.
    match run_cli().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {}", ui::scrub_urls(&format!("{error:?}")));
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run_cli() -> Result<()> {
    let cli = cli::Cli::parse();

    match cli.command {
        cli::Commands::Intents { subcommand } => run_intents(subcommand, cli.network).await,
        cli::Commands::Deploy { subcommand } => run_deploy(subcommand, cli.network).await,
        cli::Commands::Decode { subcommand } => run_decode(subcommand, cli.network).await,
        cli::Commands::Info { subcommand } => match subcommand {
            cli::InfoCommands::Block {
                number,
                network,
                at_time,
            } => commands::info_block::run(network, number, at_time).await,
        },
        cli::Commands::Verifiers {
            network,
            chain,
            json,
        } => commands::verifiers::run(network, chain, json).await,
        cli::Commands::ItsOwnership { network, json } => {
            let network = cli::network_or_default(network, cli.network)?;
            commands::its_ownership::run(network, json).await
        }
        cli::Commands::ItsTrust {
            network,
            chain,
            skip,
            apply,
        } => commands::its_trust::run(network, &chain, &skip, apply).await,
        cli::Commands::RotateVerifiers {
            network,
            chains,
            apply,
            relay,
            session,
            rotation_tx,
        } => {
            let relay = commands::rotate_verifiers::Relay::from_flags(relay, session, rotation_tx);
            commands::rotate_verifiers::run(network, &chains, apply, relay).await
        }
        cli::Commands::Asg {
            network,
            chain,
            action,
        } => commands::its_asg::run(network, &chain, &action).await,
        cli::Commands::CheckBalances { network, chains } => {
            let network = cli::network_or_default(network, cli.network)?;
            commands::check_balances::run(network, &chains).await
        }
        cli::Commands::VerifierVotes {
            network,
            chain,
            verifier,
            limit,
            json,
        } => commands::verifier_votes::run(network, chain, verifier, limit, json).await,
        cli::Commands::Propose(args) => commands::propose::run(args).await,
        cli::Commands::Mcp {
            action: Some(cli::McpCommands::List { json }),
            ..
        } => mcp::list(json),
        cli::Commands::Mcp {
            action: None,
            deny_mainnet,
            max_txs_per_run,
            max_txs_total,
            allow_chains,
            listen,
        } => {
            // The pin is explicit on purpose: falling back to testnet would
            // let a long-lived server serve a network nobody chose.
            let network = cli.network.ok_or_else(|| {
                eyre::eyre!("axe mcp needs a network: pass --network or set AXE_NETWORK")
            })?;
            let limits = mcp::policy::SpendLimits {
                max_txs_per_run,
                max_txs_total,
                allowed_chains: allow_chains,
            };
            let endpoint = match listen {
                Some(listen) => mcp::transport::Endpoint::Http {
                    listen,
                    token: mcp::transport::http_token_from_env()?,
                },
                None => mcp::transport::Endpoint::Stdio,
            };
            mcp::serve(network, deny_mainnet, limits, endpoint).await
        }
        cli::Commands::Test { subcommand } => run_test(subcommand, cli.network).await,
        cli::Commands::Bench { subcommand } => commands::bench::run(subcommand).await,
    }
}

async fn run_intents(
    subcommand: cli::IntentsCommands,
    global: Option<types::Network>,
) -> Result<()> {
    match subcommand {
        cli::IntentsCommands::Catalog(options) => run_intent_catalog(options, global).await,
        cli::IntentsCommands::Inventory(options) => run_intent_inventory(options, global).await,
        cli::IntentsCommands::Quote(options) => run_intent_quote(options, global).await,
        cli::IntentsCommands::Status(options) => run_intent_status(options, global).await,
        cli::IntentsCommands::Bench { subcommand } => run_intent_bench(subcommand, global).await,
        cli::IntentsCommands::Send(options) => {
            let runtime = resolve_intent_runtime(options.runtime, global).await?;
            let route = commands::intents::RouteChoice::new(
                options.route.from,
                options.route.to,
                options.route.amount,
                options.route.wallet_bps,
                options.route.order_type,
                options.route.assets.asset_type,
            )?;
            commands::intents::send(commands::intents::SendArgs {
                runtime,
                route,
                recipient: options.recipient,
            })
            .await
            .map(|_| ())
        }
        cli::IntentsCommands::Roundtrip(options) => {
            let runtime = resolve_intent_runtime_config(options.runtime, global, true).await?;
            let route = commands::intents::RouteChoice::new(
                options.route.from,
                options.route.to,
                options.route.amount,
                options.route.wallet_bps,
                options.route.order_type,
                options.route.assets.asset_type,
            )?;
            commands::intents::roundtrip(commands::intents::RoundtripArgs { runtime, route })
                .await
                .map(|_| ())
        }
        cli::IntentsCommands::Sweep(options) => {
            let runtime = resolve_intent_runtime_config(options.runtime, global, true).await?;
            commands::intents::sweep(commands::intents::SweepArgs {
                runtime,
                sweeps: options.sweeps.unwrap_or(1),
                continuous: options.continuous,
                dry_run: options.dry_run,
                wallet_bps: options.wallet_bps,
                order_type: options.order_type,
                asset_type: options.assets.asset_type,
                // The CLI bounds a sweep by its sweep count alone.
                max_intents: None,
            })
            .await
            .map(|_| ())
        }
        cli::IntentsCommands::Traffic(options) => {
            let runtime = resolve_intent_runtime_config(options.runtime, global, true).await?;
            commands::intents::traffic(commands::intents::TrafficArgs {
                runtime,
                wallet_bps: options.wallet_bps,
                asset_type: options.assets.asset_type,
                // The CLI's traffic runs until it is interrupted.
                duration: None,
                max_intents: None,
            })
            .await
            .map(|_| ())
        }
        cli::IntentsCommands::Stress(options) => {
            let runtime = resolve_intent_runtime(options.runtime, global).await?;
            commands::intents::stress(commands::intents::StressArgs {
                runtime,
                symbol: options.symbol,
                amount: options.amount,
                duration: (!options.continuous)
                    .then(|| std::time::Duration::from_secs(options.duration_secs.unwrap_or(900))),
                max_intents: options.max_intents,
                max_in_flight: usize::from(options.max_in_flight),
                max_volume: options.max_volume,
                max_native_spend: options.max_native_spend,
                min_native_balance: options.min_native_balance,
                json: options.json,
            })
            .await?
            .into_result()
        }
    }
}

async fn run_intent_inventory(
    options: cli::IntentInventoryOptions,
    global: Option<types::Network>,
) -> Result<()> {
    let (api, config) =
        resolve_intent_read_config(options.read.api, options.config, global).await?;
    commands::intents::inventory(commands::intents::InventoryArgs {
        api,
        config,
        json: options.read.json,
        asset_type: options.assets.asset_type,
    })
    .await
}

async fn run_intent_catalog(
    options: cli::IntentCatalogOptions,
    global: Option<types::Network>,
) -> Result<()> {
    let api = resolve_intent_api(options.read.api, global)?;
    commands::intents::catalog(commands::intents::CatalogArgs {
        api,
        chain: options.chain,
        json: options.read.json,
        asset_type: options.assets.asset_type,
    })
    .await
}

async fn run_intent_quote(
    options: cli::IntentQuoteOptions,
    global: Option<types::Network>,
) -> Result<()> {
    let runtime = resolve_intent_runtime_config(options.runtime, global, false).await?;
    let route = commands::intents::RouteChoice::new(
        options.route.from,
        options.route.to,
        options.route.amount,
        options.route.wallet_bps,
        options.route.order_type,
        options.route.assets.asset_type,
    )?;
    commands::intents::quote(commands::intents::QuoteArgs {
        runtime,
        route,
        sender: options.sender,
        recipient: options.recipient,
        json: options.json,
    })
    .await
}

async fn run_intent_status(
    options: cli::IntentStatusOptions,
    global: Option<types::Network>,
) -> Result<()> {
    let api = resolve_intent_api(options.read.api, global)?;
    commands::intents::status(commands::intents::StatusArgs {
        api,
        quote_id: options.quote_id,
        watch: options.watch,
        poll_interval: std::time::Duration::from_secs(options.poll_interval_secs),
        timeout: std::time::Duration::from_secs(options.timeout_secs),
        json: options.read.json,
    })
    .await
}

async fn run_intent_bench(
    subcommand: cli::IntentBenchCommands,
    global: Option<types::Network>,
) -> Result<()> {
    match subcommand {
        cli::IntentBenchCommands::Quote(options) => {
            let api = resolve_intent_api(options.read.api, global)?;
            let sender =
                commands::intents::resolve_quote_sender(options.sender, options.private_key)?;
            let recipient = options.recipient.unwrap_or(sender);
            let limit = commands::intents::QuoteBenchmarkLimit::resolve(
                options.mode,
                options.requests,
                options.duration_secs.map(std::time::Duration::from_secs),
            )?;
            commands::intents::benchmark_quotes(commands::intents::QuoteBenchmarkArgs {
                api,
                target: commands::intents::QuoteBenchmarkTarget {
                    from: options.from,
                    to: options.to,
                    amount: options.amount,
                    sender,
                    recipient,
                    order_type: options.order_type,
                    asset_type: options.assets.asset_type,
                },
                limit,
                concurrency: usize::from(options.concurrency),
                warmup: options.warmup,
                request_timeout: std::time::Duration::from_secs(options.request_timeout_secs),
                max_rps: options.max_rps,
                json: options.read.json,
            })
            .await
        }
    }
}

fn resolve_intent_api(
    options: cli::IntentApiOptions,
    global: Option<types::Network>,
) -> Result<commands::intents::ApiArgs> {
    Ok(commands::intents::ApiArgs {
        network: cli::network_or_default(None, global)?,
        rfq_url: options.rfq_url,
    })
}

async fn resolve_intent_read_config(
    options: cli::IntentApiOptions,
    config: Option<std::path::PathBuf>,
    global: Option<types::Network>,
) -> Result<(commands::intents::ApiArgs, std::path::PathBuf)> {
    let network = cli::resolve_network(global, config.as_deref())?;
    let config = match config {
        Some(path) => path,
        None => config_source::resolve(network, None).await?.into_path(),
    };
    Ok((
        commands::intents::ApiArgs {
            network,
            rfq_url: options.rfq_url,
        },
        config,
    ))
}

async fn resolve_intent_runtime(
    options: cli::IntentRuntimeOptions,
    global: Option<types::Network>,
) -> Result<commands::intents::IntentRuntimeArgs> {
    resolve_intent_runtime_config(options.config, global, options.yes).await
}

async fn resolve_intent_runtime_config(
    options: cli::IntentRuntimeConfigOptions,
    global: Option<types::Network>,
    yes: bool,
) -> Result<commands::intents::IntentRuntimeArgs> {
    let network = cli::resolve_network(global, options.config.as_deref())?;
    let private_key = commands::intents::resolve_private_key(
        options.private_key,
        std::env::var("EVM_PRIVATE_KEY").ok(),
        std::env::var("PRIVATE_KEY").ok(),
    )?;
    let config = match options.config {
        Some(path) => path,
        None => config_source::resolve(network, None).await?.into_path(),
    };
    Ok(commands::intents::IntentRuntimeArgs {
        network,
        rfq_url: options.api.rfq_url,
        config,
        private_key,
        poll_interval_secs: options.poll_interval_secs,
        fulfillment_timeout_secs: options.fulfillment_timeout_secs,
        yes,
        // The CLI restricts nothing: whoever typed the command chose the
        // route, and the chain allowlist is an `axe mcp` cap.
        allowed_chains: Vec::new(),
    })
}
