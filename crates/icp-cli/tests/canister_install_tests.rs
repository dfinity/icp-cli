use indoc::formatdoc;
#[cfg(unix)]
use indoc::indoc;
#[cfg(unix)]
use predicates::prelude::PredicateBooleanExt;
use predicates::{
    ord::eq,
    str::{PredicateStrExt, contains},
};

use crate::common::{ENVIRONMENT_RANDOM_PORT, NETWORK_RANDOM_PORT, TestContext, clients};
use icp_project::{fs::write_string, prelude::*};

mod common;

#[tokio::test]
async fn canister_install() {
    let ctx = TestContext::new();

    // Setup project
    let project_dir = ctx.create_project_dir("icp");

    // Use vendored WASM
    let wasm = ctx.make_asset("example_icp_mo.wasm");

    // Project manifest
    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{wasm}' "$ICP_WASM_OUTPUT_PATH"

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};

    write_string(
        &project_dir.join("icp.yaml"), // path
        &pm,                           // contents
    )
    .expect("failed to write project manifest");

    // Start network
    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    // Build canister
    ctx.icp()
        .current_dir(&project_dir)
        .args(["build", "my-canister"])
        .assert()
        .success();

    // Create canister
    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "create",
            "my-canister",
            "--quiet", // Set quiet so only the canister ID is output
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    // Install canister
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "install",
            "my-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "my-canister",
            "greet",
            "(\"test\")",
        ])
        .assert()
        .success()
        .stdout(eq("(\"Hello, test!\")").trim());
}

#[tokio::test]
async fn canister_install_with_valid_principal() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");

    // Project manifest
    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: echo hi
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    // Valid principal
    let principal = "aaaaa-aa";

    // Try to install with principal (should fail without --wasm flag)
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "install",
            principal,
            "--environment",
            "random-environment",
        ])
        .assert()
        .failure()
        .stderr(contains(
            "Cannot install canister by principal without --wasm flag",
        ));
}

#[tokio::test]
async fn canister_install_with_wasm_flag() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm_path = ctx.make_asset("example_icp_mo.wasm");

    // Project manifest with a different build command that won't produce a valid wasm
    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: echo hi
        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};
    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    // Start network
    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    // Create canister
    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "create",
            "my-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    // Install canister using --wasm flag
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "install",
            "my-canister",
            "--wasm",
            wasm_path.as_str(),
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    // Verify the installation by calling the canister
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "my-canister",
            "greet",
            "(\"test\")",
        ])
        .assert()
        .success()
        .stdout(eq("(\"Hello, test!\")").trim());
}

#[cfg(unix)] // moc
#[tokio::test]
async fn canister_install_with_init_args_candid() {
    let ctx = TestContext::new();

    // Setup project
    let project_dir = ctx.create_project_dir("icp");

    // Copy Motoko canister assets
    ctx.copy_asset_dir("echo_init_arg_canister", &project_dir);

    // Project manifest with Motoko recipe and init_args
    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            recipe:
              type: "@dfinity/motoko@v4.0.0"
              configuration:
                main: main.mo
                args: ""
            init_args: "(opt 42 : opt nat8)"

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    // Start network
    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    // Deploy with init_args
    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "my-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    // Verify init arg was set by calling get()
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "my-canister",
            "get",
            "()",
        ])
        .assert()
        .success()
        .stdout(eq("(\"42\")").trim());
}

#[cfg(unix)] // moc
#[tokio::test]
async fn canister_install_with_init_args_hex() {
    let ctx = TestContext::new();

    // Setup project
    let project_dir = ctx.create_project_dir("icp");

    // Copy Motoko canister assets
    ctx.copy_asset_dir("echo_init_arg_canister", &project_dir);

    // Project manifest with init_args in hex format
    // This is the hex encoding of Candid "(opt 100 : opt nat8)" - didc encode '(opt 100 : opt nat8)'
    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            recipe:
              type: "@dfinity/motoko@v4.0.0"
              configuration:
                main: main.mo
                args: ""
            init_args:
              value: "4449444c016e7b01000164"
              format: hex

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    // Start network
    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    // Deploy with init_args
    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "my-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    // Verify init arg was set by calling get()
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "my-canister",
            "get",
            "()",
        ])
        .assert()
        .success()
        .stdout(eq("(\"100\")").trim());
}

