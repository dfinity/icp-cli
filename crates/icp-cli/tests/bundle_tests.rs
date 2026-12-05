use std::{
    fs,
    io::{BufReader, Read as _},
};

use camino::Utf8Component;
use flate2::bufread::GzDecoder;
use icp_project::{
    fs::{create_dir_all, read_to_string, write, write_string},
    prelude::*,
};
use indoc::formatdoc;
use predicates::{
    ord::eq,
    prelude::PredicateBooleanExt,
    str::{PredicateStrExt, contains},
};
use sha2::{Digest, Sha256};
use tar::Archive;

use crate::common::{
    ENVIRONMENT_RANDOM_PORT, NETWORK_RANDOM_PORT, TestContext, build_sync_plugin_example, clients,
};

mod common;

/// Bundle a standard multi-canister project: a script-built backend canister and a
/// canister with a plugin sync step that seeds data on deploy. Verify archive structure,
/// manifest content, and that the extracted bundle deploys and runs the bundled plugin.
#[tokio::test]
async fn bundle_and_deploy() {
    let ctx = TestContext::new();

    let project_dir = ctx.create_project_dir("icp");

    // A small WASM to serve as the pre-built artifact for the backend.
    let backend_wasm = ctx.make_asset("example_icp_mo.wasm");

    // The registry canister and its sync plugin come from the example project: on deploy the
    // plugin reads the preopened `seed-data` dir and registers each file with the canister.
    let (registry_wasm, plugin_wasm) = build_sync_plugin_example();

    let seed_data = project_dir.join("seed-data");
    create_dir_all(&seed_data).expect("failed to create seed-data");
    write_string(&seed_data.join("fruit-01.txt"), "apple").expect("failed to write fruit-01.txt");
    write_string(&seed_data.join("fruit-02.txt"), "banana").expect("failed to write fruit-02.txt");
    write_string(&seed_data.join("fruit-03.txt"), "cherry").expect("failed to write fruit-03.txt");

    let pm = formatdoc! {r#"
        canisters:
          - name: backend
            build:
              steps:
                - type: script
                  command: cp '{backend_wasm}' "$ICP_WASM_OUTPUT_PATH"

          - name: registry
            build:
              steps:
                - type: script
                  command: cp '{registry_wasm}' "$ICP_WASM_OUTPUT_PATH"
            sync:
              steps:
                - type: plugin
                  path: {plugin_wasm}
                  files:
                    seed: seed-data

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    assert!(bundle_path.exists(), "bundle file was not created");

    // The plugin is stored once, at the archive root, named by its content hash.
    let plugin_sha = hex::encode(Sha256::digest(
        fs::read(plugin_wasm.as_std_path()).expect("failed to read plugin wasm"),
    ));
    let plugin_store_path = format!("plugins/{plugin_sha}.wasm");
    // Each canister wasm likewise, at `canisters/<sha256>.wasm`.
    let canister_store_path = |wasm: &Path| {
        let bytes = fs::read(wasm.as_std_path()).expect("failed to read canister wasm");
        format!("canisters/{}.wasm", hex::encode(Sha256::digest(bytes)))
    };
    let backend_store_path = canister_store_path(&backend_wasm);
    let registry_store_path = canister_store_path(&registry_wasm);

    // Extract and inspect archive contents.
    let bundle_bytes = fs::read(bundle_path.as_std_path()).expect("failed to read bundle");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    let mut archive = Archive::new(gz);

    let mut found_manifest = false;
    let mut found_backend_wasm = false;
    let mut found_registry_wasm = false;
    let mut found_plugin_wasm = false;
    let mut found_seed_data = false;
    let mut manifest_yaml = String::new();

    for entry in archive.entries().expect("failed to read archive entries") {
        let mut entry = entry.expect("failed to read archive entry");
        let path = entry
            .path()
            .expect("failed to get entry path")
            .to_string_lossy()
            .into_owned();

        match path.as_str() {
            "icp.yaml" => {
                found_manifest = true;
                entry
                    .read_to_string(&mut manifest_yaml)
                    .expect("failed to read icp.yaml");
            }
            p if p == backend_store_path => {
                found_backend_wasm = true;
            }
            p if p == registry_store_path => {
                found_registry_wasm = true;
            }
            p if p == plugin_store_path => {
                found_plugin_wasm = true;
            }
            p if p.starts_with("plugins/registry/0/files/seed-data/") => {
                found_seed_data = true;
            }
            _ => {}
        }
    }

    assert!(found_manifest, "icp.yaml not found in bundle");
    assert!(
        found_backend_wasm,
        "{backend_store_path} not found in bundle"
    );
    assert!(
        found_registry_wasm,
        "{registry_store_path} not found in bundle"
    );
    assert!(found_plugin_wasm, "{plugin_store_path} not found in bundle");
    assert!(
        found_seed_data,
        "seed-data files not found under plugins/registry/0/files/seed-data/ in bundle"
    );

    // Manifest must convert build steps to pre-built and must not contain script or recipe steps.
    assert!(
        manifest_yaml.contains("pre-built"),
        "bundle manifest should have pre-built build steps"
    );
    assert!(
        !manifest_yaml.contains("type: script"),
        "bundle manifest should not contain script steps"
    );
    assert!(
        !manifest_yaml.contains("recipe:"),
        "bundle manifest should not contain recipe sections"
    );
    assert!(
        manifest_yaml.contains("sha256:"),
        "bundle manifest should include sha256 for pre-built wasms"
    );
    assert!(
        manifest_yaml.contains(&format!("path: {plugin_store_path}")),
        "bundle manifest should point the plugin step at the store: {manifest_yaml}"
    );
    for store_path in [&backend_store_path, &registry_store_path] {
        assert!(
            manifest_yaml.contains(&format!("path: {store_path}")),
            "bundle manifest should point each pre-built step at the store: {manifest_yaml}"
        );
    }

    // Extract bundle to a fresh directory and deploy from it.
    let bundle_dir = project_dir.join("bundle-extracted");
    create_dir_all(&bundle_dir).expect("failed to create bundle-extracted dir");

    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    let mut archive = Archive::new(gz);
    archive
        .unpack(bundle_dir.as_std_path())
        .expect("failed to extract bundle");

    let _g = ctx.start_network_in(&bundle_dir, "random-network").await;
    ctx.ping_until_healthy(&bundle_dir, "random-network");

    clients::icp(&ctx, &bundle_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    // deploy also runs the bundled plugin sync step, which seeds the registry canister.
    ctx.icp()
        .current_dir(&bundle_dir)
        .args(["deploy", "--environment", "random-environment"])
        .assert()
        .success();

    // Verify the backend canister responds to a query call.
    ctx.icp()
        .current_dir(&bundle_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "backend",
            "greet",
            "(\"world\")",
        ])
        .assert()
        .success()
        .stdout(eq("(\"Hello, world!\")").trim());

    // Verify the bundled plugin ran during deploy and registered all three seed files.
    ctx.icp()
        .current_dir(&bundle_dir)
        .args([
            "canister",
            "call",
            "registry",
            "show",
            "()",
            "--query",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success()
        .stdout(
            contains("apple")
                .and(contains("banana"))
                .and(contains("cherry")),
        );
}

/// Bundle a workspace whose *dependency* owns the plugin sync step, then deploy the
/// extracted tree. Covers the paths that only resolve at deploy time: a dependency's
/// pre-built wasm is referenced through `../../canisters/<sha256>.wasm` and its
/// plugin wasm through `../../plugins/<sha256>.wasm`, both at the archive root,
/// and its preopened dir is unpacked under it.
#[tokio::test]
async fn bundle_with_dependency_deploys() {
    let ctx = TestContext::new();

    let project_dir = ctx.create_project_dir("icp");
    let app_wasm = ctx.make_asset("example_icp_mo.wasm");
    let (registry_wasm, plugin_wasm) = build_sync_plugin_example();

    // The dependency's plugin reads its own `seed-data` dir on deploy.
    let dep_dir = project_dir.join("vendor/openemail");
    let seed_data = dep_dir.join("seed-data");
    create_dir_all(&seed_data).expect("failed to create seed-data");
    write_string(&seed_data.join("fruit-01.txt"), "apple").expect("failed to write fruit-01.txt");
    write_string(&seed_data.join("fruit-02.txt"), "banana").expect("failed to write fruit-02.txt");

    write_string(
        &dep_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: registry
                build:
                  steps:
                    - type: script
                      command: cp '{registry_wasm}' "$ICP_WASM_OUTPUT_PATH"
                sync:
                  steps:
                    - type: plugin
                      path: {plugin_wasm}
                      files:
                        seed: seed-data

            {ENVIRONMENT_RANDOM_PORT}
        "#},
    )
    .expect("failed to write dependency manifest");

    write_string(
        &project_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: app
                build:
                  steps:
                    - type: script
                      command: cp '{app_wasm}' "$ICP_WASM_OUTPUT_PATH"

            dependencies:
              - name: openemail
                path: ./vendor/openemail
                canisters: [registry]

            {NETWORK_RANDOM_PORT}
            {ENVIRONMENT_RANDOM_PORT}
        "#},
    )
    .expect("failed to write project manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    let bundle_bytes = fs::read(bundle_path.as_std_path()).expect("failed to read bundle");
    let bundle_dir = project_dir.join("bundle-extracted");
    create_dir_all(&bundle_dir).expect("failed to create bundle-extracted dir");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    Archive::new(gz)
        .unpack(bundle_dir.as_std_path())
        .expect("failed to extract bundle");

    let _g = ctx.start_network_in(&bundle_dir, "random-network").await;
    ctx.ping_until_healthy(&bundle_dir, "random-network");

    clients::icp(&ctx, &bundle_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    ctx.icp()
        .current_dir(&bundle_dir)
        .args(["deploy", "--environment", "random-environment"])
        .assert()
        .success();

    ctx.icp()
        .current_dir(&bundle_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "app",
            "greet",
            "(\"world\")",
        ])
        .assert()
        .success()
        .stdout(eq("(\"Hello, world!\")").trim());

    // The dependency canister keeps its workspace store key, and its bundled
    // plugin ran during deploy with the archived seed data.
    ctx.icp()
        .current_dir(&bundle_dir)
        .args([
            "canister",
            "call",
            "vendor/openemail:registry",
            "show",
            "()",
            "--query",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success()
        .stdout(contains("apple").and(contains("banana")));
}

/// Bundle a project whose canister settings read environment variable values from
/// files, both in the canister's own settings and in an environment override. The
/// values must be written into the bundled manifest inline, since the files
/// themselves do not travel with the bundle.
#[test]
fn bundle_inlines_file_backed_env_vars() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    write_string(&project_dir.join("api-key"), "s3cret\n").expect("failed to write api key");
    write_string(&project_dir.join("staging-api-key"), "staging-s3cret\n")
        .expect("failed to write staging api key");

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            settings:
              environment_variables:
                API_KEY:
                  path: ./api-key
            build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"

        networks:
          - name: random-network
            mode: managed
            gateway:
              port: 0

        environments:
          - name: random-environment
            network: random-network
            settings:
              my-canister:
                environment_variables:
                  API_KEY:
                    path: ./staging-api-key
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    let bundle_bytes = fs::read(bundle_path.as_std_path()).expect("failed to read bundle");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    let mut archive = Archive::new(gz);

    let mut manifest_yaml = String::new();
    for entry in archive.entries().expect("failed to read archive entries") {
        let mut entry = entry.expect("failed to read archive entry");
        let path = entry
            .path()
            .expect("failed to get entry path")
            .to_string_lossy()
            .into_owned();
        if path == "icp.yaml" {
            entry
                .read_to_string(&mut manifest_yaml)
                .expect("failed to read icp.yaml");
        }
    }

    assert!(
        manifest_yaml.contains("API_KEY: s3cret"),
        "the canister's own value should be inlined; manifest: {manifest_yaml}"
    );
    assert!(
        manifest_yaml.contains("API_KEY: staging-s3cret"),
        "the environment override's value should be inlined; manifest: {manifest_yaml}"
    );
    assert!(
        !manifest_yaml.contains("api-key"),
        "no file reference should survive in the bundled manifest: {manifest_yaml}"
    );
}

/// A file backing an environment variable that lives outside the project must be
/// rejected, in a canister's own settings as well as in an environment override —
/// its contents would otherwise be inlined into an archive meant to be handed on.
#[test]
fn bundle_rejects_env_var_file_outside_project() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    let outside = project_dir
        .parent()
        .expect("project dir has no parent")
        .join("outside-secret.txt");
    write_string(&outside, "s3cret\n").expect("failed to write the outside secret");

    let canister_settings = formatdoc! {r#"
        canisters:
          - name: my-canister
            settings:
              environment_variables:
                API_KEY:
                  path: ../outside-secret.txt
            build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};

    write_string(&project_dir.join("icp.yaml"), &canister_settings)
        .expect("failed to write project manifest");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(
            contains("API_KEY")
                .and(contains("my-canister"))
                .and(contains("outside the project directory")),
        );

    // Same file, reached through an environment override instead.
    let env_override = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"

        networks:
          - name: random-network
            mode: managed
            gateway:
              port: 0

        environments:
          - name: random-environment
            network: random-network
            settings:
              my-canister:
                environment_variables:
                  API_KEY:
                    path: ../outside-secret.txt
    "#};

    write_string(&project_dir.join("icp.yaml"), &env_override)
        .expect("failed to write project manifest");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(
            contains("API_KEY")
                .and(contains("my-canister"))
                .and(contains("outside the project directory")),
        );
}

/// Bundle a canister whose environment override uses an external init_args file.
/// The file must be copied into the archive at a normalized path and the manifest
/// reference rewritten to match.
#[test]
fn bundle_inlines_external_init_args_file() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    write_string(&project_dir.join("args.idl"), "(\"world\")").expect("failed to write args file");

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"

        networks:
          - name: random-network
            mode: managed
            gateway:
              port: 0

        environments:
          - name: random-environment
            network: random-network
            init_args:
              my-canister:
                path: ./args.idl
                format: candid
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    let bundle_bytes = fs::read(bundle_path.as_std_path()).expect("failed to read bundle");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    let mut archive = Archive::new(gz);

    let mut found_args_file = false;
    let mut manifest_yaml = String::new();

    for entry in archive.entries().expect("failed to read archive entries") {
        let mut entry = entry.expect("failed to read archive entry");
        let path = entry
            .path()
            .expect("failed to get entry path")
            .to_string_lossy()
            .into_owned();

        match path.as_str() {
            "icp.yaml" => {
                entry
                    .read_to_string(&mut manifest_yaml)
                    .expect("failed to read icp.yaml");
            }
            "init-args/my-canister/args.idl" => {
                found_args_file = true;
            }
            _ => {}
        }
    }

    assert!(
        found_args_file,
        "init-args/my-canister/args.idl not found in bundle"
    );
    assert!(
        manifest_yaml.contains("init-args/my-canister/args.idl"),
        "bundle manifest should reference the relocated init_args file"
    );
    assert!(
        !manifest_yaml.contains("./args.idl"),
        "bundle manifest should not contain the original relative path"
    );
}

/// The files behind an environment's `init_args` and `upgrade_args` overrides are
/// archived under directories of their own, so a canister that overrides both
/// keeps two distinct references in the bundled manifest.
#[test]
fn bundle_inlines_external_upgrade_args_file() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    write_string(&project_dir.join("init.idl"), "(\"world\")").expect("failed to write args file");
    write_string(&project_dir.join("upgrade.idl"), "(\"again\")")
        .expect("failed to write args file");

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"

        networks:
          - name: random-network
            mode: managed
            gateway:
              port: 0

        environments:
          - name: random-environment
            network: random-network
            init_args:
              my-canister:
                path: ./init.idl
                format: candid
            upgrade_args:
              my-canister:
                path: ./upgrade.idl
                format: candid
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    let bundle_bytes = fs::read(bundle_path.as_std_path()).expect("failed to read bundle");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    let mut archive = Archive::new(gz);

    let mut entries: Vec<String> = Vec::new();
    let mut manifest_yaml = String::new();

    for entry in archive.entries().expect("failed to read archive entries") {
        let mut entry = entry.expect("failed to read archive entry");
        let path = entry
            .path()
            .expect("failed to get entry path")
            .to_string_lossy()
            .into_owned();

        if path == "icp.yaml" {
            entry
                .read_to_string(&mut manifest_yaml)
                .expect("failed to read icp.yaml");
        }
        entries.push(path);
    }

    for expected in [
        "init-args/my-canister/init.idl",
        "upgrade-args/my-canister/upgrade.idl",
    ] {
        assert!(
            entries.iter().any(|e| e == expected),
            "{expected} not found in bundle; entries: {entries:?}"
        );
        assert!(
            manifest_yaml.contains(expected),
            "bundle manifest should reference {expected}"
        );
    }
}

/// A canister name that is a reserved Windows device name (e.g. `CON`) must be
/// sanitized for the archive entry names derived from it (prefixed with `_`) —
/// its plugin inputs, since its wasm is named by content — while the manifest
/// preserves the original name. (Other characters can no longer need sanitizing
/// since the strict name rule limits names to `[A-Za-z0-9_-]`.)
#[test]
fn bundle_sanitizes_canister_name_for_paths() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");
    write(
        &project_dir.join("plugin.wasm"),
        b"\x00asm\x01\x00\x00\x00plugin",
    )
    .expect("failed to write plugin");
    write_string(&project_dir.join("config.toml"), "key=value").expect("failed to write config");

    let pm = formatdoc! {r#"
        canisters:
          - name: CON
            build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
            sync:
              steps:
                - type: plugin
                  path: plugin.wasm
                  files:
                    - config.toml
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    let bundle_bytes = fs::read(bundle_path.as_std_path()).expect("failed to read bundle");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    let mut archive = Archive::new(gz);

    let mut found_input = false;
    let mut manifest_yaml = String::new();

    for entry in archive.entries().expect("failed to read archive entries") {
        let mut entry = entry.expect("failed to read archive entry");
        let path = entry
            .path()
            .expect("failed to get entry path")
            .to_string_lossy()
            .into_owned();

        match path.as_str() {
            "icp.yaml" => {
                entry
                    .read_to_string(&mut manifest_yaml)
                    .expect("failed to read icp.yaml");
            }
            "plugins/_CON/0/files/config.toml" => {
                found_input = true;
            }
            _ => {}
        }
    }

    assert!(
        found_input,
        "plugins/_CON/0/files/config.toml not found in bundle"
    );
    assert!(
        manifest_yaml.contains("plugins/_CON/0/files/config.toml"),
        "bundle manifest should reference the sanitized plugin input path"
    );
    assert!(
        manifest_yaml.contains("name: CON"),
        "bundle manifest should preserve original canister name"
    );
}

/// A plugin sync `dirs` entry that contains `..` components but still resolves inside the
/// project must be accepted, and the `..` components must be lexically resolved before the path
/// is written into the archive or the rewritten manifest.
#[test]
fn bundle_normalizes_dotdot_within_project() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    // Bundling only reads and repackages the plugin wasm bytes, so any non-empty content works.
    write(&project_dir.join("plugin.wasm"), b"\x00asm\x01\x00\x00\x00")
        .expect("failed to write plugin wasm");

    // Preopened dir lives inside the project at ./shared-assets. The canister references it via
    // a path that goes `tmp/..` and resolves to the same location — proof that `..` is
    // handled lexically and doesn't have to point outside.
    let assets_dir = project_dir.join("shared-assets");
    create_dir_all(&assets_dir).expect("failed to create shared-assets dir");
    write_string(&assets_dir.join("index.html"), "hello").expect("failed to write asset");
    create_dir_all(&project_dir.join("tmp")).expect("failed to create tmp dir");

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
            sync:
              steps:
                - type: plugin
                  path: plugin.wasm
                  dirs:
                    - tmp/../shared-assets
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    let bundle_bytes = fs::read(bundle_path.as_std_path()).expect("failed to read bundle");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    let mut archive = Archive::new(gz);

    let mut found_dir = false;
    let mut manifest_yaml = String::new();

    for entry in archive.entries().expect("failed to read archive entries") {
        let mut entry = entry.expect("failed to read archive entry");
        let path = entry
            .path()
            .expect("failed to get entry path")
            .to_string_lossy()
            .into_owned();

        // Reject only `..` *path components* — substring matching would false-positive on
        // a legitimate filename like `foo..bar.txt`.
        if Path::new(&path)
            .components()
            .any(|c| matches!(c, Utf8Component::ParentDir))
        {
            panic!("archive entry '{path}' contains a '..' path component");
        }

        match path.as_str() {
            "icp.yaml" => {
                entry
                    .read_to_string(&mut manifest_yaml)
                    .expect("failed to read icp.yaml");
            }
            p if p.starts_with("plugins/my-canister/0/dirs/shared-assets/") => {
                found_dir = true;
            }
            _ => {}
        }
    }

    assert!(
        found_dir,
        "preopened dir not found under plugins/my-canister/0/dirs/shared-assets/ in bundle"
    );

    // Parse the rewritten manifest and inspect the actual sync dir field rather than
    // substring-matching the whole YAML.
    let parsed: serde_yaml::Value =
        serde_yaml::from_str(&manifest_yaml).expect("manifest yaml is invalid");
    let dir = parsed["canisters"][0]["sync"]["steps"][0]["dirs"][0]
        .as_str()
        .expect("expected sync step 0 to have a string `dirs[0]` field");
    assert_eq!(dir, "plugins/my-canister/0/dirs/shared-assets");
    assert!(
        !Path::new(dir)
            .components()
            .any(|c| matches!(c, Utf8Component::ParentDir)),
        "bundle manifest sync dir should not contain a '..' component: {dir}"
    );
}

/// Unlike `dirs`/`files`, a plugin step's `fields` reference nothing on disk, so bundling must
/// carry them into the rewritten manifest verbatim — a deploy from the bundle sees the same
/// configuration the original project declared.
#[test]
fn bundle_preserves_plugin_fields() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    write(&project_dir.join("plugin.wasm"), b"\x00asm\x01\x00\x00\x00")
        .expect("failed to write plugin wasm");

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
            sync:
              steps:
                - type: plugin
                  path: plugin.wasm
                  fields:
                    api_url: https://example.com
                    port: 8080
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    let bundle_bytes = fs::read(bundle_path.as_std_path()).expect("failed to read bundle");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    let mut archive = Archive::new(gz);

    let mut manifest_yaml = String::new();
    for entry in archive.entries().expect("failed to read archive entries") {
        let mut entry = entry.expect("failed to read archive entry");
        let path = entry
            .path()
            .expect("failed to get entry path")
            .to_string_lossy()
            .into_owned();
        if path == "icp.yaml" {
            entry
                .read_to_string(&mut manifest_yaml)
                .expect("failed to read icp.yaml");
        }
    }

    let parsed: serde_yaml::Value =
        serde_yaml::from_str(&manifest_yaml).expect("manifest yaml is invalid");
    let fields = &parsed["canisters"][0]["sync"]["steps"][0]["fields"];
    assert_eq!(fields["api_url"].as_str(), Some("https://example.com"));
    // `port` was written unquoted; loading stringifies it, so the rewritten
    // manifest carries a string too.
    assert_eq!(fields["port"].as_str(), Some("8080"));
}

