use anyhow::anyhow;
use candid::Principal;
use clap::Args;
use clap_complete::ArgValueCandidates;
use futures::future::try_join_all;
use icp_app::context::Context;
use icp_app::identity::IdentitySelection;
use icp_project::host::{CanisterSelection, EnvironmentSelection};
use std::collections::BTreeMap;
use tracing::info;

use icp_project::operations::{readiness::wait_until_serving_queries, sync::sync_many};

use crate::{
    options::{EnvironmentOpt, IdentityOpt, UntrustedOpt},
    render::rendered,
};

/// Synchronize canisters
#[derive(Debug, Args)]
pub(crate) struct SyncArgs {
    /// Canister names (if empty, sync all canisters in environment)
    #[arg(add = ArgValueCandidates::new(crate::complete::canisters))]
    pub(crate) canisters: Vec<String>,

    /// Principal of a proxy canister to route sync plugin calls to the target canister through.
    #[arg(long)]
    pub(crate) proxy: Option<Principal>,

    #[command(flatten)]
    pub(crate) environment: EnvironmentOpt,

    #[command(flatten)]
    pub(crate) identity: IdentityOpt,

    #[command(flatten)]
    pub(crate) untrusted: UntrustedOpt,
}

pub(crate) async fn exec(ctx: &Context, args: &SyncArgs) -> Result<(), anyhow::Error> {
    // Get environment and identity selections
    let environment_selection: EnvironmentSelection = args.environment.clone().into();
    let identity_selection: IdentitySelection = args.identity.clone().into();

    // Get environment
    let env = ctx.host.get_environment(&environment_selection).await?;

    // Determine which canisters to sync
    let cnames = match args.canisters.is_empty() {
        // No canisters specified - sync all in environment
        true => env.canisters.keys().cloned().collect(),

        // Individual canisters specified
        false => args.canisters.clone(),
    };

    // Skip doing any work if no canisters are targeted
    if cnames.is_empty() {
        return Ok(());
    }

    // Get agent
    let agent = ctx
        .get_agent_for_env(&identity_selection, &environment_selection)
        .await?;
    let calls = icp_app::calls::calls(agent, args.proxy)?;

    // Prepare list of canisters with their info for syncing
    let sync_canisters = try_join_all(cnames.iter().map(|name| async {
        let (canister_path, info) = ctx
            .host
            .get_canister_and_path_for_env(name, &environment_selection)
            .await?;
        let cid = ctx
            .host
            .get_canister_id_for_env(
                &CanisterSelection::Named(name.clone()),
                &environment_selection,
            )
            .await?;
        Ok::<_, anyhow::Error>((cid, canister_path.clone(), info.clone()))
    }))
    .await?;

    // Filter out canisters with no sync steps
    let sync_canisters: Vec<_> = sync_canisters
        .into_iter()
        .filter(|(_, _, info)| !info.sync.steps.is_empty())
        .collect();

    if sync_canisters.is_empty() {
        info!("No canisters have sync steps configured");
        return Ok(());
    }

    // icp sync is sync-only and does not manage lifecycle: unlike deploy it will
    // NOT start the canister for the user. Asset sync requires a Running canister,
    // so detect a non-Running canister up front and abort with an actionable error
    // instead of letting the plugin's first call fail with a cryptic IC0508
    // ("canister is stopped ... does not have a CallContextManager").
    //
    // Judged by a query probe rather than `canister_status`, which only a
    // controller (or a listed status viewer) may read: syncing is also done by
    // identities the canister merely authorizes, such as a developer preparing
    // a frontend owned by an SNS.
    try_join_all(sync_canisters.iter().map(|(cid, _, _)| {
        let calls = calls.clone();
        let cid = *cid;
        let timer = ctx.host.timer.clone();
        async move {
            wait_until_serving_queries(timer.as_ref(), calls.as_ref(), cid)
                .await
                .map_err(|e| {
                    anyhow!(
                        "{e}; asset sync requires it to be Running. If it is stopped, \
                         start it with `icp canister start {cid}` and retry; if it was \
                         deleted, this environment's id for it is stale."
                    )
                })
        }
    }))
    .await?;

    info!("Syncing canisters:");

    let canister_ids: BTreeMap<String, Principal> = ctx
        .host
        .ids_by_environment(&environment_selection)
        .await?
        .into_iter()
        .collect();

    let project_dir = ctx.host.project.load().await?.dir;
    let urls = ctx.host.network.urls(&env.network).await?;

    rendered(ctx.debug, async |reporter| {
        sync_many(
            ctx.host.syncer.clone(),
            calls,
            sync_canisters,
            project_dir,
            environment_selection.name().to_owned(),
            env.network.name.clone(),
            urls,
            canister_ids,
            args.proxy,
            reporter,
        )
        .await
    })
    .await?;

    Ok(())
}