#[cfg(unix)] // moc
#[tokio::test]
async fn canister_install_with_environment_init_args_override() {
    let ctx = TestContext::new();

    // Setup project
    let project_dir = ctx.create_project_dir("icp");

    // Copy Motoko canister assets
    ctx.copy_asset_dir("echo_init_arg_canister", &project_dir);

    // Project manifest with init_args that gets overridden by environment
    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            recipe:
              type: "@dfinity/motoko@v4.0.0"
              configuration:
                main: main.mo
                args: ""
            init_args: "(opt 1 : opt nat8)"

        {NETWORK_RANDOM_PORT}

        environments:
          - name: random-environment
            network: random-network
            init_args:
              my-canister: "(opt 200 : opt nat8)"
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    // Start network
    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    // Deploy with environment override (should use 200, not 1)
    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "my-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    // Verify environment override was used (should be "200", not "1")
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "my-canister",
            "get",
            "()",
        ])
        .assert()
        .success()
        .stdout(eq("(\"200\")").trim());
}

/// A canister that declares `upgrade_args` is installed with its `init_args` and
/// upgraded with its `upgrade_args`.
#[cfg(unix)] // moc
#[tokio::test]
async fn deploy_upgrade_uses_upgrade_args() {
    let ctx = TestContext::new();

    let project_dir = ctx.create_project_dir("icp");
    ctx.copy_asset_dir("echo_install_arg_canister", &project_dir);

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            recipe:
              type: "@dfinity/motoko@v4.0.0"
              configuration:
                main: main.mo
                args: ""
            init_args: "(opt 1 : opt nat8)"
            upgrade_args: "(opt 77 : opt nat8)"

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    // First deploy installs, so the init args are used.
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "my-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "my-canister",
            "get",
            "()",
        ])
        .assert()
        .success()
        .stdout(eq("(\"1\")").trim());

    // Second deploy upgrades, so the upgrade args are used. The wasm is
    // identical, so auto mode would leave the canister alone; `--mode upgrade`
    // is what asks for the upgrade, and with it the upgrade arguments.
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "my-canister",
            "--mode",
            "upgrade",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "my-canister",
            "get",
            "()",
        ])
        .assert()
        .success()
        .stdout(eq("(\"77\")").trim());

    // A malformed value is reported against `upgrade_args`, the field it was
    // written under, rather than against the `init_args` this canister also has.
    let broken = pm.replace(
        r#"upgrade_args: "(opt 77 : opt nat8)""#,
        r#"upgrade_args: "(oops""#,
    );
    assert_ne!(
        broken, pm,
        "the upgrade_args line should have been replaced"
    );
    write_string(&project_dir.join("icp.yaml"), &broken).expect("failed to write project manifest");

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "my-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .failure()
        .stderr(contains(
            "Failed to encode the upgrade_args of canister 'my-canister'",
        ));
}

/// A canister that declares no `upgrade_args` is upgraded with its `init_args`,
/// the behavior that predates the field.
#[cfg(unix)] // moc
#[tokio::test]
async fn deploy_upgrade_without_upgrade_args_reuses_init_args() {
    let ctx = TestContext::new();

    let project_dir = ctx.create_project_dir("icp");
    ctx.copy_asset_dir("echo_install_arg_canister", &project_dir);

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            recipe:
              type: "@dfinity/motoko@v4.0.0"
              configuration:
                main: main.mo
                args: ""
            init_args: "(opt 1 : opt nat8)"

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    // Install, then upgrade. The wasm is identical across the two, so auto
    // mode would leave the canister alone the second time; `--mode upgrade` is
    // what asks for the upgrade, and with it the upgrade arguments.
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "my-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "my-canister",
            "--mode",
            "upgrade",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "my-canister",
            "get",
            "()",
        ])
        .assert()
        .success()
        .stdout(eq("(\"1\")").trim());
}

/// An environment's `upgrade_args` override is what an upgrade in that
/// environment passes.
#[cfg(unix)] // moc
#[tokio::test]
async fn deploy_upgrade_with_environment_upgrade_args_override() {
    let ctx = TestContext::new();

    let project_dir = ctx.create_project_dir("icp");
    ctx.copy_asset_dir("echo_install_arg_canister", &project_dir);

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            recipe:
              type: "@dfinity/motoko@v4.0.0"
              configuration:
                main: main.mo
                args: ""
            init_args: "(opt 1 : opt nat8)"
            upgrade_args: "(opt 77 : opt nat8)"

        {NETWORK_RANDOM_PORT}

        environments:
          - name: random-environment
            network: random-network
            upgrade_args:
              my-canister: "(opt 200 : opt nat8)"
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    // Install, then upgrade. The wasm is identical across the two, so auto
    // mode would leave the canister alone the second time; `--mode upgrade` is
    // what asks for the upgrade, and with it the upgrade arguments.
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "my-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "my-canister",
            "--mode",
            "upgrade",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    // The environment override, not the canister's own `upgrade_args`.
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "my-canister",
            "get",
            "()",
        ])
        .assert()
        .success()
        .stdout(eq("(\"200\")").trim());
}