/// A plugin sync step whose `dirs` entry resolves *outside* the project directory must be
/// rejected. Bundles can only reference files inside the project so the produced archive is portable.
#[test]
fn bundle_rejects_source_outside_project() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    write(&project_dir.join("plugin.wasm"), b"\x00asm\x01\x00\x00\x00")
        .expect("failed to write plugin wasm");

    // Preopened dir lives one directory above the project — outside its tree.
    let assets_dir = project_dir
        .parent()
        .expect("project dir has no parent")
        .join("shared-assets");
    create_dir_all(&assets_dir).expect("failed to create sibling assets dir");
    write_string(&assets_dir.join("index.html"), "hello").expect("failed to write asset");

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
            sync:
              steps:
                - type: plugin
                  path: plugin.wasm
                  dirs:
                    - ../shared-assets
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(contains("my-canister").and(contains("outside the project directory")));
}

/// A project with one canister whose plugin sync step declares `files:
/// seed: <entry>`, for the symlink tests: what `data/` holds is up to each.
#[cfg(unix)]
fn plugin_project_with_files_entry(ctx: &TestContext, entry: &str) -> PathBuf {
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");
    write(&project_dir.join("plugin.wasm"), b"\x00asm\x01\x00\x00\x00")
        .expect("failed to write plugin wasm");
    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
            sync:
              steps:
                - type: plugin
                  path: plugin.wasm
                  files:
                    seed: {entry}
    "#};
    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");
    project_dir
}

