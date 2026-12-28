---
title: Build, Deploy, Sync
description: Understand the three phases that move canister source code to a running, configured state on the Internet Computer.
---

Canisters go through three distinct phases when moving from source code to running on the Internet Computer.

```
Source Code → [Build] → WASM → [Deploy] → Running Canister → [Sync] → Configured State
```

Each phase has a specific purpose:

| Phase | Purpose | Commands |
|-------|---------|----------|
| **Build** | Compile source to WASM | `icp build` or `icp deploy` |
| **Deploy** | Create canister and install WASM | `icp deploy` |
| **Sync** | Post-deployment configuration | `icp deploy` or `icp sync` |

**Note:** `icp deploy` runs all three phases in sequence. Use individual commands when you need more control.

## Build Phase

The build phase transforms your source code into WebAssembly (WASM) bytecode.

### What Happens

1. Build steps from your configuration execute in sequence
2. Each step can run commands, copy files, or process assets
3. The final output is a `.wasm` file ready for deployment

### Key Points

- icp-cli **delegates** compilation to your language toolchain (Cargo for rust, mops for Motoko, etc.)
- The toolchain decides whether rebuilding is necessary.
- As part of the build phase you might build assets to be synchronized to the canister after the WASM is installed. For example, bundled web assets to serve a frontend.

### Build Step Types

**Script** — Run shell commands:

```yaml
build:
  steps:
    - type: script
      commands:
        - cargo build --target wasm32-unknown-unknown --release
        - |-
          TARGET_DIR=$(cargo metadata --format-version 1 --no-deps | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
          cp "${TARGET_DIR}/wasm32-unknown-unknown/release/my_canister.wasm" "$ICP_WASM_OUTPUT_PATH"
```

**Pre-built** — Use existing WASM:

```yaml
build:
  steps:
    - type: pre-built
      path: dist/canister.wasm
      sha256: abc123...  # Optional integrity check
```

**Assets** — Bundle static files:

```yaml
build:
  steps:
    - type: script
      commands:
        - npm run build
```

### Environment Variables

Scripts have access to:

- `ICP_WASM_OUTPUT_PATH` — Where to place the final WASM
- `ICP_CLI_ENVIRONMENT` — The environment being built for (e.g. `local`, `staging`). It may differ from the environment the wasm is installed to: `icp canister install` without `--wasm` reuses the most recent build, which `icp project bundle` overwrites with an `ic` build by default.

Scripts run with the canister directory as the current working directory.

See [Environment Variables Reference](../reference/environment-variables.md) for all available variables.

## Deploy Phase

The deploy phase creates or updates canisters on a network.

### First Deployment

When deploying a canister for the first time:

1. An empty canister is **created** on the network
2. The canister receives a unique **canister ID**
3. Initial **cycles** are allocated
4. Canister **settings** are applied (memory, compute allocation, etc.)
5. Your WASM code is **installed**

### Subsequent Deployments

When the canister already exists and the WASM has changed:

1. The existing canister is located by ID
2. The canister is **stopped** (waits for in-flight messages to finish)
3. New WASM code is **upgraded** (preserving stable memory)
4. The canister is **started** again
5. Settings are updated if changed

Stopping the canister before upgrading ensures no messages are being processed during the code swap, preventing potential data inconsistencies.