#[cfg(unix)] // moc
#[tokio::test]
async fn canister_install_with_invalid_init_args() {
    let ctx = TestContext::new();

    // Setup project
    let project_dir = ctx.create_project_dir("icp");

    // Copy Motoko canister assets
    ctx.copy_asset_dir("echo_init_arg_canister", &project_dir);

    // Project manifest with invalid init_args
    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            recipe:
              type: "@dfinity/motoko@v4.0.0"
              configuration:
                main: main.mo
                args: ""
            init_args: "this is not valid hex or candid"

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    // Start network
    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    // Build
    ctx.icp()
        .current_dir(&project_dir)
        .args(["build", "my-canister"])
        .assert()
        .success();

    // Deploy should fail due to invalid init_args
    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "my-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .failure()
        // The failing field is named, so a canister that also declares
        // `upgrade_args` does not send the user to the wrong one.
        .stderr(
            contains("Failed to encode the init_args of canister 'my-canister'")
                .and(contains("failed to parse Candid args")),
        );
}

#[tokio::test]
async fn canister_install_with_environment_settings_override() {
    let ctx = TestContext::new();

    // Setup project
    let project_dir = ctx.create_project_dir("icp");

    // Use vendored WASM
    let wasm = ctx.make_asset("example_icp_mo.wasm");

    // Project manifest with settings that gets overridden by environment
    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{wasm}' "$ICP_WASM_OUTPUT_PATH"
            settings:
              memory_allocation: 10485760

        {NETWORK_RANDOM_PORT}

        environments:
          - name: random-environment
            network: random-network
            settings:
              my-canister:
                memory_allocation: 20971520
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    // Start network
    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    // Deploy should use the environment override (memory_allocation: 20MiB)
    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "my-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    // Verify the canister was created with the overridden settings
    let output = ctx
        .icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "settings",
            "show",
            "my-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let output_str = String::from_utf8_lossy(&output);
    assert!(
        output_str.contains("Memory allocation: 20_971_520"),
        "Expected memory_allocation to be 20_971_520 (20MiB) from environment override, got: {}",
        output_str
    );
}

#[cfg(unix)] // requires bash and wasm-tools in PATH
#[tokio::test]
async fn canister_install_large_wasm_chunked() {
    // Generate large.wasm which is greater than 3MB
    let assets_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("assets");
    std::process::Command::new("bash")
        .current_dir(&assets_dir)
        .arg("generate_large_wasm.sh")
        .status()
        .expect("failed to run generate_large_wasm.sh");

    let ctx = TestContext::new();

    // Setup project
    let project_dir = ctx.create_project_dir("icp");

    // Use the 3MB wasm file to test chunked installation
    let wasm = ctx.make_asset("large.wasm");

    // Project manifest
    let pm = formatdoc! {r#"
        canisters:
          - name: large-canister
            build:
              steps:
                - type: script
                  command: cp {wasm} "$ICP_WASM_OUTPUT_PATH"

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};

    write_string(
        &project_dir.join("icp.yaml"), // path
        &pm,                           // contents
    )
    .expect("failed to write project manifest");

    // Start network
    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    // Build canister
    ctx.icp()
        .current_dir(&project_dir)
        .args(["build", "large-canister"])
        .assert()
        .success();

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "create",
            "large-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    // Install large canister (should use chunked installation)
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "install",
            "large-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    // Verify the installation by checking the canister status
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "status",
            "--environment",
            "random-environment",
            "large-canister",
        ])
        .assert()
        .success()
        .stdout(contains("Status: Running"));
}