/// Every entry of the archive at `path`, as its archive path, entry type and
/// contents.
fn archive_entries(path: &Path) -> Vec<(String, tar::EntryType, Vec<u8>)> {
    let bytes = fs::read(path.as_std_path()).expect("failed to read bundle");
    let gz = GzDecoder::new(BufReader::new(bytes.as_slice()));
    let mut archive = Archive::new(gz);
    let mut out = Vec::new();
    for entry in archive.entries().expect("failed to read archive entries") {
        let mut entry = entry.expect("failed to read archive entry");
        let path = entry
            .path()
            .expect("failed to get entry path")
            .to_string_lossy()
            .into_owned();
        let kind = entry.header().entry_type();
        let mut data = Vec::new();
        entry.read_to_end(&mut data).expect("failed to read entry");
        out.push((path, kind, data));
    }
    out
}

/// A symlink inside a plugin directory that points somewhere inside the
/// project is copied into the bundle as what it points at — a file, or a whole
/// directory — so the archive holds regular files only and a project may link
/// to its own files freely.
#[cfg(unix)]
#[test]
fn bundle_copies_symlinks_inside_the_project_as_what_they_point_at() {
    let ctx = TestContext::new();
    let project_dir = plugin_project_with_files_entry(&ctx, "data");

    create_dir_all(&project_dir.join("data")).expect("failed to create dir");
    create_dir_all(&project_dir.join("common")).expect("failed to create dir");
    write_string(&project_dir.join("data/real.txt"), "real").expect("failed to write file");
    write_string(&project_dir.join("common/c.txt"), "common").expect("failed to write file");
    std::os::unix::fs::symlink("real.txt", project_dir.join("data/link.txt"))
        .expect("failed to create symlink");
    std::os::unix::fs::symlink("../common", project_dir.join("data/shared"))
        .expect("failed to create symlink");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    let entries = archive_entries(&bundle_path);
    assert!(
        entries
            .iter()
            .all(|(_, kind, _)| !kind.is_symlink() && !kind.is_hard_link()),
        "the archive holds a link: {:?}",
        entries.iter().map(|(p, k, _)| (p, *k)).collect::<Vec<_>>()
    );
    for (path, contents) in [
        ("plugins/my-canister/0/files/data/real.txt", "real"),
        ("plugins/my-canister/0/files/data/link.txt", "real"),
        ("plugins/my-canister/0/files/data/shared/c.txt", "common"),
    ] {
        let (_, kind, data) = entries
            .iter()
            .find(|(p, _, _)| p == path)
            .unwrap_or_else(|| panic!("{path} missing from {entries:?}"));
        assert!(kind.is_file(), "{path} is a {kind:?}");
        assert_eq!(data, contents.as_bytes(), "{path}");
    }
}

/// A symlink inside a plugin directory that leads outside the project fails
/// the bundle, naming the link and where it leads, rather than being recorded
/// as a link for the unpacking machine to follow.
#[cfg(unix)]
#[test]
fn bundle_rejects_symlink_pointing_outside_the_project() {
    let ctx = TestContext::new();
    let project_dir = plugin_project_with_files_entry(&ctx, "data");

    let outside = ctx.home_path().join("outside-secret.txt");
    write_string(&outside, "secret").expect("failed to write outside file");
    create_dir_all(&project_dir.join("data")).expect("failed to create dir");
    std::os::unix::fs::symlink(&outside, project_dir.join("data/leak.txt"))
        .expect("failed to create symlink");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(
            contains("leak.txt")
                .and(contains("outside-secret.txt"))
                .and(contains("outside the project directory")),
        );
}

/// A symlink to nothing cannot be copied as what it points at, and is named
/// rather than skipped.
#[cfg(unix)]
#[test]
fn bundle_rejects_dangling_symlink() {
    let ctx = TestContext::new();
    let project_dir = plugin_project_with_files_entry(&ctx, "data");

    create_dir_all(&project_dir.join("data")).expect("failed to create dir");
    std::os::unix::fs::symlink("nowhere.txt", project_dir.join("data/gone.txt"))
        .expect("failed to create symlink");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(
            contains("gone.txt")
                .and(contains("nowhere.txt"))
                .and(contains("does not exist")),
        );
}

/// A symlink back to a directory the bundle is in the middle of copying would
/// copy it without end; it is refused, naming the link.
#[cfg(unix)]
#[test]
fn bundle_rejects_symlink_cycle() {
    let ctx = TestContext::new();
    let project_dir = plugin_project_with_files_entry(&ctx, "data");

    create_dir_all(&project_dir.join("data/inner")).expect("failed to create dir");
    std::os::unix::fs::symlink("../../data", project_dir.join("data/inner/back"))
        .expect("failed to create symlink");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(contains("back").and(contains("cycle")));
}

/// A symlink that loops cannot be resolved at all, and that is the reason
/// given, rather than the link being called dangling.
#[cfg(unix)]
#[test]
fn bundle_rejects_symlink_loop() {
    let ctx = TestContext::new();
    let project_dir = plugin_project_with_files_entry(&ctx, "data");

    create_dir_all(&project_dir.join("data")).expect("failed to create dir");
    std::os::unix::fs::symlink("self", project_dir.join("data/self"))
        .expect("failed to create symlink");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(
            contains("cannot resolve")
                .and(contains("data/self"))
                .and(contains("does not exist").not()),
        );
}

/// The output path is checked against the copied directories by its spelling,
/// which a symlink inside one of them can get around: the walk then meets the
/// bundle it is writing, and refuses it rather than copying a partial archive
/// into itself.
#[cfg(unix)]
#[test]
fn bundle_rejects_output_reached_through_symlink() {
    let ctx = TestContext::new();
    let project_dir = plugin_project_with_files_entry(&ctx, "assets");

    create_dir_all(&project_dir.join("assets")).expect("failed to create dir");
    create_dir_all(&project_dir.join("shared")).expect("failed to create dir");
    write_string(&project_dir.join("shared/s.txt"), "s").expect("failed to write file");
    std::os::unix::fs::symlink("../shared", project_dir.join("assets/shared"))
        .expect("failed to create symlink");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "shared/bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(
            contains("assets/shared/bundle.tar.gz")
                .and(contains("own output file"))
                .and(contains("still being written")),
        );
}

/// The same when the output path is itself a dangling symlink into such a
/// directory: where the bundle is really written is known only once it is
/// created, and that is what the walk is told to refuse.
#[cfg(unix)]
#[test]
fn bundle_rejects_output_that_is_a_link_into_a_copied_directory() {
    let ctx = TestContext::new();
    let project_dir = plugin_project_with_files_entry(&ctx, "assets");

    create_dir_all(&project_dir.join("assets")).expect("failed to create dir");
    create_dir_all(&project_dir.join("shared")).expect("failed to create dir");
    std::os::unix::fs::symlink("../shared", project_dir.join("assets/shared"))
        .expect("failed to create symlink");
    std::os::unix::fs::symlink("shared/actual.tar.gz", project_dir.join("bundle.tar.gz"))
        .expect("failed to create symlink");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(contains("assets/shared/actual.tar.gz").and(contains("own output file")));
}

/// A `files:` entry that is itself a link to the output is refused like one
/// met on the walk, rather than read into the bundle half-written.
#[cfg(unix)]
#[test]
fn bundle_rejects_a_files_entry_that_links_to_the_output() {
    let ctx = TestContext::new();
    let project_dir = plugin_project_with_files_entry(&ctx, "config.txt");

    std::os::unix::fs::symlink("bundle.tar.gz", project_dir.join("config.txt"))
        .expect("failed to create symlink");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(contains("config.txt").and(contains("own output file")));
}

/// Nor is a `files:` entry that is not a regular file read: a named pipe
/// nobody writes to would hold the bundle up forever.
#[cfg(unix)]
#[test]
fn bundle_rejects_a_files_entry_that_is_not_a_regular_file() {
    let ctx = TestContext::new();
    let project_dir = plugin_project_with_files_entry(&ctx, "config.txt");

    let made = std::process::Command::new("mkfifo")
        .arg(project_dir.join("config.txt"))
        .status()
        .expect("mkfifo");
    assert!(made.success(), "mkfifo");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .timeout(std::time::Duration::from_secs(60))
        .assert()
        .failure()
        .stderr(contains("config.txt").and(contains("neither a file nor a directory")));
}

/// Each directory link is resolved from where the last one led, not from the
/// start again, so a chain of them longer than the host follows in one path
/// (40 on Linux) is still copied.
#[cfg(unix)]
#[test]
fn bundle_follows_a_long_chain_of_directory_links() {
    let ctx = TestContext::new();
    let project_dir = plugin_project_with_files_entry(&ctx, "data");

    const LINKS: usize = 45;
    create_dir_all(&project_dir.join("data")).expect("failed to create dir");
    for i in 0..=LINKS {
        create_dir_all(&project_dir.join(format!("chain/d{i}"))).expect("failed to create dir");
    }
    std::os::unix::fs::symlink("../chain/d0", project_dir.join("data/next"))
        .expect("failed to create symlink");
    for i in 0..LINKS {
        std::os::unix::fs::symlink(
            format!("../d{}", i + 1),
            project_dir.join(format!("chain/d{i}/next")),
        )
        .expect("failed to create symlink");
    }
    write_string(
        &project_dir.join(format!("chain/d{LINKS}/leaf.txt")),
        "leaf",
    )
    .expect("failed to write file");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    let leaf = format!(
        "plugins/my-canister/0/files/data/{}leaf.txt",
        "next/".repeat(LINKS + 1)
    );
    let entries = archive_entries(&bundle_path);
    assert!(
        entries
            .iter()
            .any(|(path, _, data)| *path == leaf && data == b"leaf"),
        "{leaf} missing"
    );
}

/// A file whose name is not UTF-8 cannot be named in the archive. The bundle
/// says so rather than leaving the file out, as the glob machinery elsewhere
/// does when it lists a directory.
#[cfg(target_os = "linux")]
#[test]
fn bundle_rejects_a_name_that_is_not_utf8() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let ctx = TestContext::new();
    let project_dir = plugin_project_with_files_entry(&ctx, "data");

    create_dir_all(&project_dir.join("data")).expect("failed to create dir");
    let stray = project_dir
        .join("data")
        .into_std_path_buf()
        .join(OsStr::from_bytes(b"caf\xe9.txt"));
    fs::write(&stray, b"x").expect("failed to write file");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(contains("not UTF-8").and(contains("data")));
}

/// A `files:` entry that is itself a symlink to a file outside the project is
/// refused like any other source outside the project, where the lexical check
/// before the build would have let it through and the read followed it.
#[cfg(unix)]
#[test]
fn bundle_rejects_symlinked_plugin_file_outside_the_project() {
    let ctx = TestContext::new();
    let project_dir = plugin_project_with_files_entry(&ctx, "config.txt");

    let outside = ctx.home_path().join("outside-secret.txt");
    write_string(&outside, "secret").expect("failed to write outside file");
    std::os::unix::fs::symlink(&outside, project_dir.join("config.txt"))
        .expect("failed to create symlink");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(contains("my-canister").and(contains("outside the project directory")));
}

/// The environment reaching build steps as `ICP_CLI_ENVIRONMENT` defaults to `ic`
/// for a bundle, rather than the `local` the rest of the CLI defaults to.
#[test]
fn bundle_builds_for_ic_by_default() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");
    let recorded = project_dir.join("environment.txt");

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  commands:
                    - echo "$ICP_CLI_ENVIRONMENT" > '{recorded}'
                    - cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"

        environments:
          - name: staging
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    assert_eq!(
        read_to_string(&recorded).expect("failed to read recorded environment"),
        "ic\n"
    );

    // An explicit --environment overrides the default.
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "project",
            "bundle",
            "--output",
            bundle_path.as_str(),
            "--environment",
            "staging",
        ])
        .assert()
        .success();

    assert_eq!(
        read_to_string(&recorded).expect("failed to read recorded environment"),
        "staging\n"
    );
}

