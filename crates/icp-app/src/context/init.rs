use std::{env::current_dir, sync::Arc};

use snafu::prelude::*;

use crate::context::Context;
use crate::directories::{Access as _, Directories};
use crate::recipe::RecipeFetcher;
use icp_project::canister::build::Builder;
use icp_project::canister::sync::Syncer;
use icp_project::prelude::*;
use icp_project::store_artifact::ArtifactStore;
use std::time::Duration;

use crate::{agent, identity, identity::PasswordFunc};
use icp_project::{
    Lazy, ProjectLoad, ProjectLoadImpl,
    canister::recipe::Resolve,
    files::{Confined, FileSystem, HostFileSystem, RootError},
    host::Host,
    manifest::{self, ProjectRootLocate as _},
    store_id, untrusted,
};

#[derive(Debug, Snafu)]
pub enum ContextInitError {
    #[snafu(display("failed to initialize directories"))]
    Directories {
        source: crate::directories::DirectoriesError,
    },

    #[snafu(display("failed to get current working directory"))]
    Cwd { source: std::io::Error },

    #[snafu(display("failed to convert path to UTF-8"))]
    Utf8Path { source: FromPathBufError },

    #[snafu(display("failed to lock identity directory"))]
    IdentityDirectory {
        source: icp_project::fs::lock::LockError,
    },

    #[snafu(display("failed to lock package cache directory"))]
    PackageCache {
        source: icp_project::fs::lock::LockError,
    },

    #[snafu(display(
        "an untrusted project is run from the directory that holds its icp.yaml, or named with \
         --project-root-override"
    ))]
    UntrustedRoot {
        source: manifest::ProjectRootLocateError,
    },

    #[snafu(display("failed to confine the untrusted project to its directory"))]
    Confine { source: RootError },

    #[snafu(display("{var} must be a whole number of at least 1, but is '{value}'"))]
    InvalidPluginLimit { var: &'static str, value: String },
}

/// Seconds of compute one sync plugin run may use, time spent waiting on
/// canister calls not counted. Unset, the runtime's default (60).
pub const PLUGIN_COMPUTE_LIMIT_ENV: &str = "ICP_CLI_PLUGIN_COMPUTE_LIMIT_SECS";

/// The most linear memory one sync plugin may use, in MiB. Unset, the
/// runtime's default (4 GiB).
pub const PLUGIN_MEMORY_LIMIT_ENV: &str = "ICP_CLI_PLUGIN_MEMORY_LIMIT_MIB";

/// The longest one sync plugin may run, in seconds, canister calls included.
/// Unset, there is no limit.
pub const PLUGIN_WALL_CLOCK_LIMIT_ENV: &str = "ICP_CLI_PLUGIN_WALL_CLOCK_LIMIT_SECS";

/// The limits sync plugins are held to on this machine, read from the
/// environment. A malformed value fails rather than falling back, so a typo
/// cannot leave an operator believing a limit is in force when it is not.
fn plugin_limits() -> Result<icp_sync_plugin::Limits, ContextInitError> {
    let mut limits = icp_sync_plugin::Limits::default();
    if let Some(secs) = positive_env(PLUGIN_COMPUTE_LIMIT_ENV)? {
        limits.compute_secs = secs;
    }
    if let Some(mib) = positive_env(PLUGIN_MEMORY_LIMIT_ENV)? {
        limits.memory_bytes = mib.saturating_mul(1 << 20);
    }
    if let Some(secs) = positive_env(PLUGIN_WALL_CLOCK_LIMIT_ENV)? {
        limits.wall_clock = Some(Duration::from_secs(secs));
    }
    Ok(limits)
}

fn positive_env(var: &'static str) -> Result<Option<u64>, ContextInitError> {
    let Some(raw) = std::env::var_os(var) else {
        return Ok(None);
    };
    match raw.to_str().map(|value| value.trim().parse::<u64>()) {
        Some(Ok(value)) if value >= 1 => Ok(Some(value)),
        _ => InvalidPluginLimitSnafu {
            var,
            value: raw.to_string_lossy().into_owned(),
        }
        .fail(),
    }
}

