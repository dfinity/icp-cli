use std::io::IsTerminal;

use anyhow::{Context as _, anyhow, bail};
use candid::Principal;
use clap::{Args, ValueHint};
use dialoguer::Confirm;
use ic_management_canister_types::CanisterInstallMode;
use icp_app::context::Context;
use icp_project::fs;
use icp_project::host::CanisterSelection;
use icp_project::prelude::*;
use tracing::{info, warn};

use icp_project::operations::{
    candid_compat::{CandidCompatibility, check_candid_compatibility},
    install::{
        InstallOutcome, WasmMemoryPersistenceOpt, install_canister, is_eop_canister,
        resolve_install_mode_and_status,
    },
};

use crate::commands::args::{self, ArgsOpt};

/// Install a built WASM to a canister on a network
#[derive(Debug, Args)]
pub(crate) struct InstallArgs {
    /// Specifies the mode of canister installation.
    ///
    /// `auto` (the default) installs into an empty canister and upgrades one
    /// that already has code — except when the canister already runs this
    /// exact wasm and takes no install arguments, in which case nothing is
    /// installed and the canister is not stopped. Arguments given with
    /// `--args` or `--args-file` always count, even `()`. Pass `upgrade` to
    /// install regardless and re-run `post_upgrade`.
    #[arg(long, short, default_value = "auto", value_parser = ["auto", "install", "reinstall", "upgrade"])]
    pub(crate) mode: String,

    /// For Motoko canisters with enhanced orthogonal persistence (EOP), controls whether
    /// the canister's main (Wasm) memory is preserved across an upgrade.
    ///
    /// Only valid with `--mode upgrade` on an EOP canister.
    ///
    /// - `keep`: preserve main memory — the normal EOP upgrade (the default if this flag
    ///   is omitted).
    ///
    /// - `replace`: discard main memory. DANGEROUS: any state not held in `stable`
    ///   variables is lost. Requires interactive confirmation (or `--yes`).
    #[arg(long, value_enum)]
    pub(crate) wasm_memory_persistence: Option<WasmMemoryPersistenceOpt>,

    /// Path to the WASM file to install. Uses the build output if not explicitly provided.
    #[arg(long, value_hint = ValueHint::FilePath)]
    pub(crate) wasm: Option<PathBuf>,

    #[command(flatten)]
    pub(crate) args_opt: ArgsOpt,

    /// Skip confirmation prompts, including the Candid interface compatibility check and
    /// the dangerous-operation prompt for `--wasm-memory-persistence replace`.
    #[arg(long, short)]
    pub(crate) yes: bool,

    #[command(flatten)]
    pub(crate) cmd_args: args::CanisterCommandArgs,

    /// Principal of a proxy canister to route the management canister call through.
    #[arg(long)]
    pub(crate) proxy: Option<Principal>,
}

pub(crate) async fn exec(ctx: &Context, args: &InstallArgs) -> Result<(), anyhow::Error> {
    let selections = args.cmd_args.selections();

    let wasm = if let Some(wasm_path) = &args.wasm {
        // Read from file
        fs::read(wasm_path).context("failed to read WASM file")?
    } else {
        // Use artifact store (requires named canister)
        let canister = match &selections.canister {
            CanisterSelection::Named(name) => name,
            CanisterSelection::Principal(_) => {
                return Err(anyhow!(
                    "Cannot install canister by principal without --wasm flag"
                ))?;
            }
        };
        ctx.host
            .artifacts
            .lookup(canister)
            .await
            .map_err(|e| anyhow!(e))?
    };

    let agent = ctx
        .get_agent(
            &selections.identity,
            &selections.network,
            &selections.environment,
        )
        .await?;

    let calls = icp_app::calls::calls(agent.clone(), args.proxy)?;
    let canister_id = ctx
        .get_canister_id(
            &selections.canister,
            &selections.network,
            &selections.environment,
        )
        .await?;

    // If you add .did support to this code, consider extracting/unifying with the logic from call.rs
    let init_args_bytes = args.args_opt.resolve_bytes()?;

    // Validate --wasm-memory-persistence: only meaningful for upgrades of EOP canisters.
    if let Some(persistence) = args.wasm_memory_persistence {
        if args.mode != "upgrade" {
            bail!(
                "--wasm-memory-persistence can only be used with `--mode upgrade` \
                 (got `--mode {}`). It has no effect for install/reinstall, and `auto` \
                 is ambiguous; pass `--mode upgrade` explicitly.",
                args.mode
            );
        }
        if !is_eop_canister(calls.as_ref(), &canister_id).await {
            bail!(
                "--wasm-memory-persistence only applies to Motoko canisters with enhanced \
                 orthogonal persistence (EOP). The target canister is not an EOP canister."
            );
        }
        if persistence == WasmMemoryPersistenceOpt::Replace {
            warn!(
                "--wasm-memory-persistence=replace will DISCARD the canister's \
                 main (Wasm) memory."
            );
            warn!(
                "Only state held in `stable` variables survives. Heap state is lost \
                 and cannot be recovered."
            );
            if args.yes {
                info!("Proceeding without confirmation (--yes).");
            } else if std::io::stdin().is_terminal() {
                let confirmed = Confirm::new()
                    .with_prompt("Do you want to proceed?")
                    .default(false)
                    .interact()?;
                if !confirmed {
                    bail!("Operation cancelled by user");
                }
            } else {
                bail!(
                    "Refusing to discard the canister's main memory without confirmation \
                     in a non-interactive context. Use --yes to proceed."
                );
            }
        }
    }

    let canister_display = args.cmd_args.canister.to_string();
    let mut plan = resolve_install_mode_and_status(
        calls.as_ref(),
        &canister_display,
        &canister_id,
        &args.mode,
    )
    .await?;

    plan.args_named = init_args_bytes.is_some();

    // Candid interface compatibility check for upgrades. Not for one that will
    // be skipped as unchanged: there is nothing new to check against.
    if !args.yes
        && matches!(plan.mode, CanisterInstallMode::Upgrade(_))
        && !plan.is_unchanged_upgrade(&wasm, init_args_bytes.as_deref())
    {
        match check_candid_compatibility(calls.as_ref(), &canister_id, &wasm).await {
            CandidCompatibility::Compatible | CandidCompatibility::Skipped(_) => {}
            CandidCompatibility::Incompatible(details) => {
                let warning = format!(
                    "Candid interface compatibility check failed for canister \
                     '{canister_display}'.\n\
                     You are making a BREAKING change. Other canisters or frontend clients \
                     relying on your canister may stop working.\n\n\
                     {details}"
                );

                if std::io::stdin().is_terminal() {
                    warn!("{warning}");
                    let confirmed = Confirm::new()
                        .with_prompt("Do you want to proceed anyway?")
                        .default(false)
                        .interact()?;
                    if !confirmed {
                        bail!("Installation cancelled.");
                    }
                } else {
                    bail!("{warning}\n\nUse --yes to bypass this check.");
                }
            }
        }
    }

    let outcome = install_canister(
        calls.as_ref(),
        &canister_id,
        &canister_display,
        &wasm,
        &plan,
        init_args_bytes.as_deref(),
        args.wasm_memory_persistence,
    )
    .await?;

    match outcome {
        InstallOutcome::Installed => {
            info!("Canister {canister_display} installed successfully");
        }
        InstallOutcome::SkippedUnchanged => {
            info!(
                "Canister {canister_display} already runs this wasm and takes no install \
                 arguments; nothing was installed. Pass `--mode upgrade` to \
                 reinstall it and re-run post_upgrade."
            );
        }
    }

    Ok(())
}