/// A plugin's synced directory is often an output of the canister's own build
/// step (e.g. a frontend `dist` produced by `npm run build`), so it does not
/// exist when bundling validates the sync sources, before the build. Validation
/// must resolve sync paths lexically (no canonicalization) so a not-yet-built
/// directory is accepted; the build then creates it before it is archived.
#[test]
fn bundle_accepts_synced_dir_created_by_build_step() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    write(&project_dir.join("plugin.wasm"), b"\x00asm\x01\x00\x00\x00")
        .expect("failed to write plugin wasm");

    // `generated-assets` is created by the build step; it does not exist on disk
    // before `icp project bundle` runs.
    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  commands:
                    - mkdir -p generated-assets
                    - printf hello > generated-assets/index.html
                    - cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
            sync:
              steps:
                - type: plugin
                  path: plugin.wasm
                  dirs:
                    - generated-assets
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    // The build-produced directory is archived under the plugin's `dirs/` area.
    let bundle_bytes = fs::read(bundle_path.as_std_path()).expect("failed to read bundle");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    let mut archive = Archive::new(gz);
    let mut found_asset = false;
    for entry in archive.entries().expect("failed to read archive entries") {
        let entry = entry.expect("failed to read archive entry");
        let path = entry
            .path()
            .expect("failed to get entry path")
            .to_string_lossy()
            .into_owned();
        if path == "plugins/my-canister/0/dirs/generated-assets/index.html" {
            found_asset = true;
        }
    }
    assert!(
        found_asset,
        "build-produced synced dir was not archived in the bundle"
    );
}

/// Bundle a canister with two plugin sync steps and verify the archive layout: each plugin
/// wasm at `plugins/{sha256}.wasm`, preopened dirs at `plugins/{canister}/{idx}/dirs/`,
/// input files at `plugins/{canister}/{idx}/files/`. Also verify the rewritten manifest
/// references those paths and includes a sha256 matching the bundled plugin bytes.
#[test]
fn bundle_packages_plugin_sync_steps() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    // Plugin bundling reads bytes and packages them — the wasm content does not need to be
    // executable here, so any non-empty byte sequence works.
    let plugin_a_bytes: &[u8] = b"\x00asm\x01\x00\x00\x00plugin-a";
    let plugin_b_bytes: &[u8] = b"\x00asm\x01\x00\x00\x00plugin-b";
    write(&project_dir.join("plugin-a.wasm"), plugin_a_bytes).expect("failed to write plugin-a");
    write(&project_dir.join("plugin-b.wasm"), plugin_b_bytes).expect("failed to write plugin-b");

    let dir_a = project_dir.join("data-a");
    create_dir_all(&dir_a).expect("failed to create data-a");
    write_string(&dir_a.join("a.txt"), "alpha").expect("failed to write a.txt");

    let dir_b = project_dir.join("data-b");
    create_dir_all(&dir_b).expect("failed to create data-b");
    write_string(&dir_b.join("b.txt"), "bravo").expect("failed to write b.txt");

    write_string(&project_dir.join("config.toml"), "key=value").expect("failed to write config");

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
            sync:
              steps:
                - type: plugin
                  path: plugin-a.wasm
                  dirs:
                    - data-a
                - type: plugin
                  path: plugin-b.wasm
                  dirs:
                    - data-b
                  files:
                    - config.toml
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    let plugin_a_sha = hex::encode(Sha256::digest(plugin_a_bytes));
    let plugin_b_sha = hex::encode(Sha256::digest(plugin_b_bytes));
    let plugin_a_path = format!("plugins/{plugin_a_sha}.wasm");
    let plugin_b_path = format!("plugins/{plugin_b_sha}.wasm");

    let bundle_bytes = fs::read(bundle_path.as_std_path()).expect("failed to read bundle");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    let mut archive = Archive::new(gz);

    let mut found_plugin_a: Option<Vec<u8>> = None;
    let mut found_plugin_b: Option<Vec<u8>> = None;
    let mut found_a_dir = false;
    let mut found_b_dir = false;
    let mut found_config = false;
    let mut manifest_yaml = String::new();

    for entry in archive.entries().expect("failed to read archive entries") {
        let mut entry = entry.expect("failed to read archive entry");
        let path = entry
            .path()
            .expect("failed to get entry path")
            .to_string_lossy()
            .into_owned();

        match path.as_str() {
            "icp.yaml" => {
                entry
                    .read_to_string(&mut manifest_yaml)
                    .expect("failed to read icp.yaml");
            }
            p if p == plugin_a_path => {
                let mut buf = Vec::new();
                entry
                    .read_to_end(&mut buf)
                    .expect("failed to read plugin-a wasm");
                found_plugin_a = Some(buf);
            }
            p if p == plugin_b_path => {
                let mut buf = Vec::new();
                entry
                    .read_to_end(&mut buf)
                    .expect("failed to read plugin-b wasm");
                found_plugin_b = Some(buf);
            }
            "plugins/my-canister/0/dirs/data-a/a.txt" => found_a_dir = true,
            "plugins/my-canister/1/dirs/data-b/b.txt" => found_b_dir = true,
            "plugins/my-canister/1/files/config.toml" => found_config = true,
            _ => {}
        }
    }

    assert_eq!(
        found_plugin_a.as_deref(),
        Some(plugin_a_bytes),
        "plugin-a wasm bytes in archive don't match source"
    );
    assert_eq!(
        found_plugin_b.as_deref(),
        Some(plugin_b_bytes),
        "plugin-b wasm bytes in archive don't match source"
    );
    assert!(
        found_a_dir,
        "plugin-a preopened dir not at plugins/my-canister/0/dirs/data-a/"
    );
    assert!(
        found_b_dir,
        "plugin-b preopened dir not at plugins/my-canister/1/dirs/data-b/"
    );
    assert!(
        found_config,
        "plugin-b input file not at plugins/my-canister/1/files/config.toml"
    );

    let parsed: serde_yaml::Value =
        serde_yaml::from_str(&manifest_yaml).expect("manifest yaml is invalid");
    let steps = &parsed["canisters"][0]["sync"]["steps"];

    assert_eq!(steps[0]["path"].as_str(), Some(plugin_a_path.as_str()));
    assert_eq!(steps[0]["sha256"].as_str(), Some(plugin_a_sha.as_str()));
    assert_eq!(
        steps[0]["dirs"][0].as_str(),
        Some("plugins/my-canister/0/dirs/data-a")
    );

    assert_eq!(steps[1]["path"].as_str(), Some(plugin_b_path.as_str()));
    assert_eq!(steps[1]["sha256"].as_str(), Some(plugin_b_sha.as_str()));
    assert_eq!(
        steps[1]["dirs"][0].as_str(),
        Some("plugins/my-canister/1/dirs/data-b")
    );
    assert_eq!(
        steps[1]["files"][0].as_str(),
        Some("plugins/my-canister/1/files/config.toml")
    );
}

