use candid::Encode;
use candid::Principal;
use futures::{StreamExt, stream::FuturesOrdered};
use ic_management_canister_types::{
    CanisterId, CanisterIdRecord, CanisterInstallMode, CanisterStatusType, ChunkHash,
    ClearChunkStoreArgs, InstallChunkedCodeArgs, InstallCodeArgs, UpgradeFlags, UploadChunkArgs,
    WasmMemoryPersistence,
};
use icp_events::TaskOutcome;

use crate::calls::{CanisterCalls, TypedCallError};
use crate::operations::task::{Reporter, Task};
use sha2::{Digest, Sha256};
use snafu::{ResultExt, Snafu};
use std::sync::Arc;
use tracing::{debug, warn};

use super::misc::fetch_canister_metadata;
use super::proxy_management;

/// CLI-facing choice for `wasm_memory_persistence` on EOP upgrades.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
pub enum WasmMemoryPersistenceOpt {
    /// Preserve canister main memory across upgrade (normal EOP upgrade).
    Keep,
    /// Discard canister main memory; only `stable` variables survive.
    /// Dangerous — heap state is lost.
    Replace,
}

impl WasmMemoryPersistenceOpt {
    fn to_ic(self) -> WasmMemoryPersistence {
        match self {
            WasmMemoryPersistenceOpt::Keep => WasmMemoryPersistence::Keep,
            WasmMemoryPersistenceOpt::Replace => WasmMemoryPersistence::Replace,
        }
    }
}

/// Returns true if the canister exposes the `enhanced-orthogonal-persistence`
/// custom-section metadata (i.e. it is a Motoko EOP canister).
pub async fn is_eop_canister(calls: &dyn CanisterCalls, canister_id: &Principal) -> bool {
    fetch_canister_metadata(calls, *canister_id, "enhanced-orthogonal-persistence")
        .await
        .is_some()
}

#[derive(Debug, Snafu)]
pub enum InstallOperationError {
    #[snafu(display("Could not find build artifact for canister '{canister_name}'"))]
    ArtifactNotFound { canister_name: String },

    #[snafu(display("Failed to stop canister '{canister_name}' before upgrade"))]
    StopCanister {
        canister_name: String,
        source: TypedCallError,
    },

    #[snafu(display("Failed to start canister '{canister_name}' after upgrade"))]
    StartCanister {
        canister_name: String,
        source: TypedCallError,
    },

    #[snafu(transparent)]
    UpdateOrProxy { source: TypedCallError },
}

#[derive(Debug, Snafu)]
#[snafu(display("Canister(s) {names:?} failed to install."))]
pub struct InstallManyError {
    names: Vec<String>,
}

/// What is known about the install about to happen.
///
/// Everything but [`Self::args_named`] is read from the one `canister_status`
/// call [`resolve_install_mode_and_status`] already has to make; that one is
/// left `false` there, for the caller to set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallPlan {
    /// The mode the install will run in.
    pub mode: CanisterInstallMode,

    /// The canister's status before the install. An upgrade only has to stop a
    /// canister that is `Running`.
    pub status: CanisterStatusType,

    /// Hash of the module the canister runs right now; `None` when it is empty.
    pub module_hash: Option<Vec<u8>>,

    /// Whether [`Self::mode`] was inferred from the canister's state (`--mode
    /// auto`) rather than named on the command line. A mode the user named is
    /// an instruction and is always carried out; only an inferred `Upgrade`
    /// may be skipped as unchanged. See [`Self::is_unchanged_upgrade`].
    pub mode_inferred: bool,

    /// Whether the install arguments were named on the command line (`--args`
    /// or `--args-file`) rather than taken from the manifest. Like a named
    /// mode, they are an instruction: an install carrying them is never
    /// skipped, even when they are an empty `()`.
    pub args_named: bool,
}