#[cfg(unix)] // moc
#[tokio::test]
async fn canister_install_with_args_from_file() {
    let ctx = TestContext::new();

    // Setup project
    let project_dir = ctx.create_project_dir("icp");

    // Copy Motoko canister assets
    ctx.copy_asset_dir("echo_init_arg_canister", &project_dir);

    // Project manifest
    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            recipe:
              type: "@dfinity/motoko@v4.0.0"
              configuration:
                main: main.mo
                args: ""

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    // Create argument file with opt (42 : nat8)
    write_string(&project_dir.join("args.txt"), "(opt (42 : nat8))")
        .expect("failed to write args file");

    // Start network
    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    // Build canister
    ctx.icp()
        .current_dir(&project_dir)
        .args(["build", "my-canister"])
        .assert()
        .success();

    // Create canister
    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "create",
            "my-canister",
            "--quiet",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    // Install canister with args from file
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "install",
            "my-canister",
            "--environment",
            "random-environment",
            "--args-file",
            "args.txt",
        ])
        .assert()
        .success();

    // Verify the init arg was correctly passed by calling get()
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "my-canister",
            "get",
            "()",
        ])
        .assert()
        .success()
        .stdout(eq("(\"42\")").trim());
}

#[cfg(unix)] // moc
#[tokio::test]
async fn deploy_with_init_args_from_file_in_manifest() {
    let ctx = TestContext::new();

    // Setup project
    let project_dir = ctx.create_project_dir("icp");

    // Create canister directory
    let canister_dir = project_dir.join("my-canister");
    std::fs::create_dir(&canister_dir).expect("failed to create canister dir");

    // Copy Motoko canister source files to the canister directory
    ctx.copy_asset_dir("echo_init_arg_canister", &canister_dir);

    // Create init args file in the canister directory
    write_string(&canister_dir.join("init.txt"), "(opt (42 : nat8))")
        .expect("failed to write init args file");

    // Canister manifest with init_args referencing a file
    let cm = formatdoc! {r#"
        name: my-canister
        init_args:
          path: init.txt
          format: candid
        recipe:
          type: "@dfinity/motoko@v4.0.0"
          configuration:
            main: main.mo
            args: ""
    "#};

    write_string(&canister_dir.join("canister.yaml"), &cm)
        .expect("failed to write canister manifest");

    // Project manifest
    let pm = formatdoc! {r#"
        canisters:
          - my-canister

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    // Start network
    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    // Mint cycles
    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    // Deploy canister (should read init_args from file)
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "my-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    // Verify the init arg was correctly passed by calling get()
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "my-canister",
            "get",
            "()",
        ])
        .assert()
        .success()
        .stdout(eq("(\"42\")").trim());
}

#[cfg(unix)] // moc
#[tokio::test]
async fn deploy_with_init_args_file_bin_format() {
    let ctx = TestContext::new();

    let project_dir = ctx.create_project_dir("icp");

    let canister_dir = project_dir.join("my-canister");
    std::fs::create_dir(&canister_dir).expect("failed to create canister dir");

    ctx.copy_asset_dir("echo_init_arg_canister", &canister_dir);

    // Generate raw candid binary for (opt 42 : opt nat8) inline
    // Equivalent to: didc encode '(opt 42 : opt nat8)'
    let candid_bytes = hex::decode("4449444c016e7b0100012a").unwrap();
    std::fs::write(canister_dir.join("args.bin").as_std_path(), &candid_bytes)
        .expect("failed to write binary init args file");

    let cm = formatdoc! {r#"
        name: my-canister
        init_args:
          path: args.bin
          format: bin
        recipe:
          type: "@dfinity/motoko@v4.0.0"
          configuration:
            main: main.mo
            args: ""
    "#};

    write_string(&canister_dir.join("canister.yaml"), &cm)
        .expect("failed to write canister manifest");

    let pm = formatdoc! {r#"
        canisters:
          - my-canister

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "my-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "my-canister",
            "get",
            "()",
        ])
        .assert()
        .success()
        .stdout(eq("(\"42\")").trim());
}

#[cfg(unix)] // moc
#[tokio::test]
async fn deploy_with_init_args_file_idl_format() {
    let ctx = TestContext::new();

    let project_dir = ctx.create_project_dir("icp");

    let canister_dir = project_dir.join("my-canister");
    std::fs::create_dir(&canister_dir).expect("failed to create canister dir");

    ctx.copy_asset_dir("echo_init_arg_canister", &canister_dir);

    write_string(&canister_dir.join("args.candid"), "(opt (42 : nat8))")
        .expect("failed to write candid init args file");

    let cm = formatdoc! {r#"
        name: my-canister
        init_args:
          path: args.candid
          format: candid
        recipe:
          type: "@dfinity/motoko@v4.0.0"
          configuration:
            main: main.mo
            args: ""
    "#};

    write_string(&canister_dir.join("canister.yaml"), &cm)
        .expect("failed to write canister manifest");

    let pm = formatdoc! {r#"
        canisters:
          - my-canister

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "my-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "my-canister",
            "get",
            "()",
        ])
        .assert()
        .success()
        .stdout(eq("(\"42\")").trim());
}