/// `icp_customize.yaml` next to the project manifest must be packaged at the archive root
/// verbatim, so the bundled project can be deployed with its customize prompts intact.
#[test]
fn bundle_includes_customize_file() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
    "#};
    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let customize_yaml = indoc::indoc! {r#"
        variables:
          - name: greeting_target
            description: "Greeting target"
            type: "text"
            targets:
              - canister: my-canister
                field_path: ".name"
    "#};
    write_string(&project_dir.join("icp_customize.yaml"), customize_yaml)
        .expect("failed to write customize manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    let bundle_bytes = fs::read(bundle_path.as_std_path()).expect("failed to read bundle");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    let mut archive = Archive::new(gz);

    let mut found: Option<String> = None;
    for entry in archive.entries().expect("failed to read archive entries") {
        let mut entry = entry.expect("failed to read archive entry");
        let path = entry
            .path()
            .expect("entry path")
            .to_string_lossy()
            .into_owned();
        if path == "icp_customize.yaml" {
            let mut s = String::new();
            entry.read_to_string(&mut s).expect("read customize entry");
            found = Some(s);
        }
    }
    let bundled = found.expect("icp_customize.yaml not found in bundle");
    assert_eq!(bundled, customize_yaml);
}

/// A workspace fixture for the customize tests: a root project with a `frontend`
/// canister and a `services/open-crm` dependency declaring `backend`, so the
/// dependency's canister is store-keyed `services/open-crm:backend`.
fn customize_workspace(ctx: &TestContext) -> PathBuf {
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    let build_step = formatdoc! {r#"
        build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
    "#};

    let dep_dir = project_dir.join("services/open-crm");
    create_dir_all(&dep_dir).expect("failed to create dependency dir");
    write_string(
        &dep_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: backend
                {build_step}
        "#},
    )
    .expect("failed to write dependency manifest");

    write_string(
        &project_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: frontend
                {build_step}
            dependencies:
              - name: open-crm
                path: ./services/open-crm
                canisters: [backend]
        "#},
    )
    .expect("failed to write project manifest");

    project_dir
}

/// A workspace declares its customizations once, at its root, and reaches a
/// member's canister through the member's workspace-relative path. The file is
/// bundled at the archive root only — the member lands at that same relative
/// path in the archive, so the prefixed reference resolves after extraction.
#[test]
fn bundle_customize_file_addresses_member_canisters() {
    let ctx = TestContext::new();
    let project_dir = customize_workspace(&ctx);

    // The third variable's target names both canisters, so it is asked once and
    // both receive the answer — a list has to survive the round trip into the
    // bundle just as a single reference does. The fourth is written into two
    // places of different kinds, one of them a member's canister: a variable
    // spanning the workspace has to survive it too.
    let customize_yaml = indoc::indoc! {r#"
        variables:
          - name: site_title
            description: "Site title"
            type: "text"
            targets:
              - canister: frontend
                field_path: ".title"
          - name: storage_quota
            description: "Storage quota"
            type: "nat64"
            targets:
              - canister: services/open-crm:backend
                field_path: ".quota"
          - name: admin
            description: "Administrator"
            type: "principal"
            targets:
              - canister: [frontend, "services/open-crm:backend"]
                field_path: ".admin"
          - name: api_endpoint
            description: "Upstream API base URL"
            targets:
              - canister: services/open-crm:backend
                field_path: ".endpoint"
              - canister: frontend
                env: API_ENDPOINT
    "#};
    write_string(&project_dir.join("icp_customize.yaml"), customize_yaml)
        .expect("failed to write customize manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    let bundle_bytes = fs::read(bundle_path.as_std_path()).expect("failed to read bundle");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    let mut archive = Archive::new(gz);

    let mut entries: Vec<String> = Vec::new();
    let mut root_customize: Option<String> = None;
    for entry in archive.entries().expect("failed to read archive entries") {
        let mut entry = entry.expect("failed to read archive entry");
        let path = entry
            .path()
            .expect("entry path")
            .to_string_lossy()
            .into_owned();
        if path == "icp_customize.yaml" {
            let mut s = String::new();
            entry.read_to_string(&mut s).expect("read customize entry");
            root_customize = Some(s);
        }
        entries.push(path);
    }

    assert_eq!(
        root_customize.expect("icp_customize.yaml not found in bundle"),
        customize_yaml
    );
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.ends_with("icp_customize.yaml"))
            .count(),
        1,
        "customizations must appear once, at the archive root: {entries:?}"
    );
    // The prefix in `services/open-crm:backend` is the member's archive
    // directory, so the reference still names a canister of the extracted bundle.
    assert!(
        entries.iter().any(|e| e == "services/open-crm/icp.yaml"),
        "member manifest missing from bundle: {entries:?}"
    );
}

/// A project path that names no member is a typo, not a canister left out of the
/// deploy — reject it while bundling rather than letting it reach whoever
/// deploys the bundle. Every entry of a list is checked, not just the first.
#[test]
fn bundle_rejects_unknown_customize_canister() {
    let ctx = TestContext::new();
    let project_dir = customize_workspace(&ctx);

    write_string(
        &project_dir.join("icp_customize.yaml"),
        indoc::indoc! {r#"
            variables:
              - name: admin
                description: "Administrator"
                type: "principal"
                targets:
                  - canister: [frontend, "services/open_crm:backend"]
                    field_path: ".admin"
        "#},
    )
    .expect("failed to write customize manifest");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(
            contains("services/open_crm:backend")
                .and(contains("not part of this workspace"))
                .and(contains("services/open-crm:backend")),
        );
}

/// A target writes a field of the init args or an environment variable, and
/// naming both leaves it ambiguous which the answer is for. Rejecting it while
/// bundling keeps the ambiguity from reaching whoever deploys the bundle, and the
/// message has to say which two keys are in conflict.
#[test]
fn bundle_rejects_customize_target_with_two_destinations() {
    let ctx = TestContext::new();
    let project_dir = customize_workspace(&ctx);

    write_string(
        &project_dir.join("icp_customize.yaml"),
        indoc::indoc! {r#"
            variables:
              - name: api_endpoint
                description: "Upstream API base URL"
                targets:
                  - canister: frontend
                    field_path: ".endpoint"
                    env: API_ENDPOINT
        "#},
    )
    .expect("failed to write customize manifest");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(contains("not both").and(contains("`env`")));
}

/// A bundle is answered by whoever extracts it, who has no file to fix, so what
/// the file gets wrong has to be caught while its author is still the one being
/// told. A field path that does not parse is rejected as the file is read, so
/// the message says where in the file it sits.
#[test]
fn bundle_rejects_customize_field_path_that_does_not_parse() {
    let ctx = TestContext::new();
    let project_dir = customize_workspace(&ctx);

    write_string(
        &project_dir.join("icp_customize.yaml"),
        indoc::indoc! {r#"
            variables:
              - name: admin
                description: "Administrator"
                type: "principal"
                targets:
                  - canister: frontend
                    field_path: ".admin."
        "#},
    )
    .expect("failed to write customize manifest");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(contains("no field name after it").and(contains("icp_customize.yaml")));
}

/// The same for a `type` that is not a Candid type: nobody could be asked for a
/// value of it, and nothing before the prompt would otherwise notice.
#[test]
fn bundle_rejects_customize_type_that_is_not_candid() {
    let ctx = TestContext::new();
    let project_dir = customize_workspace(&ctx);

    write_string(
        &project_dir.join("icp_customize.yaml"),
        indoc::indoc! {r#"
            variables:
              - name: admin
                description: "Administrator"
                type: "prinicpal"
                targets:
                  - canister: frontend
                    field_path: ".admin"
        "#},
    )
    .expect("failed to write customize manifest");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(contains("invalid `type`").and(contains("\"admin\"")));
}

/// An environment variable's value is text, so a variable written into one has
/// to have a spelling as text. A record does not, and the bundle is where that
/// is caught rather than after the question has been asked.
#[test]
fn bundle_rejects_customize_composite_type_written_to_an_env_var() {
    let ctx = TestContext::new();
    let project_dir = customize_workspace(&ctx);

    write_string(
        &project_dir.join("icp_customize.yaml"),
        indoc::indoc! {r#"
            variables:
              - name: limits
                description: "Rate limits"
                type: "record { soft : nat; hard : nat }"
                targets:
                  - canister: frontend
                    env: LIMITS
        "#},
    )
    .expect("failed to write customize manifest");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(contains("no spelling as text").and(contains("\"limits\"")));
}

/// A member's own customizations file is what that project uses when deployed on
/// its own, so vendoring it is not an error — but the workspace reads only the
/// root's file, and the member's variables would otherwise vanish silently.
#[test]
fn bundle_warns_about_member_customize_file() {
    let ctx = TestContext::new();
    let project_dir = customize_workspace(&ctx);

    write_string(
        &project_dir.join("services/open-crm/icp_customize.yaml"),
        indoc::indoc! {r#"
            variables:
              - name: admin
                description: "Administrator"
                type: "principal"
                targets:
                  - canister: backend
                    field_path: ".admin"
        "#},
    )
    .expect("failed to write member customize manifest");

    // Deliberately no file at the root: that is the case where the member's
    // variables would otherwise vanish without a trace.
    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success()
        .stderr(contains("services/open-crm").and(contains("icp_customize.yaml")));

    let bundle_bytes = fs::read(bundle_path.as_std_path()).expect("failed to read bundle");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    let mut archive = Archive::new(gz);
    let entries: Vec<String> = archive
        .entries()
        .expect("failed to read archive entries")
        .map(|entry| {
            entry
                .expect("failed to read archive entry")
                .path()
                .expect("entry path")
                .to_string_lossy()
                .into_owned()
        })
        .collect();

    assert!(
        !entries
            .iter()
            .any(|e| e == "services/open-crm/icp_customize.yaml"),
        "the member's file must not be bundled: {entries:?}"
    );
}

/// Plugin wasms are stored once per distinct content in the whole bundle, at
/// `plugins/<sha256>.wasm` in the archive root, however many steps name them: the
/// same bytes reached from two different source files, used by two canisters,
/// twice in one canister, and by a dependency, are one entry; a different plugin
/// is another. Every step's `path:` and `sha256:` must still resolve to the right
/// bytes from its own instance's directory, a dependency's through `../../`.
#[test]
fn bundle_stores_each_plugin_wasm_once() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    // Plugin bundling reads bytes and packages them — the wasm content does not need to be
    // executable here, so any non-empty byte sequence works.
    let shared_bytes: &[u8] = b"\x00asm\x01\x00\x00\x00shared-plugin";
    let other_bytes: &[u8] = b"\x00asm\x01\x00\x00\x00other-plugin";
    // Two source files with the same bytes: dedup is by content, not source path.
    write(&project_dir.join("shared.wasm"), shared_bytes).expect("failed to write shared");
    write(&project_dir.join("shared-copy.wasm"), shared_bytes).expect("failed to write copy");
    write(&project_dir.join("other.wasm"), other_bytes).expect("failed to write other");

    let dep_dir = project_dir.join("vendor/lib");
    create_dir_all(&dep_dir).expect("failed to create dependency dir");
    write(&dep_dir.join("plugin.wasm"), shared_bytes).expect("failed to write dep plugin");

    let build_step = formatdoc! {r#"
        build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
    "#};

    write_string(
        &dep_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: lib
                {build_step}
                sync:
                  steps:
                    - type: plugin
                      path: plugin.wasm
        "#},
    )
    .expect("failed to write dependency manifest");

    write_string(
        &project_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: one
                {build_step}
                sync:
                  steps:
                    - type: plugin
                      path: shared.wasm
              - name: two
                {build_step}
                sync:
                  steps:
                    - type: plugin
                      path: shared-copy.wasm
                    - type: plugin
                      path: other.wasm
                    - type: plugin
                      path: shared.wasm
            dependencies:
              - name: lib
                path: ./vendor/lib
                canisters: [lib]
        "#},
    )
    .expect("failed to write project manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    let entries = archive_entries(&bundle_path);
    let shared_sha = hex::encode(Sha256::digest(shared_bytes));
    let other_sha = hex::encode(Sha256::digest(other_bytes));

    // Exactly two plugin wasms in the whole archive, each named by its content hash.
    let mut stored: Vec<(&str, &[u8])> = entries
        .iter()
        .filter(|(p, _, _)| p.ends_with(".wasm") && !p.contains("canisters/"))
        .map(|(p, _, b)| (p.as_str(), b.as_slice()))
        .collect();
    stored.sort();
    let mut expected = [
        (format!("plugins/{shared_sha}.wasm"), shared_bytes),
        (format!("plugins/{other_sha}.wasm"), other_bytes),
    ];
    expected.sort();
    assert_eq!(
        stored,
        expected
            .iter()
            .map(|(p, b)| (p.as_str(), *b))
            .collect::<Vec<_>>(),
        "plugin wasms should be stored once each at the archive root"
    );
    for (path, _, bytes) in &entries {
        if let Some(name) = path
            .strip_prefix("plugins/")
            .and_then(|n| n.strip_suffix(".wasm"))
        {
            assert_eq!(name, hex::encode(Sha256::digest(bytes)), "{path}");
        }
    }

    // Every step's `path:`, joined onto its instance's directory, names the store
    // entry holding the bytes its `sha256:` declares.
    let manifest = |path: &str| -> serde_yaml::Value {
        let (_, _, bytes) = entries
            .iter()
            .find(|(p, _, _)| p == path)
            .unwrap_or_else(|| panic!("{path} not found in bundle"));
        serde_yaml::from_slice(bytes).expect("manifest yaml is invalid")
    };
    let check = |instance: &str, canister: usize, step: usize, want: &[u8], want_path: &str| {
        let parsed = manifest(&archive_join(instance, "icp.yaml"));
        let step = &parsed["canisters"][canister]["sync"]["steps"][step];
        let path = step["path"].as_str().expect("plugin step has no path");
        assert_eq!(path, want_path, "{instance} canister {canister}");
        let sha = step["sha256"].as_str().expect("plugin step has no sha256");
        assert_eq!(sha, hex::encode(Sha256::digest(want)));
        let resolved = resolve_archive_path(instance, path);
        let (_, _, bytes) = entries
            .iter()
            .find(|(p, _, _)| *p == resolved)
            .unwrap_or_else(|| panic!("{resolved} (from {instance}: {path}) not in bundle"));
        assert_eq!(bytes.as_slice(), want, "{resolved}");
    };
    let shared_root = format!("plugins/{shared_sha}.wasm");
    let other_root = format!("plugins/{other_sha}.wasm");
    let shared_dep = format!("../../plugins/{shared_sha}.wasm");
    check("", 0, 0, shared_bytes, &shared_root);
    check("", 1, 0, shared_bytes, &shared_root);
    check("", 1, 1, other_bytes, &other_root);
    check("", 1, 2, shared_bytes, &shared_root);
    check("vendor/lib", 0, 0, shared_bytes, &shared_dep);
}

/// Canister wasms are stored once per distinct content in the whole bundle, at
/// `canisters/<sha256>.wasm` in the archive root: the same module built by two
/// canisters from two different source files, and by a dependency's canister,
/// is one entry; a different module is another. Every canister's pre-built
/// `path:` and `sha256:` must resolve to the right bytes from its own
/// instance's directory, a dependency's through `../../`.
#[test]
fn bundle_stores_each_canister_wasm_once() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");

    // The build steps copy these bytes as they are, and bundling only reads and
    // packages the result, so they need not be a module that installs.
    let shared_bytes: &[u8] = b"\x00asm\x01\x00\x00\x00shared-canister";
    let other_bytes: &[u8] = b"\x00asm\x01\x00\x00\x00other-canister";
    // Two source files with the same bytes: dedup is by content, not source path.
    write(&project_dir.join("shared.wasm"), shared_bytes).expect("failed to write shared");
    write(&project_dir.join("shared-copy.wasm"), shared_bytes).expect("failed to write copy");
    write(&project_dir.join("other.wasm"), other_bytes).expect("failed to write other");

    let dep_dir = project_dir.join("vendor/lib");
    create_dir_all(&dep_dir).expect("failed to create dependency dir");
    write(&dep_dir.join("lib.wasm"), shared_bytes).expect("failed to write dep wasm");

    let build = |file: &str| {
        formatdoc! {r#"
            build:
                  steps:
                    - type: script
                      command: cp {file} "$ICP_WASM_OUTPUT_PATH"
        "#}
    };

    write_string(
        &dep_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: lib
                {}
        "#, build("lib.wasm")},
    )
    .expect("failed to write dependency manifest");

    write_string(
        &project_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: one
                {}
              - name: two
                {}
              - name: three
                {}
            dependencies:
              - name: lib
                path: ./vendor/lib
                canisters: [lib]
        "#, build("shared.wasm"), build("shared-copy.wasm"), build("other.wasm")},
    )
    .expect("failed to write project manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    let entries = archive_entries(&bundle_path);
    let shared_sha = hex::encode(Sha256::digest(shared_bytes));
    let other_sha = hex::encode(Sha256::digest(other_bytes));

    // Exactly two canister wasms in the whole archive, each named by its content hash.
    let mut stored: Vec<(&str, &[u8])> = entries
        .iter()
        .filter(|(p, _, _)| p.ends_with(".wasm"))
        .map(|(p, _, b)| (p.as_str(), b.as_slice()))
        .collect();
    stored.sort();
    let mut expected = [
        (format!("canisters/{shared_sha}.wasm"), shared_bytes),
        (format!("canisters/{other_sha}.wasm"), other_bytes),
    ];
    expected.sort();
    assert_eq!(
        stored,
        expected
            .iter()
            .map(|(p, b)| (p.as_str(), *b))
            .collect::<Vec<_>>(),
        "canister wasms should be stored once each at the archive root"
    );

    // Every canister's pre-built `path:`, joined onto its instance's directory,
    // names the store entry holding the bytes its `sha256:` declares.
    let check = |instance: &str, canister: usize, want: &[u8], want_path: &str| {
        let manifest_path = archive_join(instance, "icp.yaml");
        let (_, _, yaml) = entries
            .iter()
            .find(|(p, _, _)| *p == manifest_path)
            .unwrap_or_else(|| panic!("{manifest_path} not found in bundle"));
        let parsed: serde_yaml::Value =
            serde_yaml::from_slice(yaml).expect("manifest yaml is invalid");
        let step = &parsed["canisters"][canister]["build"]["steps"][0];
        assert_eq!(step["type"].as_str(), Some("pre-built"));
        let path = step["path"].as_str().expect("pre-built step has no path");
        assert_eq!(path, want_path, "{instance} canister {canister}");
        let sha = step["sha256"]
            .as_str()
            .expect("pre-built step has no sha256");
        assert_eq!(sha, hex::encode(Sha256::digest(want)));
        let resolved = resolve_archive_path(instance, path);
        let (_, _, bytes) = entries
            .iter()
            .find(|(p, _, _)| *p == resolved)
            .unwrap_or_else(|| panic!("{resolved} (from {instance}: {path}) not in bundle"));
        assert_eq!(bytes.as_slice(), want, "{resolved}");
    };
    let shared_root = format!("canisters/{shared_sha}.wasm");
    let other_root = format!("canisters/{other_sha}.wasm");
    check("", 0, shared_bytes, &shared_root);
    check("", 1, shared_bytes, &shared_root);
    check("", 2, other_bytes, &other_root);
    check(
        "vendor/lib",
        0,
        shared_bytes,
        &format!("../../{shared_root}"),
    );
}

/// `path`, as an instance at `instance` names it, as a path from the archive
/// root. Panics if it rises above the root, which no reader would follow.
fn resolve_archive_path(instance: &str, path: &str) -> String {
    let mut parts: Vec<&str> = instance.split('/').filter(|s| !s.is_empty()).collect();
    for part in path.split('/') {
        match part {
            ".." => {
                assert!(parts.pop().is_some(), "{path} rises above the archive root");
            }
            "." | "" => {}
            p => parts.push(p),
        }
    }
    parts.join("/")
}

fn archive_join(prefix: &str, relative: &str) -> String {
    match prefix.is_empty() {
        true => relative.to_owned(),
        false => format!("{prefix}/{relative}"),
    }
}

/// A plugin's declared call targets must survive bundling — dropping them would turn a
/// working project into a bundle whose cross-canister calls are all rejected. Names of
/// the writing instance's own canisters come back out as local names; principals and
/// names that already resolved against the workspace are left alone.
#[test]
fn bundle_preserves_plugin_call_targets() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    let build_step = formatdoc! {r#"
        build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
    "#};

    // Bundling only repackages the plugin wasm bytes, so any non-empty content works.
    write(&project_dir.join("plugin.wasm"), b"\x00asm\x01\x00\x00\x00")
        .expect("failed to write plugin wasm");

    let dep_dir = project_dir.join("vendor/openemail");
    create_dir_all(&dep_dir).expect("failed to create dependency dir");
    write(&dep_dir.join("plugin.wasm"), b"\x00asm\x01\x00\x00\x00")
        .expect("failed to write dependency plugin wasm");

    // The dependency's plugin names its own sibling, both bare and by store key.
    write_string(
        &dep_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: backend
                {build_step}
                sync:
                  steps:
                    - type: plugin
                      path: plugin.wasm
                      canisters:
                        - helper
                        - vendor/openemail:helper
              - name: helper
                {build_step}
        "#},
    )
    .expect("failed to write dependency manifest");

    // The root's plugin names a root sibling and a dependency canister by store key.
    write_string(
        &project_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: frontend
                {build_step}
                sync:
                  steps:
                    - type: plugin
                      path: plugin.wasm
                      canisters:
                        - api
                        - vendor/openemail:backend
              - name: api
                {build_step}

            dependencies:
              - name: openemail
                path: ./vendor/openemail
                canisters: [backend]
        "#},
    )
    .expect("failed to write project manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    let bundle_bytes = fs::read(bundle_path.as_std_path()).expect("failed to read bundle");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    let mut archive = Archive::new(gz);

    let mut manifests: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for entry in archive.entries().expect("failed to read archive entries") {
        let mut entry = entry.expect("failed to read archive entry");
        let path = entry
            .path()
            .expect("failed to get entry path")
            .to_string_lossy()
            .into_owned();
        if path.ends_with("icp.yaml") {
            let mut yaml = String::new();
            entry
                .read_to_string(&mut yaml)
                .expect("failed to read manifest");
            manifests.insert(path, yaml);
        }
    }

    let plugin_targets = |yaml: &str, canister: &str| -> Vec<String> {
        let parsed: serde_yaml::Value =
            serde_yaml::from_str(yaml).expect("manifest yaml is invalid");
        let canisters = parsed["canisters"]
            .as_sequence()
            .expect("manifest has no canisters");
        let entry = canisters
            .iter()
            .find(|c| c["name"].as_str() == Some(canister))
            .unwrap_or_else(|| panic!("{canister} not found in bundled manifest: {yaml}"));
        entry["sync"]["steps"][0]["canisters"]
            .as_sequence()
            .unwrap_or_else(|| panic!("{canister} plugin step lost its canisters: {yaml}"))
            .iter()
            .map(|t| t.as_str().expect("call target is not a string").to_owned())
            .collect()
    };

    assert_eq!(
        plugin_targets(&manifests["icp.yaml"], "frontend"),
        ["api", "vendor/openemail:backend"],
    );
    // Both spellings of the dependency's own sibling come out as its local name.
    assert_eq!(
        plugin_targets(&manifests["vendor/openemail/icp.yaml"], "backend"),
        ["helper", "helper"],
    );
}

/// The map form of `files:` must survive bundling: the paths are rewritten to their archive
/// locations, but each stays under the key it was declared with, so a plugin sees the same
/// keys whether it runs from the project or from the bundle. Directories and files share
/// the one setting, and bundling tells them apart the way the plugin host does — by what is
/// on disk — copying a tree for the one and a single file for the other.
#[test]
fn bundle_preserves_plugin_path_keys() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    let plugin_bytes: &[u8] = b"\x00asm\x01\x00\x00\x00plugin";
    write(&project_dir.join("plugin.wasm"), plugin_bytes).expect("failed to write plugin");

    for (dir, file) in [("seed", "s.txt"), ("m2025", "a.txt"), ("m2026", "b.txt")] {
        let path = project_dir.join(dir);
        create_dir_all(&path).expect("failed to create dir");
        write_string(&path.join(file), "data").expect("failed to write file");
    }
    write_string(&project_dir.join("config.toml"), "key=value").expect("failed to write config");

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
            sync:
              steps:
                - type: plugin
                  path: plugin.wasm
                  files:
                    seed: seed
                    migrations:
                      - m2025
                      - m2026
                    main: config.toml
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    let bundle_bytes = fs::read(bundle_path.as_std_path()).expect("failed to read bundle");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    let mut archive = Archive::new(gz);

    let mut archived: Vec<String> = Vec::new();
    let mut manifest_yaml = String::new();
    for entry in archive.entries().expect("failed to read archive entries") {
        let mut entry = entry.expect("failed to read archive entry");
        let path = entry
            .path()
            .expect("failed to get entry path")
            .to_string_lossy()
            .into_owned();
        if path == "icp.yaml" {
            entry
                .read_to_string(&mut manifest_yaml)
                .expect("failed to read icp.yaml");
        }
        archived.push(path);
    }

    for expected in [
        "plugins/my-canister/0/files/seed/s.txt",
        "plugins/my-canister/0/files/m2025/a.txt",
        "plugins/my-canister/0/files/m2026/b.txt",
        "plugins/my-canister/0/files/config.toml",
    ] {
        assert!(
            archived.iter().any(|path| path == expected),
            "{expected} not found in bundle; archive holds {archived:?}"
        );
    }

    let parsed: serde_yaml::Value =
        serde_yaml::from_str(&manifest_yaml).expect("manifest yaml is invalid");
    let step = &parsed["canisters"][0]["sync"]["steps"][0];
    assert_eq!(
        step["files"]["seed"].as_str(),
        Some("plugins/my-canister/0/files/seed")
    );
    assert_eq!(
        step["files"]["migrations"][0].as_str(),
        Some("plugins/my-canister/0/files/m2025")
    );
    assert_eq!(
        step["files"]["migrations"][1].as_str(),
        Some("plugins/my-canister/0/files/m2026")
    );
    assert_eq!(
        step["files"]["main"].as_str(),
        Some("plugins/my-canister/0/files/config.toml")
    );
}

/// `files:` is configuration as well as a sandbox grant, so the same path may be named under
/// several keys, and one key's directory may sit inside another's. The bundled manifest keeps
/// every entry as declared; the archive holds one copy of each tree, since two copies of one
/// directory (or a copy of a directory already inside another) cannot be written to the
/// archive at all.
#[test]
fn bundle_archives_aliased_plugin_paths_once() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    let plugin_bytes: &[u8] = b"\x00asm\x01\x00\x00\x00plugin";
    write(&project_dir.join("plugin.wasm"), plugin_bytes).expect("failed to write plugin");

    let inner = project_dir.join("data/inner");
    create_dir_all(&inner).expect("failed to create dir");
    write_string(&project_dir.join("data/top.txt"), "top").expect("failed to write file");
    write_string(&inner.join("deep.txt"), "deep").expect("failed to write file");
    write_string(&project_dir.join("config.toml"), "key=value").expect("failed to write config");

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
            sync:
              steps:
                - type: plugin
                  path: plugin.wasm
                  files:
                    seed: data
                    backup: data
                    sub: data/inner
                    main: config.toml
                    fallback: ./config.toml
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    let bundle_bytes = fs::read(bundle_path.as_std_path()).expect("failed to read bundle");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    let mut archive = Archive::new(gz);

    let mut archived: Vec<String> = Vec::new();
    let mut manifest_yaml = String::new();
    for entry in archive.entries().expect("failed to read archive entries") {
        let mut entry = entry.expect("failed to read archive entry");
        let path = entry
            .path()
            .expect("failed to get entry path")
            .to_string_lossy()
            .into_owned();
        if path == "icp.yaml" {
            entry
                .read_to_string(&mut manifest_yaml)
                .expect("failed to read icp.yaml");
        }
        archived.push(path);
    }

    // One copy of the tree, holding what the nested entry points at.
    for expected in [
        "plugins/my-canister/0/files/data/top.txt",
        "plugins/my-canister/0/files/data/inner/deep.txt",
        "plugins/my-canister/0/files/config.toml",
    ] {
        assert_eq!(
            archived.iter().filter(|path| *path == expected).count(),
            1,
            "{expected} should appear exactly once; archive holds {archived:?}"
        );
    }

    // Every declared entry survives, keys and all.
    let parsed: serde_yaml::Value =
        serde_yaml::from_str(&manifest_yaml).expect("manifest yaml is invalid");
    let step = &parsed["canisters"][0]["sync"]["steps"][0];
    for (key, expected) in [
        ("seed", "plugins/my-canister/0/files/data"),
        ("backup", "plugins/my-canister/0/files/data"),
        ("sub", "plugins/my-canister/0/files/data/inner"),
        ("main", "plugins/my-canister/0/files/config.toml"),
        ("fallback", "plugins/my-canister/0/files/config.toml"),
    ] {
        assert_eq!(step["files"][key].as_str(), Some(expected));
    }
}

/// An `icp_appmanifest.yaml` next to the project manifest must be included in the bundle, with its
/// top-level `images` paths relocated under a top-level `images/` folder and the
/// referenced image files copied alongside. Unrelated metadata is preserved.
#[test]
fn bundle_includes_app_manifest_images() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    let shots_dir = project_dir.join("media");
    create_dir_all(&shots_dir).expect("failed to create media dir");
    write(&shots_dir.join("home.png"), b"home-bytes").expect("failed to write home.png");
    write(&shots_dir.join("detail.png"), b"detail-bytes").expect("failed to write detail.png");

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
    "#};
    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let app_manifest = formatdoc! {r#"
        name: My App
        description: an app we do not parse
        images:
          - media/home.png
          - media/detail.png
    "#};
    write_string(&project_dir.join("icp_appmanifest.yaml"), &app_manifest)
        .expect("failed to write app manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    let bundle_bytes = fs::read(bundle_path.as_std_path()).expect("failed to read bundle");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    let mut archive = Archive::new(gz);

    let mut home_bytes: Option<Vec<u8>> = None;
    let mut detail_bytes: Option<Vec<u8>> = None;
    let mut app_manifest_yaml = String::new();

    for entry in archive.entries().expect("failed to read archive entries") {
        let mut entry = entry.expect("failed to read archive entry");
        let path = entry
            .path()
            .expect("failed to get entry path")
            .to_string_lossy()
            .into_owned();

        match path.as_str() {
            "icp_appmanifest.yaml" => {
                entry
                    .read_to_string(&mut app_manifest_yaml)
                    .expect("failed to read icp_appmanifest.yaml");
            }
            "images/home.png" => {
                let mut buf = Vec::new();
                entry
                    .read_to_end(&mut buf)
                    .expect("failed to read home.png");
                home_bytes = Some(buf);
            }
            "images/detail.png" => {
                let mut buf = Vec::new();
                entry
                    .read_to_end(&mut buf)
                    .expect("failed to read detail.png");
                detail_bytes = Some(buf);
            }
            _ => {}
        }
    }

    assert_eq!(
        home_bytes.as_deref(),
        Some(b"home-bytes".as_slice()),
        "images/home.png missing or wrong content"
    );
    assert_eq!(
        detail_bytes.as_deref(),
        Some(b"detail-bytes".as_slice()),
        "images/detail.png missing or wrong content"
    );

    let parsed: serde_yaml::Value =
        serde_yaml::from_str(&app_manifest_yaml).expect("app manifest yaml is invalid");
    assert_eq!(parsed["images"][0].as_str(), Some("images/home.png"));
    assert_eq!(parsed["images"][1].as_str(), Some("images/detail.png"));
    // Unrelated metadata must survive the rewrite.
    assert_eq!(parsed["name"].as_str(), Some("My App"));
    assert_eq!(
        parsed["description"].as_str(),
        Some("an app we do not parse")
    );
}

/// Two images whose basenames collide under the flat `images/` folder must be rejected.
#[test]
fn bundle_rejects_image_name_collision() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    create_dir_all(&project_dir.join("a")).expect("failed to create dir a");
    create_dir_all(&project_dir.join("b")).expect("failed to create dir b");
    write(&project_dir.join("a/shot.png"), b"a").expect("failed to write a/shot.png");
    write(&project_dir.join("b/shot.png"), b"b").expect("failed to write b/shot.png");

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
    "#};
    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let app_manifest = formatdoc! {r#"
        images:
          - a/shot.png
          - b/shot.png
    "#};
    write_string(&project_dir.join("icp_appmanifest.yaml"), &app_manifest)
        .expect("failed to write app manifest");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(contains("same bundle path").and(contains("shot.png")));
}

/// A image path resolving outside the project directory must be rejected, like other bundle
/// sources.
#[test]
fn bundle_rejects_image_outside_project() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    let outside = project_dir
        .parent()
        .expect("project dir has no parent")
        .join("outside.png");
    write(&outside, b"secret").expect("failed to write outside image");

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
    "#};
    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let app_manifest = formatdoc! {r#"
        images:
          - ../outside.png
    "#};
    write_string(&project_dir.join("icp_appmanifest.yaml"), &app_manifest)
        .expect("failed to write app manifest");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(contains("outside the project directory"));
}

/// Projects with script sync steps must be rejected with a clear error.
#[test]
fn bundle_rejects_script_sync_step() {
    let ctx = TestContext::new();

    let project_dir = ctx.create_project_dir("icp");

    let pm = r#"
canisters:
  - name: my-canister
    build:
      steps:
        - type: script
          command: echo build
    sync:
      steps:
        - type: script
          command: echo sync
"#;

    write_string(&project_dir.join("icp.yaml"), pm).expect("failed to write project manifest");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(contains("my-canister").and(contains("script sync step")));
}

/// Two canisters whose names sanitize to the same archive segment must be rejected up front,
/// since their archive paths would otherwise collide silently.
#[test]
fn bundle_rejects_canister_name_collision() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    // `CON` is a reserved Windows device name, so it sanitizes to `_CON`, which
    // then collides with a sibling literally named `_CON`.
    let pm = formatdoc! {r#"
        canisters:
          - name: CON
            build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
          - name: _CON
            build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(contains("sanitize to the same archive segment").and(contains("_CON")));
}

/// A workspace with dependencies bundles as a workspace: the root project at the
/// archive root and each dependency instance at its workspace-relative directory,
/// with its own manifest. Uses a shared (diamond) dependency to check that the
/// instance is archived exactly once and that both services still reach it.
#[test]
fn bundle_preserves_dependency_structure() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    let build_step = formatdoc! {r#"
        build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
    "#};

    // umbrella/{service-a,service-b} both depend on the sibling umbrella/openemail.
    for member in ["service-a", "service-b"] {
        let dir = project_dir.join(format!("umbrella/{member}"));
        create_dir_all(&dir).expect("failed to create member dir");
        write_string(
            &dir.join("icp.yaml"),
            &formatdoc! {r#"
                canisters:
                  - name: service
                    {build_step}
                dependencies:
                  - name: openemail
                    path: ../openemail
                    canisters: [backend]
            "#},
        )
        .expect("failed to write member manifest");
    }

    let dep_dir = project_dir.join("umbrella/openemail");
    create_dir_all(&dep_dir).expect("failed to create dependency dir");
    write_string(
        &dep_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: backend
                {build_step}
        "#},
    )
    .expect("failed to write dependency manifest");

    write_string(
        &project_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: frontend
                {build_step}
            dependencies:
              - name: service-a
                path: ./umbrella/service-a
                canisters: [service]
              - name: service-b
                path: ./umbrella/service-b
                canisters: [service]
        "#},
    )
    .expect("failed to write project manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    let bundle_bytes = fs::read(bundle_path.as_std_path()).expect("failed to read bundle");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    let mut archive = Archive::new(gz);

    let mut entries: Vec<String> = Vec::new();
    let mut manifests: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for entry in archive.entries().expect("failed to read archive entries") {
        let mut entry = entry.expect("failed to read archive entry");
        let path = entry
            .path()
            .expect("failed to get entry path")
            .to_string_lossy()
            .into_owned();
        if path.ends_with("icp.yaml") {
            let mut yaml = String::new();
            entry
                .read_to_string(&mut yaml)
                .expect("failed to read manifest");
            manifests.insert(path.clone(), yaml);
        }
        entries.push(path);
    }

    // Every canister is built from the same module, which the archive holds
    // once, at its root.
    let wasm_sha = hex::encode(Sha256::digest(
        fs::read(wasm_src.as_std_path()).expect("failed to read wasm"),
    ));
    let store_path = format!("canisters/{wasm_sha}.wasm");
    for expected in [
        "icp.yaml",
        store_path.as_str(),
        "umbrella/service-a/icp.yaml",
        "umbrella/service-b/icp.yaml",
        "umbrella/openemail/icp.yaml",
    ] {
        assert!(
            entries.iter().any(|e| e == expected),
            "{expected} not found in bundle; entries: {entries:?}"
        );
    }
    assert_eq!(
        entries.iter().filter(|e| e.ends_with(".wasm")).count(),
        1,
        "the shared module should be archived exactly once; entries: {entries:?}"
    );

    // The shared dependency is one instance, so its manifest is archived once.
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.as_str() == "umbrella/openemail/icp.yaml")
            .count(),
        1,
        "shared dependency should be archived exactly once"
    );

    // Dependency edges point at each instance's directory in the archive, which for a
    // vendored layout is the path the manifest already used.
    let root_manifest = &manifests["icp.yaml"];
    assert!(
        root_manifest.contains("path: umbrella/service-a") && root_manifest.contains("- service"),
        "root manifest should keep its dependency paths and selections: {root_manifest}"
    );
    let member_manifest = &manifests["umbrella/service-a/icp.yaml"];
    assert!(
        member_manifest.contains("path: ../openemail") && member_manifest.contains("- backend"),
        "member manifest should keep its sibling dependency edge: {member_manifest}"
    );

    // Each instance declares its canisters under their local names, pre-built
    // from the store at the archive root.
    assert!(
        manifests["icp.yaml"].contains(&format!("path: {store_path}")),
        "root manifest should name the stored module: {}",
        manifests["icp.yaml"]
    );
    let dep_manifest = &manifests["umbrella/openemail/icp.yaml"];
    assert!(
        dep_manifest.contains("name: backend")
            && dep_manifest.contains(&format!("path: ../../{store_path}"))
            && dep_manifest.contains("pre-built")
            && dep_manifest.contains("sha256:"),
        "dependency manifest should declare a pre-built local canister: {dep_manifest}"
    );
    for (path, yaml) in &manifests {
        assert!(
            !yaml.contains("type: script"),
            "{path} should not contain script steps: {yaml}"
        );
    }

    // Extract the bundle and re-consolidate it: because every instance keeps its
    // workspace-relative directory, the store keys — and the `PUBLIC_CANISTER_ID`
    // wiring derived from them — come out identical to the source workspace.
    let bundle_dir = project_dir.join("bundle-extracted");
    create_dir_all(&bundle_dir).expect("failed to create bundle-extracted dir");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    Archive::new(gz)
        .unpack(bundle_dir.as_std_path())
        .expect("failed to extract bundle");

    let show = |dir: &Path| -> String {
        let out = ctx
            .icp()
            .current_dir(dir)
            .args(["project", "show"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        String::from_utf8(out).expect("project show output is not UTF-8")
    };

    let extracted = show(&bundle_dir);
    for expected in [
        "umbrella/openemail:backend",
        "umbrella/service-a:service",
        "umbrella/service-b:service",
        "openemail:backend",
        "service-a:service",
    ] {
        assert!(
            extracted.contains(expected),
            "extracted bundle should keep '{expected}': {extracted}"
        );
    }
}

/// `-e` decides what the bundle carries, not merely what the build steps are
/// told: the archive holds the canisters that environment contains, and the
/// bundled manifests declare only those. Every reference the pruning would leave
/// dangling — another environment's canister list, a dependency's exposure list,
/// a controller — goes with them, so the extracted bundle still loads.
#[test]
fn bundle_carries_only_the_environments_canisters() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    let build_step = formatdoc! {r#"
        build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
    "#};
    // The canisters staging leaves out are built from a module of their own, so
    // that carrying one of them would show up in the archive.
    let left_out_src = project_dir.join("left-out.wasm");
    write(&left_out_src, b"\x00asm\x01\x00\x00\x00left-out").expect("failed to write wasm");
    let left_out_step = formatdoc! {r#"
        build:
              steps:
                - type: script
                  command: cp '{left_out_src}' "$ICP_WASM_OUTPUT_PATH"
    "#};

    let dep_dir = project_dir.join("vendor/openemail");
    create_dir_all(&dep_dir).expect("failed to create dependency dir");
    write_string(
        &dep_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: registry
                {build_step}
              - name: archive
                {left_out_step}

            environments:
              - name: staging
                canisters: [registry]
              - name: prod
                canisters: [archive]
        "#},
    )
    .expect("failed to write dependency manifest");

    // Each project names its own: staging is the root's `frontend` and
    // openemail's `registry`, prod the root's `backend` and openemail's
    // `archive`. `frontend` names `backend` as a controller, which staging does
    // not contain — in its base settings and again in staging's own override of
    // them.
    write_string(
        &project_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: frontend
                settings:
                  controllers: [backend]
                {build_step}
              - name: backend
                {left_out_step}

            dependencies:
              - name: openemail
                path: ./vendor/openemail
                canisters: [registry, archive]

            environments:
              - name: staging
                canisters: [frontend]
                settings:
                  frontend:
                    controllers: [backend, "vendor/openemail:registry"]
              - name: prod
                canisters: [backend]
                settings:
                  backend:
                    compute_allocation: 1
        "#},
    )
    .expect("failed to write project manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "project",
            "bundle",
            "--environment",
            "staging",
            "--output",
            bundle_path.as_str(),
        ])
        .assert()
        .success()
        .stderr(contains("names 'backend' as a controller"));

    let bundle_bytes = fs::read(bundle_path.as_std_path()).expect("failed to read bundle");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    let mut archive = Archive::new(gz);

    let mut entries: Vec<String> = Vec::new();
    let mut manifests: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for entry in archive.entries().expect("failed to read archive entries") {
        let mut entry = entry.expect("failed to read archive entry");
        let path = entry
            .path()
            .expect("failed to get entry path")
            .to_string_lossy()
            .into_owned();
        if path.ends_with("icp.yaml") {
            let mut yaml = String::new();
            entry
                .read_to_string(&mut yaml)
                .expect("failed to read manifest");
            manifests.insert(path.clone(), yaml);
        }
        entries.push(path);
    }

    // `frontend` and `registry` share one module, stored once; the left-out
    // canisters' module is not carried at all.
    let wasm_sha = hex::encode(Sha256::digest(
        fs::read(wasm_src.as_std_path()).expect("failed to read wasm"),
    ));
    let store_path = format!("canisters/{wasm_sha}.wasm");
    assert_eq!(
        entries,
        ["icp.yaml", "vendor/openemail/icp.yaml", store_path.as_str(),],
        "bundle should carry only the staging canisters"
    );

    let root: serde_yaml::Value =
        serde_yaml::from_str(&manifests["icp.yaml"]).expect("root manifest yaml is invalid");
    assert_eq!(
        root["canisters"][0]["name"],
        serde_yaml::Value::from("frontend")
    );
    assert!(
        root["canisters"][1].is_null(),
        "root manifest should declare frontend alone: {:?}",
        root["canisters"]
    );
    // The controller reference outlived the canister it named, so the bundle
    // drops it rather than carry a name nothing declares.
    assert_eq!(
        root["canisters"][0]["settings"]["controllers"],
        serde_yaml::Value::Sequence(vec![]),
    );
    assert_eq!(
        root["dependencies"][0]["canisters"],
        serde_yaml::Value::Sequence(vec!["registry".into()]),
    );
    assert_eq!(
        root["environments"][0]["canisters"],
        serde_yaml::Value::Sequence(vec!["frontend".into()]),
    );
    assert_eq!(
        root["environments"][1]["canisters"],
        serde_yaml::Value::Sequence(vec![]),
        "prod named only canisters the bundle left out",
    );
    // An override the bundle keeps still has to lose the controllers it names
    // that the bundle does not carry.
    assert_eq!(
        root["environments"][0]["settings"]["frontend"]["controllers"],
        serde_yaml::Value::Sequence(vec!["vendor/openemail:registry".into()]),
    );
    // An override *of* a left-out canister goes entirely.
    assert!(
        root["environments"][1]["settings"]["backend"].is_null(),
        "prod's override of a left-out canister should be dropped: {:?}",
        root["environments"][1]["settings"]
    );

    let dep: serde_yaml::Value = serde_yaml::from_str(&manifests["vendor/openemail/icp.yaml"])
        .expect("dependency manifest yaml is invalid");
    assert_eq!(
        dep["canisters"][0]["name"],
        serde_yaml::Value::from("registry")
    );
    assert!(
        dep["canisters"][1].is_null(),
        "dependency manifest should declare registry alone: {:?}",
        dep["canisters"]
    );
    assert_eq!(
        dep["environments"][0]["canisters"],
        serde_yaml::Value::Sequence(vec!["registry".into()]),
    );
    assert_eq!(
        dep["environments"][1]["canisters"],
        serde_yaml::Value::Sequence(vec![]),
        "openemail's prod named only canisters the bundle left out",
    );

    // Nothing dangles: the extracted workspace consolidates, and its remaining
    // canisters keep the store keys the source workspace gave them.
    let bundle_dir = project_dir.join("bundle-extracted");
    create_dir_all(&bundle_dir).expect("failed to create bundle-extracted dir");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    Archive::new(gz)
        .unpack(bundle_dir.as_std_path())
        .expect("failed to extract bundle");

    ctx.icp()
        .current_dir(&bundle_dir)
        .args(["project", "show"])
        .assert()
        .success()
        .stdout(
            contains("vendor/openemail:registry")
                .and(contains("backend").not())
                .and(contains("vendor/openemail:archive").not()),
        );
}

/// A dependency path that does not describe where the instance sits relative to
/// the workspace root — an absolute path, or one traversing a symlink — must be
/// rewritten to the instance's location in the archive. Reusing the declared path
/// verbatim would leave the extracted bundle pointing at nothing (or at the source
/// workspace).
#[test]
fn bundle_rewrites_dependency_paths_to_archive_locations() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    let build_step = formatdoc! {r#"
        build:
              steps:
                - type: pre-built
                  path: {wasm_src}
                  sha256: {}
    "#, hex::encode(Sha256::digest(fs::read(wasm_src.as_std_path()).expect("failed to read wasm")))};

    // `actual/openemail` is the real dependency; `vendor/openemail` is a symlink to
    // it, so the declared path and the canonical location disagree.
    let real_dir = project_dir.join("actual/openemail");
    create_dir_all(&real_dir).expect("failed to create dependency dir");
    write_string(
        &real_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: backend
                {build_step}
        "#},
    )
    .expect("failed to write dependency manifest");

    let abs_dir = project_dir.join("absolute/openemail");
    create_dir_all(&abs_dir).expect("failed to create absolute dependency dir");
    write_string(
        &abs_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: backend
                {build_step}
        "#},
    )
    .expect("failed to write absolute dependency manifest");

    let dependencies = formatdoc! {r#"
        dependencies:
          - name: absolute
            path: {abs_dir}
    "#};

    // Creating a symlink needs no privileges only on unix, so the symlinked edge is
    // exercised there; the absolute-path edge covers every platform.
    #[cfg(unix)]
    let dependencies = {
        create_dir_all(&project_dir.join("vendor")).expect("failed to create vendor dir");
        std::os::unix::fs::symlink(
            real_dir.as_std_path(),
            project_dir.join("vendor/openemail").as_std_path(),
        )
        .expect("failed to create symlink");
        format!("{dependencies}  - name: linked\n    path: ./vendor/openemail\n")
    };

    write_string(
        &project_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: app
                {build_step}
            {dependencies}
        "#},
    )
    .expect("failed to write project manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    let bundle_dir = project_dir.join("bundle-extracted");
    create_dir_all(&bundle_dir).expect("failed to create bundle-extracted dir");
    let bundle_bytes = fs::read(bundle_path.as_std_path()).expect("failed to read bundle");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    Archive::new(gz)
        .unpack(bundle_dir.as_std_path())
        .expect("failed to extract bundle");

    let root_manifest = std::fs::read_to_string(bundle_dir.join("icp.yaml").as_std_path())
        .expect("failed to read extracted root manifest");
    assert!(
        root_manifest.contains("path: absolute/openemail"),
        "an absolute dependency path should be rewritten to its archive location: {root_manifest}"
    );
    assert!(
        !root_manifest.contains(project_dir.as_str()),
        "the extracted manifest must not point back at the source workspace: {root_manifest}"
    );
    #[cfg(unix)]
    assert!(
        root_manifest.contains("path: actual/openemail"),
        "a symlinked dependency path should be rewritten to its canonical archive location: {root_manifest}"
    );

    // The extracted workspace must still load, with each dependency reachable.
    ctx.icp()
        .current_dir(&bundle_dir)
        .args(["project", "show"])
        .assert()
        .success()
        .stdout(contains("absolute/openemail:backend"));
}

/// An environment override declared by a *member* names its canisters locally,
/// while the root names them by store key. Either way the init_args file has to be
/// archived under the referenced canister's own instance, since that is the
/// directory its path is resolved against.
#[test]
fn bundle_archives_member_init_args_under_its_instance() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    let build_step = formatdoc! {r#"
        build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
    "#};

    let dep_dir = project_dir.join("vendor/openemail");
    create_dir_all(&dep_dir).expect("failed to create dependency dir");
    write_string(&dep_dir.join("args.idl"), "(\"member\")").expect("failed to write args file");
    write_string(
        &dep_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: backend
                {build_step}

            environments:
              - name: random-environment
                network: random-network
                init_args:
                  backend:
                    path: ./args.idl
                    format: candid
        "#},
    )
    .expect("failed to write dependency manifest");

    write_string(
        &project_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: app
                {build_step}

            dependencies:
              - name: openemail
                path: ./vendor/openemail

            {NETWORK_RANDOM_PORT}
            {ENVIRONMENT_RANDOM_PORT}
        "#},
    )
    .expect("failed to write project manifest");

    let bundle_path = project_dir.join("bundle.tar.gz");
    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", bundle_path.as_str()])
        .assert()
        .success();

    let bundle_bytes = fs::read(bundle_path.as_std_path()).expect("failed to read bundle");
    let gz = GzDecoder::new(BufReader::new(bundle_bytes.as_slice()));
    let entries: Vec<String> = Archive::new(gz)
        .entries()
        .expect("failed to read archive entries")
        .map(|e| {
            e.expect("failed to read archive entry")
                .path()
                .expect("failed to get entry path")
                .to_string_lossy()
                .into_owned()
        })
        .collect();

    // The member's manifest references `init-args/backend/args.idl`, which deploy
    // resolves against the member's directory — so that is where it must live.
    assert!(
        entries
            .iter()
            .any(|e| e == "vendor/openemail/init-args/backend/args.idl"),
        "member init_args should be archived under its own instance; entries: {entries:?}"
    );
}

/// The archive cannot hold a file and a path beneath it, so a dependency vendored
/// in a directory that a canister's own artifacts occupy is rejected rather than
/// producing a tarball that fails to extract.
#[test]
fn bundle_rejects_nested_archive_entry() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    let build_step = formatdoc! {r#"
        build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
    "#};

    // The root's `app` canister bundles its wasm to `canisters/<sha256>.wasm`, and
    // this dependency's manifest would land at `canisters/<sha256>.wasm/icp.yaml`.
    let store_path = format!(
        "canisters/{}.wasm",
        hex::encode(Sha256::digest(
            fs::read(wasm_src.as_std_path()).expect("failed to read wasm"),
        ))
    );
    let dep_dir = project_dir.join(&store_path);
    create_dir_all(&dep_dir).expect("failed to create dependency dir");
    write_string(
        &dep_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: backend
                {build_step}
        "#},
    )
    .expect("failed to write dependency manifest");

    write_string(
        &project_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: app
                {build_step}

            dependencies:
              - name: openemail
                path: ./{store_path}
        "#},
    )
    .expect("failed to write project manifest");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(contains(store_path.as_str()).and(contains("cannot be extracted")));
}

/// A dependency that resolves outside the workspace root cannot be bundled: the
/// archive would either have to reach outside itself or silently relocate the
/// dependency. This also covers forcing a member to be the root, which turns its
/// in-workspace siblings into out-of-root dependencies.
#[test]
fn bundle_rejects_dependency_outside_workspace() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let outside_dir = ctx.create_project_dir("outside");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    let build_step = formatdoc! {r#"
        build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
    "#};

    write_string(
        &outside_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: backend
                {build_step}
        "#},
    )
    .expect("failed to write outside manifest");

    write_string(
        &project_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: app
                {build_step}
            dependencies:
              - name: openemail
                path: ../outside
        "#},
    )
    .expect("failed to write project manifest");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(
            contains("outside the workspace root")
                .and(contains("openemail"))
                .and(contains("../outside")),
        );
}

/// Bundling a member as if it were the workspace root is rejected when the member
/// depends on a sibling: the sibling is outside the forced root, so the member is
/// not self-contained and cannot become a bundle on its own.
#[test]
fn bundle_rejects_member_forced_as_root() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    let build_step = formatdoc! {r#"
        build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
    "#};

    let member_dir = project_dir.join("umbrella/service-a");
    create_dir_all(&member_dir).expect("failed to create member dir");
    write_string(
        &member_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: service
                {build_step}
            dependencies:
              - name: openemail
                path: ../openemail
        "#},
    )
    .expect("failed to write member manifest");

    let dep_dir = project_dir.join("umbrella/openemail");
    create_dir_all(&dep_dir).expect("failed to create dependency dir");
    write_string(
        &dep_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: backend
                {build_step}
        "#},
    )
    .expect("failed to write dependency manifest");

    write_string(
        &project_dir.join("icp.yaml"),
        &formatdoc! {r#"
            canisters:
              - name: frontend
                {build_step}
            dependencies:
              - name: service-a
                path: ./umbrella/service-a
        "#},
    )
    .expect("failed to write project manifest");

    ctx.icp()
        .current_dir(&member_dir)
        .env("ICP_PROJECT_ROOT", member_dir.as_str())
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(contains("outside the workspace root").and(contains("../openemail")));
}

/// The bundle output path must not live inside a directory that will be recursively archived,
/// otherwise the bundle would include a partial copy of itself.
#[test]
fn bundle_rejects_output_inside_synced_dir() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    write(&project_dir.join("plugin.wasm"), b"\x00asm\x01\x00\x00\x00")
        .expect("failed to write plugin wasm");

    let asset_dir = project_dir.join("www");
    create_dir_all(&asset_dir).expect("failed to create asset dir");
    write_string(&asset_dir.join("index.html"), "hello").expect("failed to write asset file");

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"
            sync:
              steps:
                - type: plugin
                  path: plugin.wasm
                  dirs:
                    - www
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "www/bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(contains("inside synced directory").and(contains("www")));
}

/// A managed-image network with an absolute bind-mount host path can't be reproduced on
/// another machine, so bundling such a project must be rejected.
#[test]
fn bundle_rejects_absolute_bind_mount() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_src = ctx.make_asset("example_icp_mo.wasm");

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{wasm_src}' "$ICP_WASM_OUTPUT_PATH"

        networks:
          - name: docker-network
            mode: managed
            image: my-image:latest
            port-mapping:
              - "8080:8080"
            mounts:
              - /etc/host-secrets:/container/secrets
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["project", "bundle", "--output", "bundle.tar.gz"])
        .assert()
        .failure()
        .stderr(contains("docker-network").and(contains("absolute host path")));
}