/// Resolve a mode string ("auto", "install", "reinstall", "upgrade") into an
/// [`InstallPlan`]. Queries `canister_status`, which "auto" needs to tell an
/// empty canister from one already carrying code.
pub async fn resolve_install_mode_and_status(
    calls: &dyn CanisterCalls,
    canister_name: &str,
    canister_id: &Principal,
    mode: &str,
) -> Result<InstallPlan, ResolveInstallModeError> {
    let status = proxy_management::canister_status(
        calls,
        CanisterIdRecord {
            canister_id: CanisterId::from(*canister_id),
        },
    )
    .await
    .context(ResolveInstallModeSnafu { canister_name })?;
    let canister_status = status.status;
    let module_hash = status.module_hash;
    let (mode, mode_inferred) = match mode {
        "auto" => (
            if module_hash.is_some() {
                CanisterInstallMode::Upgrade(None)
            } else {
                CanisterInstallMode::Install
            },
            true,
        ),
        "install" => (CanisterInstallMode::Install, false),
        "reinstall" => (CanisterInstallMode::Reinstall, false),
        "upgrade" => (CanisterInstallMode::Upgrade(None), false),
        _ => panic!("invalid install mode: {mode}"),
    };
    Ok(InstallPlan {
        mode,
        status: canister_status,
        module_hash,
        mode_inferred,
        args_named: false,
    })
}

#[derive(Debug, Snafu)]
#[snafu(display("Failed to resolve install mode for canister {canister_name}"))]
pub struct ResolveInstallModeError {
    canister_name: String,
    source: TypedCallError,
}

impl InstallPlan {
    /// Whether an install would put back exactly what the canister already runs.
    ///
    /// An upgrade that reinstalls the identical module with no arguments is
    /// indistinguishable from doing nothing — except that the upgrade has to stop
    /// the canister first, taking it out of service for the length of the install.
    /// Redeploying a project whose frontend assets changed but whose wasm did not
    /// is the ordinary case, so that outage buys nothing and the upgrade is
    /// skipped.
    ///
    /// Three things must hold, and each is a case where the upgrade is *not* a
    /// no-op or was asked for anyway:
    ///
    /// - **the mode was inferred.** `--mode upgrade` is an instruction, not a
    ///   guess, and it is also how a caller forces `post_upgrade` to run again.
    /// - **the module hashes match.** Compared against the hash the canister
    ///   reports, so a module installed by anything else counts too.
    /// - **no install arguments came with it.** `upgrade_args` can change while
    ///   the wasm stays the same, and an upgrade is the only thing that delivers
    ///   them. From the manifest, `None` and an explicit `()` both count as none:
    ///   they encode to the same empty Candid tuple and carry nothing for
    ///   `post_upgrade` to act on. Arguments named on the command line always
    ///   count, `()` included — see [`Self::args_named`].
    ///
    /// Callers check this before anything an install that will not happen should
    /// not cost, such as the Candid compatibility check.
    pub fn is_unchanged_upgrade(&self, wasm: &[u8], init_args: Option<&[u8]>) -> bool {
        self.mode_inferred
            && !self.args_named
            && matches!(self.mode, CanisterInstallMode::Upgrade(_))
            && args_are_empty(init_args)
            && self.module_hash.as_deref() == Some(Sha256::digest(wasm).as_slice())
    }
}

/// Whether these install args carry nothing. An absent argument and an
/// explicit `()` are the same bytes on the wire — the empty Candid tuple —
/// and `do_install_operation` sends the latter for the former either way.
fn args_are_empty(init_args: Option<&[u8]>) -> bool {
    match init_args {
        None => true,
        Some(bytes) => bytes == Encode!().unwrap().as_slice(),
    }
}

/// Why an install was skipped, as shown on the skipped task.
const UNCHANGED_REASON: &str = "wasm unchanged";

/// Whether an install actually touched the canister.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallOutcome {
    /// Code was installed.
    Installed,
    /// Nothing was done: the canister already runs this module and no install
    /// arguments accompanied it. See [`InstallPlan::is_unchanged_upgrade`].
    SkippedUnchanged,
}