#[cfg(unix)] // moc
#[tokio::test]
async fn canister_install_upgrade_rejects_incompatible_candid() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");

    // Write mops.toml for the Motoko toolchain
    write_string(
        &project_dir.join("mops.toml"),
        indoc! {r#"
            [dependencies]
            base = "0.16.0"

            [toolchain]
            moc = "0.16.3"
        "#},
    )
    .expect("failed to write mops.toml");

    // Initial version: greet takes Text
    write_string(
        &project_dir.join("main.mo"),
        indoc! {"
            persistent actor {
                public query func greet(name : Text) : async Text {
                    return \"Hello, \" # name # \"!\";
                };
            };
        "},
    )
    .expect("failed to write main.mo");

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            recipe:
              type: "@dfinity/motoko@v4.0.0"
              configuration:
                main: main.mo
                args: ""

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};
    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    // Start network and install initial version
    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");
    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    ctx.icp()
        .current_dir(&project_dir)
        .args(["build", "my-canister"])
        .assert()
        .success();

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "create",
            "my-canister",
            "--quiet",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "install",
            "my-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    // Verify initial version works
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "my-canister",
            "greet",
            "(\"world\")",
        ])
        .assert()
        .success()
        .stdout(eq("(\"Hello, world!\")").trim());

    // Breaking change: greet now takes Nat instead of Text
    write_string(
        &project_dir.join("main.mo"),
        indoc! {"
            import Nat \"mo:base/Nat\";

            persistent actor {
                public query func greet(n : Nat) : async Text {
                    return \"Hello, \" # Nat.toText(n) # \"!\";
                };
            };
        "},
    )
    .expect("failed to write updated main.mo");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["build", "my-canister"])
        .assert()
        .success();

    // Upgrade via canister install should fail with candid incompatibility error
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "install",
            "my-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .failure()
        .stderr(contains("Candid interface compatibility check failed"));

    // Upgrade with --yes should succeed
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "install",
            "my-canister",
            "--environment",
            "random-environment",
            "--yes",
        ])
        .assert()
        .success();

    // Verify updated version works
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "my-canister",
            "greet",
            "(42)",
        ])
        .assert()
        .success()
        .stdout(eq("(\"Hello, 42!\")").trim());
}

#[tokio::test]
async fn canister_install_through_proxy() {
    let ctx = TestContext::new();

    let project_dir = ctx.create_project_dir("icp");

    let wasm = ctx.make_asset("example_icp_mo.wasm");

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{wasm}' "$ICP_WASM_OUTPUT_PATH"

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    let proxy_cid = ctx.get_proxy_cid(&project_dir, "random-network");

    // Build canister
    ctx.icp()
        .current_dir(&project_dir)
        .args(["build", "my-canister"])
        .assert()
        .success();

    // Create canister through proxy
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "create",
            "my-canister",
            "--environment",
            "random-environment",
            "--proxy",
            &proxy_cid,
        ])
        .assert()
        .success();

    // Install canister through proxy
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "install",
            "my-canister",
            "--environment",
            "random-environment",
            "--proxy",
            &proxy_cid,
        ])
        .assert()
        .success();

    // Verify canister works
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "my-canister",
            "greet",
            "(\"test\")",
            "--proxy",
            &proxy_cid,
        ])
        .assert()
        .success()
        .stdout(eq("(\"Hello, test!\")").trim());
}