/// With `untrusted`, the project is read through a filesystem confined to
/// its root and vetted by [`icp_project::untrusted`] before any command acts
/// on it. The root is located up front for that, so there has to be a project.
pub fn initialize(
    project_root_override: Option<PathBuf>,
    debug: bool,
    password_func: PasswordFunc,
    pem_session_duration: Option<Duration>,
    untrusted: bool,
) -> Result<Context, ContextInitError> {
    // Setup global directory structure
    let dirs = Arc::new(Directories::new().context(DirectoriesSnafu)?);

    // Project Root. On Unix, prefer $PWD (the logical path the user cd'd
    // through) over getcwd(3), which resolves symlinks to the physical path
    // and would break upward traversal when the user is inside a symlinked
    // directory whose manifest sits above the symlink's location.
    //
    // Guard with an inode check: if $PWD was inherited from a parent process
    // that used chdir(2) without updating $PWD, the two paths point to
    // different inodes and we fall back to getcwd(). Because `metadata()`
    // follows symlinks, a symlinked $PWD still resolves to the same inode as
    // getcwd(), so the symlink case still works.
    #[cfg(unix)]
    let cwd: PathBuf = {
        let real = PathBuf::try_from(current_dir().context(CwdSnafu)?).context(Utf8PathSnafu)?;
        match std::env::var("PWD")
            .ok()
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .filter(|p| same_inode(p.as_path(), real.as_path()))
        {
            Some(logical) => logical,
            None => real,
        }
    };

    #[cfg(not(unix))]
    let cwd: PathBuf =
        PathBuf::try_from(current_dir().context(CwdSnafu)?).context(Utf8PathSnafu)?;

    // A relative override is taken from the working directory: the
    // filesystem an untrusted project is confined to matches every path
    // against the root as spelled, so the root has to be a whole path.
    let project_root_override = project_root_override.map(|dir| cwd.join(dir));

    // An untrusted project is the directory the command stands in, or the
    // one it was pointed at, and nothing is searched for. Finding a root
    // otherwise means reading manifests above and following the dependencies
    // they name, before there is a root to hold those reads to, and it lets
    // a project above adopt this one and widen what it may read.
    let project_root_override = if untrusted {
        Some(project_root_override.unwrap_or_else(|| cwd.clone()))
    } else {
        project_root_override
    };
    let project_root_locate = Arc::new(manifest::ProjectRootLocateImpl::new(
        cwd,
        project_root_override,
    ));

    // An untrusted project is confined to its directory in what it reads.
    let confined = if untrusted {
        let root = project_root_locate.locate().context(UntrustedRootSnafu)?;
        Some(Confined::new(&root).context(ConfineSnafu)?)
    } else {
        None
    };

    // Canister ID Store
    let ids = Arc::new(store_id::AccessImpl::new(project_root_locate.clone()));

    // Canister Artifact Store (wasm)
    let artifacts = Arc::new(ArtifactStore::new(project_root_locate.clone()));

    // Prepare http client
    let http_client = reqwest::Client::new();

    // Package cache. One instance, shared by everything that reads or writes
    // it, so the directory lock is taken once per process rather than once per
    // holder.
    let pkg_cache = Arc::new(dirs.package_cache().context(PackageCacheSnafu)?);

    // Wasm modules named by a manifest but not contained in the project
    let wasm = Arc::new(crate::wasm::Fetcher::new(
        http_client.clone(),
        pkg_cache.clone(),
    ));

    // The project's files come from this machine: the whole of it for the
    // user's own project, the project directory alone for an untrusted one.
    let files: Arc<dyn FileSystem> = match &confined {
        Some(confined) => Arc::new(confined.clone()),
        None => Arc::new(HostFileSystem),
    };

    // Recipes: fetched for the user's own project, refused for an untrusted
    // one, which states its steps itself.
    let recipe: Arc<dyn Resolve> = if untrusted {
        Arc::new(untrusted::NoRecipes)
    } else {
        Arc::new(RecipeFetcher {
            http_client,
            pkg_cache,
        })
    };

    // Canister builder
    let builder = Arc::new(Builder::new(wasm.clone(), files.clone()));

    // Canister syncer
    let syncer = Arc::new(Syncer::host(
        wasm.clone(),
        Arc::new(icp_sync_plugin::Wasmtime::new(plugin_limits()?)),
    ));

    // Project loader
    let pload = ProjectLoadImpl {
        project_root_locate: project_root_locate.clone(),
        recipe,
        files: files.clone(),
    };

    let pload: Arc<dyn ProjectLoad> = if untrusted {
        Arc::new(Lazy::new(untrusted::Vetted::new(pload, files.clone())))
    } else {
        Arc::new(Lazy::new(pload))
    };

    // Telemetry data bag (written by subsystems, read at session finish)
    let telemetry_data = Arc::new(crate::telemetry_data::TelemetryData::default());

    // Identity loader
    let idload = Arc::new(identity::Loader::new(
        dirs.identity().context(IdentityDirectorySnafu)?,
        password_func.clone(),
        pem_session_duration,
        telemetry_data.clone(),
    ));
    if let Ok(mockdir) = std::env::var("ICP_CLI_KEYRING_MOCK_DIR") {
        keyring::set_default_credential_builder(Box::new(
            crate::identity::keyring_mock::MockKeyring {
                dir: PathBuf::from(mockdir),
            },
        ));
    }

    // Agent creator
    let agent_creator = Arc::new(agent::Creator);

    // Network accessor
    let netaccess = Arc::new(crate::network::Accessor {
        project_root_locate: project_root_locate.clone(),
        descriptors: dirs.port_descriptor(),
        agent: agent_creator.clone(),
    });

    // Setup environment
    Ok(Context {
        host: Host {
            project: pload,
            files,
            ids,
            artifacts,
            builder,
            syncer,
            wasm,
            network: netaccess.clone(),
            random: Arc::new(icp_project::random::HostRandom),
            timer: Arc::new(icp_project::timer::HostTimer),
            observer: telemetry_data.clone(),
        },
        dirs,
        network_dirs: netaccess.clone(),
        identity: idload,
        agent: agent_creator,
        debug,
        telemetry_data,
        password_func,
    })
}