pub async fn install_canister(
    calls: &dyn CanisterCalls,
    canister_id: &Principal,
    canister_name: &str,
    wasm: &[u8],
    plan: &InstallPlan,
    init_args: Option<&[u8]>,
    wasm_memory_persistence: Option<WasmMemoryPersistenceOpt>,
) -> Result<InstallOutcome, InstallOperationError> {
    // Checked before anything else: a skip must not cost the metadata call
    // `is_eop_canister` makes just below, and must not stop the canister.
    if plan.is_unchanged_upgrade(wasm, init_args) {
        debug!(
            "Canister {canister_name} already runs this module and takes no install \
             arguments; leaving it alone"
        );
        return Ok(InstallOutcome::SkippedUnchanged);
    }

    let mode = match plan.mode {
        CanisterInstallMode::Upgrade(_) => {
            // if this is a motoko canister using EOP we need to set additional options.
            // If the caller supplied an explicit override, trust it (the CLI layer has
            // already validated that it's an EOP canister); otherwise auto-detect and
            // default to Keep.
            let persistence = match wasm_memory_persistence {
                Some(opt) => Some(opt.to_ic()),
                None => is_eop_canister(calls, canister_id)
                    .await
                    .then_some(WasmMemoryPersistence::Keep),
            };
            if let Some(persistence) = persistence {
                CanisterInstallMode::Upgrade(Some(UpgradeFlags {
                    skip_pre_upgrade: None,
                    wasm_memory_persistence: Some(persistence),
                }))
            } else {
                plan.mode
            }
        }
        _ => plan.mode,
    };

    debug!(
        "Install new canister code for {} with mode `{:?}`",
        canister_name, mode
    );

    do_install_operation(
        calls,
        canister_id,
        canister_name,
        wasm,
        mode,
        plan.status,
        init_args,
    )
    .await?;

    Ok(InstallOutcome::Installed)
}

async fn do_install_operation(
    calls: &dyn CanisterCalls,
    canister_id: &Principal,
    canister_name: &str,
    wasm: &[u8],
    mode: CanisterInstallMode,
    status: CanisterStatusType,
    init_args: Option<&[u8]>,
) -> Result<(), InstallOperationError> {
    // Threshold for chunked installation: 2 MB
    // Raw install_code messages are limited to 2 MiB
    const CHUNK_THRESHOLD: usize = 2 * 1024 * 1024;

    // Chunk size: 1 MB (spec limit is 1 MiB per chunk)
    const CHUNK_SIZE: usize = 1024 * 1024;

    // Generous overhead for encoding, target canister ID, install mode, etc.
    const ENCODING_OVERHEAD: usize = 500;

    let cid = CanisterId::from(*canister_id);
    let arg = init_args
        .map(|a| a.to_vec())
        .unwrap_or_else(|| Encode!().unwrap());

    // Calculate total install message size
    let total_install_size = wasm.len() + arg.len() + ENCODING_OVERHEAD;

    if total_install_size <= CHUNK_THRESHOLD {
        // Small wasm: use regular install_code
        debug!("Installing wasm for {canister_name} using install_code");

        let install_args = InstallCodeArgs {
            mode,
            canister_id: cid,
            wasm_module: wasm.to_vec(),
            arg,
            sender_canister_version: None,
        };

        stop_and_start_if_upgrade(calls, canister_id, canister_name, mode, status, async {
            proxy_management::install_code(calls, install_args).await?;
            Ok(())
        })
        .await?;
    } else {
        // Large wasm: use chunked installation
        debug!("Installing wasm for {canister_name} using chunked installation");

        // Clear any existing chunks to ensure a clean state
        proxy_management::clear_chunk_store(calls, ClearChunkStoreArgs { canister_id: cid })
            .await?;

        // Split wasm into chunks and upload them
        let chunks: Vec<&[u8]> = wasm.chunks(CHUNK_SIZE).collect();
        let mut chunk_hashes: Vec<ChunkHash> = Vec::new();

        for (i, chunk) in chunks.iter().enumerate() {
            debug!(
                "Uploading chunk {}/{} ({} bytes)",
                i + 1,
                chunks.len(),
                chunk.len()
            );

            let upload_args = UploadChunkArgs {
                canister_id: cid,
                chunk: chunk.to_vec(),
            };

            let chunk_hash = proxy_management::upload_chunk(calls, upload_args).await?;

            chunk_hashes.push(chunk_hash);
        }

        // Compute SHA-256 hash of the entire wasm module
        let mut hasher = Sha256::new();
        hasher.update(wasm);
        let wasm_module_hash = hasher.finalize().to_vec();

        debug!("Installing chunked code with {} chunks", chunk_hashes.len());

        let chunked_args = InstallChunkedCodeArgs {
            mode,
            target_canister: cid,
            store_canister: None,
            chunk_hashes_list: chunk_hashes,
            wasm_module_hash,
            arg,
            sender_canister_version: None,
        };

        let install_res =
            stop_and_start_if_upgrade(calls, canister_id, canister_name, mode, status, async {
                proxy_management::install_chunked_code(calls, chunked_args).await?;
                Ok(())
            })
            .await;

        // Clear chunk store after successful installation to free up storage
        let clear_res =
            proxy_management::clear_chunk_store(calls, ClearChunkStoreArgs { canister_id: cid })
                .await
                .map_err(InstallOperationError::from);

        if let Err(clear_error) = clear_res {
            if let Err(install_error) = install_res {
                warn!("Failed to clear chunk store after failed install: {clear_error}");
                return Err(install_error);
            } else {
                return Err(clear_error);
            }
        }
        install_res?;
    }

    Ok(())
}