When auto mode detects no change to the WASM or install arguments, it skips steps 2 through 4. Nothing is installed and the canister is not stopped, so one that was running keeps running. See [Unchanged WASM](#unchanged-wasm) for the exact rule and how to override it.

## Sync Phase

The sync phase handles post-deployment operations that depend on the canister being deployed.

### Common Use Cases

- **Asset canisters** — Upload static files after the canister is running
- **Seeding or configuring state** — Make post-deployment canister calls

### Plugin Sync Steps

A `plugin` sync step runs a sandboxed WebAssembly [sync plugin](sync-plugins.md)
against the canister being synced. This is how post-deployment operations like
asset uploads work — for frontend canisters you typically upload your built
assets with a plugin provided by a recipe (such as `@dfinity/asset-canister`)
rather than a built-in step.

A plugin can call update and query methods on the canister and read directories
and files you declare, all inside a WASI sandbox with no network or write access.
See [Sync Plugins](sync-plugins.md) for the full mechanism and [Writing a Sync
Plugin](../guides/writing-sync-plugins.md) to author your own.

### Script Sync Steps

You can also run arbitrary shell commands in sync steps:

```yaml
sync:
  steps:
    - type: script
      commands:
        - my-tool upload --canister "$ICP_CLI_CID" --env "$ICP_CLI_ENVIRONMENT"
```

### Environment Variables

Script sync steps have access to:

- `ICP_CLI_ENVIRONMENT` — The current environment name (e.g. `local`, `staging`)
- `ICP_CLI_NETWORK` — The current network name (e.g. `local`, `ic`)
- `ICP_CLI_CID` — The canister ID of the canister being synced
- `ICP_CLI_CID_<NAME>` — The canister ID of every canister with a registered ID in the current environment (name uppercased, non-alphanumeric characters replaced with `_`)

See [Environment Variables Reference](../reference/environment-variables.md#sync-script-variables) for full details.

### When Sync Runs

- Automatically after `icp deploy`
- Manually with `icp sync`

Run sync without redeploying:

```bash
icp sync my-canister
```

## The Full Picture

### What `icp deploy` Does

The `icp deploy` command is a composite command that executes multiple steps in sequence:

1. **Build** — Compile all target canisters to WASM (always runs)
2. **Create** — Create canisters on the network (only for canisters that don't exist yet)
3. **Update Canister Environment Variables** — For each canister being deployed:
   - Collects IDs of all canisters in the environment
   - Creates `PUBLIC_CANISTER_ID:<name>` variables for each canister
   - Merges with any custom `environment_variables` from settings
   - Updates canister settings via the Management Canister

   This step enables canisters to discover each other without hardcoding IDs. See [Canister Discovery](canister-discovery.md) for details.
4. **Update Settings** — Apply canister settings (controllers, memory allocation, compute allocation, etc.)
5. **Install** — Install WASM code into canisters (skipped when no code or argument change is detected — see [Unchanged WASM](#unchanged-wasm))
6. **Sync** — Run post-deployment steps like asset uploads (only if sync steps are configured)

### Initial vs Follow-up Deployments

**First deployment:**
- All steps run
- New canisters are created on the network
- Settings are applied
- WASM code is installed (install mode)

**Subsequent deployments:**
- Skip the canister creation
- Settings and Canister Environment Variables are applied if they've changed.
- If the WASM or recorded arguments changed, canisters are stopped, the code is upgraded (preserving canister state), then canisters are restarted
- If neither change is detected, nothing is installed and the canister is not stopped — see [Unchanged WASM](#unchanged-wasm)

Unlike `icp canister create` (which prints "already exists" and exits), `icp deploy` silently skips creation for existing canisters and continues with the remaining steps.

### Install Modes

The `--mode` flag controls how WASM is installed:

```bash
# Auto (default) — install for new canisters, upgrade for existing,
# skip installation when no code or argument change is detected
icp deploy

# Install — only works on empty canisters
icp deploy --mode install

# Upgrade — preserves state, runs upgrade hooks
icp deploy --mode upgrade

# Reinstall — clears all state (use with caution)
icp deploy --mode reinstall
```

### Unchanged WASM

Under the default `--mode auto`, `icp deploy` does not upgrade a canister that
already runs the WASM being deployed unless it detects different install
arguments or you explicitly supply arguments. It reports the canister as skipped and
moves on:

```
Installing canisters:
  my-canister  Skipped (wasm unchanged)
Already up to date: my-canister. Deploy with `--mode upgrade` to reinstall and re-run post_upgrade with the configured arguments.
```

This matters because an upgrade is not free. To install code, the Internet
Computer requires the canister to be stopped first, so `icp deploy` stops it,
installs, and starts it again — and between those points the canister answers
no calls. Reinstalling a module byte-for-byte identical to the one already
running buys nothing in exchange for that outage. The common case is a frontend
or asset canister: its contents change on every deploy, but its WASM does not,
and those contents are uploaded by the [sync phase](#sync-phase), which needs
the canister *running*.

A deploy skips the install only when all four of these hold:

1. **The mode was inferred**, i.e. `--mode auto` (the default). A mode you name
   explicitly is an instruction and is always carried out.
2. **The module hashes match** — the SHA-256 of the WASM about to be installed
   equals the hash the canister reports for the module it runs. The hash is the
   canister's own, so a module installed by some other tool counts too.
3. **No arguments were given on the command line.** `--args` and `--args-file`
   imply `--mode upgrade`, even `--args '()'`: arguments you just typed are
   always delivered rather than silently dropped.
4. **No argument change was detected.** The last deployment's argument hash
   either matches the bytes that would be passed now or is unavailable.

Every other phase of the deploy runs as usual. Settings and canister
environment variables are still applied, and sync steps still run, so a
frontend's assets are uploaded whether or not its WASM changed.

#### Manifest install arguments

When the WASM matches, `icp deploy` checks the latest code deployment in
`canister_info` for the SHA-256 hash of the arguments it received. A different
hash triggers an upgrade even with unchanged code. The comparison uses the
encoded bytes of `upgrade_args`, falling back to `init_args` and then to an
empty Candid tuple. Different encodings of equivalent values can trigger an
upgrade.

For example, if the first install passed `init_args` and the manifest gives
different `upgrade_args`, the next deploy applies those arguments once.
Repeating the deploy with the same arguments skips the upgrade.

If the history query fails, the latest deployment is missing, or it has no
argument hash, auto mode keeps the WASM-only rule. Use `--mode upgrade` to
guarantee delivery in that case.

#### Forcing an upgrade

Pass `--mode upgrade` to install the WASM regardless:

```bash
icp deploy --mode upgrade
```

The upgrade uses the manifest's `upgrade_args`, falling back to its `init_args`.
Use it when you want `post_upgrade` to run again — for example when the canister reads its
[canister environment variables](canister-discovery.md) or other settings at
upgrade time and caches them, and you have changed one.

Passing arguments directly has the same effect, for the one deploy:

```bash
icp deploy --args '(opt 42 : opt nat8)'
```

### Equivalent Individual Commands

What `icp deploy` does can be broken down into:

```bash
icp build                         # 1. Build
icp canister create               # 2. Create (if needed)
# (canister env vars updated)     # 3. Set environment variables
# (canister settings updated)     # 4. Sync settings
icp canister install --mode auto  # 5. Install (same skip applies)
icp sync                          # 6. Sync (if configured)
```

### Running Phases Separately

For more control, run phases individually:

```bash
# Build only — compile without deploying
icp build

# Sync only — re-upload assets without rebuilding or reinstalling
icp sync
```

**When to run separately:**

- `icp build` — Verify compilation succeeds before deploying
- `icp sync` — Update assets without redeploying code (faster iteration for frontends)

**Note:** `icp deploy` always builds first. There's no way to skip the build phase during deploy. The build phase relies on the underlying toolchain (Cargo, moc, etc.) handling incremental compilation.

## Next Steps

- [Local Development](../guides/local-development.md) — Apply this in practice
- [Canister Discovery](canister-discovery.md) — How canisters discover each other

[Browse all documentation →](../index.md)