#[cfg(unix)]
fn same_inode(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(ma), Ok(mb)) => ma.dev() == mb.dev() && ma.ino() == mb.ino(),
        _ => false,
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::sync::Mutex;

    use camino_tempfile::Utf8TempDir;

    use super::*;

    // Serializes tests that mutate $PWD, since cargo test runs tests in parallel.
    static ENV_MUTEX: Mutex<()> = Mutex::new(());

    #[test]
    fn stale_pwd_is_ignored() {
        let _guard = ENV_MUTEX.lock().unwrap();

        let stale = Utf8TempDir::new().unwrap();
        let real = PathBuf::try_from(std::env::current_dir().unwrap()).unwrap();

        let old_pwd = std::env::var("PWD").ok();
        // SAFETY: ENV_MUTEX serializes all tests that mutate $PWD.
        unsafe { std::env::set_var("PWD", stale.path()) };

        let resolved = match std::env::var("PWD")
            .ok()
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .filter(|p| same_inode(p.as_path(), real.as_path()))
        {
            Some(logical) => logical,
            None => real.clone(),
        };

        match old_pwd {
            Some(v) => unsafe { std::env::set_var("PWD", v) },
            None => unsafe { std::env::remove_var("PWD") },
        }

        assert_eq!(
            resolved, real,
            "stale $PWD should be ignored in favour of getcwd()"
        );
    }
}