async fn stop_and_start_if_upgrade(
    calls: &dyn CanisterCalls,
    canister_id: &Principal,
    canister_name: &str,
    mode: CanisterInstallMode,
    status: CanisterStatusType,
    f: impl Future<Output = Result<(), InstallOperationError>>,
) -> Result<(), InstallOperationError> {
    let should_guard = matches!(
        mode,
        CanisterInstallMode::Upgrade(_) | CanisterInstallMode::Reinstall
    ) && matches!(status, CanisterStatusType::Running);
    let cid_record = CanisterIdRecord {
        canister_id: CanisterId::from(*canister_id),
    };
    // Stop the canister before proceeding
    if should_guard {
        proxy_management::stop_canister(calls, cid_record.clone())
            .await
            .context(StopCanisterSnafu { canister_name })?;
    }
    // Install the canister
    let install_result = f.await;
    // Restart the canister whether or not the installation succeeded
    if should_guard {
        let start_result = proxy_management::start_canister(calls, cid_record).await;
        if let Err(start_error) = start_result {
            // If both install and start failed, report the install error since it's more likely to be the root cause
            if let Err(install_error) = install_result {
                warn!("Failed to start canister after failed upgrade: {start_error}");
                return Err(install_error);
            } else {
                return Err(start_error).context(StartCanisterSnafu { canister_name });
            }
        }
    }

    install_result
}