/// `--wasm-memory-persistence keep` preserves a Motoko EOP canister's heap state
/// across an upgrade, while `replace` discards it (only `stable`/persistent data in
/// stable memory would survive, and a plain `var` lives in main memory).
///
/// Motoko enables enhanced orthogonal persistence (EOP) by default since moc 0.15.0,
/// so a `persistent actor` built with moc 0.16.3 produces an EOP canister.
#[cfg(unix)] // moc
#[tokio::test]
async fn canister_install_wasm_memory_persistence_keep_and_replace() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");

    // Motoko toolchain.
    write_string(
        &project_dir.join("mops.toml"),
        indoc! {r#"
            [toolchain]
            moc = "0.16.3"
        "#},
    )
    .expect("failed to write mops.toml");

    // A counter whose state lives in main (Wasm) memory: `count` is a plain heap `var`,
    // preserved across upgrades only while main memory is kept.
    write_string(
        &project_dir.join("main.mo"),
        indoc! {"
            persistent actor {
                var count : Nat = 0;

                public func inc() : async Nat {
                    count += 1;
                    count;
                };

                public query func get() : async Nat {
                    count;
                };
            };
        "},
    )
    .expect("failed to write main.mo");

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            recipe:
              type: "@dfinity/motoko@v4.0.0"
              configuration:
                main: main.mo
                args: ""

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};
    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");
    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    ctx.icp()
        .current_dir(&project_dir)
        .args(["build", "my-canister"])
        .assert()
        .success();

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "create",
            "my-canister",
            "--quiet",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "install",
            "my-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    // Build up some heap state: count -> 3.
    for _ in 0..3 {
        ctx.icp()
            .current_dir(&project_dir)
            .args([
                "canister",
                "call",
                "--environment",
                "random-environment",
                "my-canister",
                "inc",
                "()",
            ])
            .assert()
            .success();
    }
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "my-canister",
            "get",
            "()",
        ])
        .assert()
        .success()
        .stdout(eq("(3 : nat)").trim());

    // Upgrade keeping main memory: heap state survives (no --yes needed; keep is the safe
    // default and triggers no confirmation, and the Candid interface is unchanged).
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "install",
            "my-canister",
            "--mode",
            "upgrade",
            "--wasm-memory-persistence",
            "keep",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "my-canister",
            "get",
            "()",
        ])
        .assert()
        .success()
        .stdout(eq("(3 : nat)").trim());

    // `replace` is dangerous and requires confirmation. In a non-interactive context (as
    // here, with no TTY) it must refuse cleanly rather than erroring on the prompt, and it
    // must not touch the canister's state.
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "install",
            "my-canister",
            "--mode",
            "upgrade",
            "--wasm-memory-persistence",
            "replace",
            "--environment",
            "random-environment",
        ])
        .assert()
        .failure()
        .stderr(contains("Use --yes to proceed"));
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "my-canister",
            "get",
            "()",
        ])
        .assert()
        .success()
        .stdout(eq("(3 : nat)").trim());

    // Upgrade replacing main memory: heap state is discarded, counter resets to 0.
    // --yes bypasses the confirmation.
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "install",
            "my-canister",
            "--mode",
            "upgrade",
            "--wasm-memory-persistence",
            "replace",
            "--yes",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "my-canister",
            "get",
            "()",
        ])
        .assert()
        .success()
        .stdout(eq("(0 : nat)").trim());
}

/// `--wasm-memory-persistence` is rejected unless used with `--mode upgrade` on an EOP
/// canister. The vendored `example_icp_mo.wasm` is a classic (non-EOP) Motoko canister,
/// which lets us exercise both guardrails without building from source.
#[tokio::test]
async fn canister_install_wasm_memory_persistence_rejected_for_non_eop() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");

    let wasm = ctx.make_asset("example_icp_mo.wasm");

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{wasm}' "$ICP_WASM_OUTPUT_PATH"

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};
    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");
    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    ctx.icp()
        .current_dir(&project_dir)
        .args(["build", "my-canister"])
        .assert()
        .success();

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "create",
            "my-canister",
            "--quiet",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "install",
            "my-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    // Default mode is `auto`, which is ambiguous for this flag -> rejected.
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "install",
            "my-canister",
            "--wasm-memory-persistence",
            "keep",
            "--environment",
            "random-environment",
        ])
        .assert()
        .failure()
        .stderr(contains("can only be used with `--mode upgrade`"));

    // Explicit non-upgrade mode is also rejected.
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "install",
            "my-canister",
            "--mode",
            "install",
            "--wasm-memory-persistence",
            "keep",
            "--environment",
            "random-environment",
        ])
        .assert()
        .failure()
        .stderr(contains("can only be used with `--mode upgrade`"));

    // Correct mode, but the target is not an EOP canister -> rejected.
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "install",
            "my-canister",
            "--mode",
            "upgrade",
            "--wasm-memory-persistence",
            "keep",
            "--environment",
            "random-environment",
        ])
        .assert()
        .failure()
        .stderr(contains("not an EOP canister"));
}