/// Installs code to multiple canisters concurrently.
///
/// The name of every canister left alone because it already ran the module
/// being installed — see [`InstallPlan::is_unchanged_upgrade`] — is appended to `skipped`.
/// Each one is also reported as a skipped task, but a caller that wants to say
/// so in a single line gets the list back. It is an out-parameter rather than a
/// return value because one canister failing to install says nothing about
/// another that was left untouched: the caller still has a full list to report
/// when this returns an error.
pub async fn install_many(
    calls: Arc<dyn CanisterCalls>,
    canisters: impl IntoIterator<Item = (String, Principal, InstallPlan, Option<Vec<u8>>)>,
    artifacts: Arc<dyn crate::store_artifact::Access>,
    reporter: &Reporter,
    skipped: &mut Vec<String>,
) -> Result<(), InstallManyError> {
    let mut futs = FuturesOrdered::new();

    for (name, cid, plan, init_args) in canisters {
        let task = reporter.task(Task::install(name.clone(), cid));
        let calls = calls.clone();
        let artifacts = artifacts.clone();

        futs.push_back(async move {
            let result = async {
                let wasm = artifacts.lookup(&name).await.map_err(|_| {
                    InstallOperationError::ArtifactNotFound {
                        canister_name: name.clone(),
                    }
                })?;

                install_canister(
                    calls.as_ref(),
                    &cid,
                    &name,
                    &wasm,
                    &plan,
                    init_args.as_deref(),
                    None,
                )
                .await
            }
            .await;

            match &result {
                Ok(InstallOutcome::Installed) => task.finish(TaskOutcome::succeeded()),
                Ok(InstallOutcome::SkippedUnchanged) => task.finish(TaskOutcome::Skipped {
                    reason: UNCHANGED_REASON.to_string(),
                }),
                Err(error) => task.finish(TaskOutcome::failed(error.to_string())),
            }

            match result {
                Ok(InstallOutcome::Installed) => Ok(None),
                Ok(InstallOutcome::SkippedUnchanged) => Ok(Some(name)),
                Err(_) => Err(name),
            }
        });
    }

    // Collect the failed canister names; the renderer owns displaying each
    // failure.
    let mut failed: Vec<String> = Vec::new();
    while let Some(res) = futs.next().await {
        match res {
            Ok(Some(name)) => skipped.push(name),
            Ok(None) => {}
            Err(name) => failed.push(name),
        }
    }

    if !failed.is_empty() {
        return InstallManySnafu { names: failed }.fail();
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The smallest valid module header. Only its hash matters here.
    const WASM: &[u8] = b"\0asm\x01\0\0\0";
    const OTHER_WASM: &[u8] = b"\0asm\x01\0\0\0\0";

    fn hash_of(wasm: &[u8]) -> Option<Vec<u8>> {
        Some(Sha256::digest(wasm).to_vec())
    }

    /// A plan as `--mode auto` would resolve it for a canister already running
    /// `wasm`: the case the skip exists for.
    fn inferred_upgrade_of(wasm: &[u8]) -> InstallPlan {
        InstallPlan {
            mode: CanisterInstallMode::Upgrade(None),
            status: CanisterStatusType::Running,
            module_hash: hash_of(wasm),
            mode_inferred: true,
            args_named: false,
        }
    }

    #[test]
    fn skips_an_inferred_upgrade_that_would_reinstall_the_same_module() {
        assert!(inferred_upgrade_of(WASM).is_unchanged_upgrade(WASM, None));
    }

    #[test]
    fn installs_when_the_module_differs() {
        assert!(!inferred_upgrade_of(OTHER_WASM).is_unchanged_upgrade(WASM, None));
    }

    /// `--mode upgrade` is an instruction, and the way to force a
    /// `post_upgrade` to run again on an unchanged module.
    #[test]
    fn installs_when_the_mode_was_named_rather_than_inferred() {
        let plan = InstallPlan {
            mode_inferred: false,
            ..inferred_upgrade_of(WASM)
        };
        assert!(!plan.is_unchanged_upgrade(WASM, None));
    }

    /// Nothing but an upgrade can be a no-op: a reinstall is asked for
    /// precisely to discard the state the running module holds.
    #[test]
    fn installs_a_reinstall_of_the_same_module() {
        let plan = InstallPlan {
            mode: CanisterInstallMode::Reinstall,
            ..inferred_upgrade_of(WASM)
        };
        assert!(!plan.is_unchanged_upgrade(WASM, None));
    }

    /// An empty canister reports no module hash, so there is nothing to match
    /// and `auto` resolves to `Install` anyway.
    #[test]
    fn installs_into_an_empty_canister() {
        let plan = InstallPlan {
            mode: CanisterInstallMode::Install,
            module_hash: None,
            ..inferred_upgrade_of(WASM)
        };
        assert!(!plan.is_unchanged_upgrade(WASM, None));
    }

    /// An upgrade is the only thing that delivers `upgrade_args`, so one that
    /// carries them is never a no-op even when the module is identical.
    #[test]
    fn installs_when_install_args_accompany_the_module() {
        let args = Encode!(&42u8).unwrap();
        assert!(!inferred_upgrade_of(WASM).is_unchanged_upgrade(WASM, Some(&args)));
    }

    /// `init_args: "()"` is boilerplate in plenty of manifests and encodes to
    /// the same bytes an absent argument does. Neither carries anything for
    /// `post_upgrade` to act on, so neither blocks the skip.
    #[test]
    fn treats_an_explicit_empty_tuple_as_no_args() {
        let empty = Encode!().unwrap();
        assert!(args_are_empty(None));
        assert!(args_are_empty(Some(&empty)));
        assert!(inferred_upgrade_of(WASM).is_unchanged_upgrade(WASM, Some(&empty)));
    }

    /// Arguments named on the command line are an instruction, like a named
    /// mode: even an empty `()` there means the user wants the upgrade.
    #[test]
    fn installs_when_args_were_named_on_the_command_line() {
        let empty = Encode!().unwrap();
        let plan = InstallPlan {
            args_named: true,
            ..inferred_upgrade_of(WASM)
        };
        assert!(!plan.is_unchanged_upgrade(WASM, Some(&empty)));
    }
}
