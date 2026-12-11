use indoc::{formatdoc, indoc};
use predicates::{
    ord::eq,
    prelude::PredicateBooleanExt,
    str::{PredicateStrExt, contains},
};
use test_tag::tag;

use crate::common::{
    ENVIRONMENT_DOCKER_ENGINE, ENVIRONMENT_RANDOM_PORT, NETWORK_DOCKER_ENGINE, NETWORK_RANDOM_PORT,
    TestContext, build_sync_plugin_example, clients,
};
use icp_project::{
    fs::{create_dir_all, read_to_string, write_string},
    prelude::*,
    store_id::IdMapping,
};

mod common;

#[test]
fn deploy_empty() {
    let ctx = TestContext::new();

    // Setup project
    let project_dir = ctx.create_project_dir("icp");

    // Project manifest
    let pm = indoc! {r#"
        canisters:
            - canisters/*
    "#};

    write_string(
        &project_dir.join("icp.yaml"), // path
        pm,                            // contents
    )
    .expect("failed to write project manifest");

    // Deploy project
    ctx.icp()
        .current_dir(&project_dir)
        .args(["deploy"])
        .assert()
        .success();
}

#[test]
fn deploy_canister_not_found() {
    let ctx = TestContext::new();

    // Setup project
    let project_dir = ctx.create_project_dir("icp");

    // Project manifest
    let pm = indoc! {r#"
        canisters:
            - canisters/*
    "#};

    write_string(
        &project_dir.join("icp.yaml"), // path
        pm,                            // contents
    )
    .expect("failed to write project manifest");

    // Deploy project
    ctx.icp()
        .current_dir(&project_dir)
        .args(["deploy", "my-canister"])
        .assert()
        .failure()
        .stderr(contains("Error: project does not contain a canister named 'my-canister'").trim());
}

#[tokio::test]
async fn deploy() {
    let ctx = TestContext::new();

    // Setup project
    let project_dir = ctx.create_project_dir("icp");

    // Use vendored WASM
    let wasm = ctx.make_asset("example_icp_mo.wasm");

    // The build step records the environment deploy built it for
    let recorded = project_dir.join("environment.txt");

    // Project manifest
    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  commands:
                    - echo "$ICP_CLI_ENVIRONMENT" > '{recorded}'
                    - cp '{wasm}' "$ICP_WASM_OUTPUT_PATH"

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

    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    // Deploy project
    ctx.icp()
        .current_dir(&project_dir)
        .args(["deploy", "--environment", "random-environment"])
        .assert()
        .success();

    // The deployed environment reached the build step
    assert_eq!(
        read_to_string(&recorded).expect("failed to read recorded environment"),
        "random-environment\n"
    );

    // Query canister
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

/// `deploy --no-create` must refuse to create canisters that do not yet exist,
/// failing with a message that names the missing canisters.
#[tokio::test]
async fn deploy_no_create_fails_when_canister_missing() {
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

    // The canister was never created, so --no-create must error instead of creating it.
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "--environment",
            "random-environment",
            "--no-create",
        ])
        .assert()
        .failure()
        // The error prints without a `Creating canisters:` header in front of it.
        .stderr(
            contains(
                "`--no-create` was specified but the following canisters do not exist: my-canister",
            )
            .and(contains("Creating canisters:").not()),
        );
}

/// The `--no-create` refusal is decided from the local id store, so it reads
/// the same whether or not the network is reachable: with the network never
/// started, the deploy still names the missing canisters rather than failing to
/// reach the replica.
#[test]
fn deploy_no_create_fails_when_canister_missing_without_network() {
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

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "--environment",
            "random-environment",
            "--no-create",
        ])
        .assert()
        .failure()
        .stderr(contains(
            "`--no-create` was specified but the following canisters do not exist: my-canister",
        ));
}

/// `deploy --no-create` succeeds when the canister already exists: it skips
/// creation and proceeds to install as normal.
#[tokio::test]
async fn deploy_no_create_succeeds_when_canister_exists() {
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

    // First deploy creates the canister, so it prints the `Creating canisters:` header.
    ctx.icp()
        .current_dir(&project_dir)
        .args(["deploy", "--environment", "random-environment"])
        .assert()
        .success()
        .stderr(contains("Creating canisters:"));

    // With the canister already created, --no-create has nothing to reject and succeeds.
    // Nothing is created, so it reports the canisters exist without a `Creating canisters:` header.
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "--environment",
            "random-environment",
            "--no-create",
        ])
        .assert()
        .success()
        .stderr(contains("All canisters already exist").and(contains("Creating canisters:").not()));

    // Confirm the canister is installed and callable.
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

/// `--no-create` conflicts with the creation-only flags (`--subnet`, `--engine`,
/// `--cycles`) at the clap level, so no network setup is needed. The defaulted
/// `--cycles` only conflicts when passed explicitly, which is what this exercises.
#[tokio::test]
async fn deploy_no_create_conflicts_with_creation_flags() {
    let ctx = TestContext::new();

    ctx.icp()
        .args(["deploy", "--no-create", "--cycles", "5t"])
        .assert()
        .failure()
        .stderr(contains("--no-create").and(contains("--cycles")));

    ctx.icp()
        .args(["deploy", "--no-create", "--subnet", "aaaaa-aa"])
        .assert()
        .failure()
        .stderr(contains("--no-create").and(contains("--subnet")));

    ctx.icp()
        .args(["deploy", "--no-create", "--engine", "my-engine"])
        .assert()
        .failure()
        .stderr(contains("--no-create").and(contains("--engine")));
}

/// A workspace declares its customizations once, at its root, and addresses a
/// member's canister by its project path. Under `--customize`, a path that names
/// no member is a typo, so it fails outright — before the build, and with
/// `--yes` too, which suppresses confirmations rather than these answers.
/// Without the flag the file is inert, so the same typo is no obstacle.
#[tokio::test]
async fn deploy_rejects_unknown_customize_canister() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm = ctx.make_asset("example_icp_mo.wasm");

    let build_step = formatdoc! {r#"
        build:
              steps:
                - type: script
                  command: cp '{wasm}' "$ICP_WASM_OUTPUT_PATH"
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

            {NETWORK_RANDOM_PORT}
            {ENVIRONMENT_RANDOM_PORT}
        "#},
    )
    .expect("failed to write project manifest");

    write_string(
        &project_dir.join("icp_customize.yaml"),
        indoc! {r#"
            variables:
              - name: admin
                description: "Administrator"
                type: "principal"
                targets:
                  - canister: services/open_crm:backend
                    field_path: ".admin"
        "#},
    )
    .expect("failed to write customize manifest");

    for invocation in [
        vec!["deploy", "--customize"],
        vec!["deploy", "--customize", "--yes"],
    ] {
        ctx.icp()
            .current_dir(&project_dir)
            .args(&invocation)
            .assert()
            .failure()
            .stderr(
                contains("services/open_crm:backend")
                    .and(contains("not part of this workspace"))
                    .and(contains("services/open-crm:backend")),
            );
    }

    // Without `--customize` the file is never read, so the bad reference in it
    // cannot be what stops the deploy. (It still fails, for want of a network.)
    ctx.icp()
        .current_dir(&project_dir)
        .args(["deploy"])
        .assert()
        .failure()
        .stderr(contains("not part of this workspace").not());
}

/// `--customize` asks for prompts a project without an `icp_customize.yaml`
/// cannot offer. Deploying anyway would quietly ignore the flag.
#[tokio::test]
async fn deploy_customize_without_a_customize_file_fails() {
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

    ctx.icp()
        .current_dir(&project_dir)
        .args(["deploy", "--customize"])
        .assert()
        .failure()
        .stderr(contains("--customize").and(contains("icp_customize.yaml")));
}

/// Customization is opt-in: a plain `icp deploy` installs with the manifest's
/// `init_args` as written and never reaches a prompt — which it could not answer
/// here anyway, so a successful deploy is itself the evidence none fired.
#[cfg(unix)] // moc
#[tokio::test]
async fn deploy_without_customize_flag_uses_manifest_init_args() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");

    ctx.copy_asset_dir("echo_init_arg_canister", &project_dir);

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            init_args: "(opt (7 : nat8))"
            recipe:
              type: "@dfinity/motoko@v4.0.0"
              configuration:
                main: main.mo
                args: ""

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};
    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    write_string(
        &project_dir.join("icp_customize.yaml"),
        indoc! {r#"
            variables:
              - name: initial_value
                description: "Initial value"
                type: "opt nat8"
                targets:
                  - canister: my-canister
                    field_path: "0"
        "#},
    )
    .expect("failed to write customize manifest");

    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    ctx.icp()
        .current_dir(&project_dir)
        .args(["deploy", "--environment", "random-environment"])
        .assert()
        .success();

    // The manifest's 7 survived: nothing was substituted into it.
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
        .stdout(eq("(\"7\")").trim());
}

/// `--args` replaces a canister's init args outright, so an init-arg option has
/// nothing left to customize and must not be asked about — its answer would be
/// thrown away. The deploy succeeding is the evidence: no prompt could be
/// answered here, so reaching one would fail it.
#[cfg(unix)] // moc
#[tokio::test]
async fn deploy_customize_skips_init_arg_targets_when_args_are_given() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");

    ctx.copy_asset_dir("echo_init_arg_canister", &project_dir);

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            init_args: "(opt (7 : nat8))"
            recipe:
              type: "@dfinity/motoko@v4.0.0"
              configuration:
                main: main.mo
                args: ""

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};
    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    write_string(
        &project_dir.join("icp_customize.yaml"),
        indoc! {r#"
            variables:
              - name: initial_value
                description: "Initial value"
                type: "opt nat8"
                targets:
                  - canister: my-canister
                    field_path: "0"
        "#},
    )
    .expect("failed to write customize manifest");

    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "--customize",
            "--environment",
            "random-environment",
            "my-canister",
            "--args",
            "(opt (9 : nat8))",
        ])
        .assert()
        .success();

    // The command line's 9, neither the manifest's 7 nor an answer.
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
        .stdout(eq("(\"9\")").trim());
}

/// An `env` option is planned like any other and reaches the prompt, which names
/// the variable it is asking about. There being no terminal to ask on is a
/// failure, not a licence to fall back on the manifest's value — the point of the
/// flag is that the deployed value is the answered one.
///
/// The variable is deliberately absent from the canister's settings: an
/// environment variable needs no placeholder in the manifest to be customizable,
/// unlike an init argument field, which has to exist to be substituted into.
#[tokio::test]
async fn deploy_customize_prompts_for_an_undeclared_environment_variable() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm = ctx.make_asset("example_icp_mo.wasm");

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            settings:
              environment_variables:
                LOG_LEVEL: "debug"
            build:
              steps:
                - type: script
                  command: cp '{wasm}' "$ICP_WASM_OUTPUT_PATH"

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};
    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    write_string(
        &project_dir.join("icp_customize.yaml"),
        indoc! {r#"
            variables:
              - name: api_endpoint
                description: "Upstream API base URL"
                targets:
                  - canister: my-canister
                    env: API_ENDPOINT
        "#},
    )
    .expect("failed to write customize manifest");

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "--customize",
            "--environment",
            "random-environment",
        ])
        .assert()
        .failure()
        .stderr(
            // The description is printed before the prompt, and the failure
            // names what was being asked for.
            contains("Upstream API base URL")
                .and(contains("environment variable \"API_ENDPOINT\""))
                .and(contains("my-canister")),
        );
}

/// One variable written into places of different kinds, across two canisters:
/// an init argument field of one and an environment variable of the other. It
/// is asked once, so the question has to carry every destination with it — which
/// the failure to read an answer is what shows, there being no terminal here to
/// answer it.
#[cfg(unix)] // moc
#[tokio::test]
async fn deploy_customize_asks_once_for_a_variable_written_to_several_places() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm = ctx.make_asset("example_icp_mo.wasm");

    ctx.copy_asset_dir("echo_init_arg_canister", &project_dir);

    let pm = formatdoc! {r#"
        canisters:
          - name: backend
            init_args: "(opt (7 : nat8))"
            recipe:
              type: "@dfinity/motoko@v4.0.0"
              configuration:
                main: main.mo
                args: ""
          - name: frontend
            build:
              steps:
                - type: script
                  command: cp '{wasm}' "$ICP_WASM_OUTPUT_PATH"

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};
    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    write_string(
        &project_dir.join("icp_customize.yaml"),
        indoc! {r#"
            variables:
              - name: initial_value
                description: "Initial value"
                type: "nat8"
                targets:
                  - canister: backend
                    field_path: "0"
                  - canister: frontend
                    env: INITIAL_VALUE
        "#},
    )
    .expect("failed to write customize manifest");

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "--customize",
            "--environment",
            "random-environment",
        ])
        .assert()
        .failure()
        .stderr(
            contains("Initial value")
                .and(contains("\"initial_value\""))
                .and(contains("field path \"0\" of canister \"backend\""))
                .and(contains(
                    "environment variable \"INITIAL_VALUE\" of canister \"frontend\"",
                )),
        );
}

/// `--engine` stands in for `--subnet`, so the two cannot be combined, nor can
/// either be combined with `--proxy`.
#[tokio::test]
async fn deploy_engine_conflicts_with_subnet_and_proxy() {
    let ctx = TestContext::new();

    ctx.icp()
        .args(["deploy", "--engine", "my-engine", "--subnet", "aaaaa-aa"])
        .assert()
        .failure()
        .stderr(contains("--engine").and(contains("--subnet")));

    ctx.icp()
        .args(["deploy", "--engine", "my-engine", "--proxy", "aaaaa-aa"])
        .assert()
        .failure()
        .stderr(contains("--engine").and(contains("--proxy")));
}

#[tokio::test]
async fn deploy_twice_should_succeed() {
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

    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    // Deploy project (first time)
    ctx.icp()
        .current_dir(&project_dir)
        .args(["deploy", "--environment", "random-environment"])
        .assert()
        .success();

    // Deploy project (second time)
    ctx.icp()
        .current_dir(&project_dir)
        .args(["deploy", "--environment", "random-environment"])
        .assert()
        .success();

    // Query canister
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "my-canister",
            "greet",
            "(\"test\")",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success()
        .stdout(eq("(\"Hello, test!\")").trim());
}

/// A redeploy whose wasm has not changed leaves the canister alone: an upgrade
/// would stop it, reinstall the identical module and start it again, taking it
/// out of service for nothing. The notice is the observable part — the skip
/// itself is the absence of a stop.
#[tokio::test]
async fn deploy_twice_leaves_an_unchanged_canister_running() {
    let ctx = TestContext::new();

    let project_dir = ctx.create_project_dir("icp");

    // A fixed vendored wasm, so the second build produces identical bytes.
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

    // First deploy installs into an empty canister, so there is nothing to skip.
    ctx.icp()
        .current_dir(&project_dir)
        .args(["deploy", "--environment", "random-environment"])
        .assert()
        .success()
        .stderr(contains("Already up to date").not());

    // Second deploy finds the same module already installed.
    ctx.icp()
        .current_dir(&project_dir)
        .args(["deploy", "--environment", "random-environment"])
        .assert()
        .success()
        .stderr(contains("Already up to date: my-canister"));

    // The canister still answers, having never been stopped.
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "my-canister",
            "greet",
            "(\"test\")",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success()
        .stdout(eq("(\"Hello, test!\")").trim());
}

/// `--mode upgrade` is an instruction rather than a guess, so it reinstalls an
/// unchanged module instead of skipping it. This is the escape hatch for a
/// canister whose `post_upgrade` needs to run again.
#[tokio::test]
async fn deploy_mode_upgrade_reinstalls_an_unchanged_canister() {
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
        .args(["deploy", "--environment", "random-environment"])
        .assert()
        .success();

    // Same wasm, but the mode was named: the upgrade happens.
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "--mode",
            "upgrade",
            "--yes",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success()
        .stderr(contains("Already up to date").not());
}

/// Arguments named with `--args` are an instruction too, even an empty `()`
/// that a manifest's `init_args` would be skipped with: the upgrade happens.
#[tokio::test]
async fn deploy_with_empty_args_upgrades_an_unchanged_canister() {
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
        .args(["deploy", "--environment", "random-environment"])
        .assert()
        .success();

    // Same wasm and empty args, but the args were named: the upgrade happens.
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "my-canister",
            "--args",
            "()",
            "--yes",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success()
        .stderr(contains("Already up to date").not());
}

/// Manifest arguments do not force an install. What a running canister was
/// actually given is unknowable from here — the deploy that installed it may
/// have run on another machine — so `init_args` and `upgrade_args` say what to
/// pass, never whether to pass it.
#[cfg(unix)] // moc
#[tokio::test]
async fn deploy_twice_skips_an_unchanged_canister_that_takes_manifest_args() {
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

    // Declaring `upgrade_args` no longer keeps the upgrade alive: the wasm is
    // the same, so the canister is left running and 77 is never delivered.
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "my-canister",
            "--yes",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success()
        .stderr(contains("Already up to date: my-canister"));

    // `--mode upgrade` is the way to ask for them, and does deliver them.
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "my-canister",
            "--yes",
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
}

/// Arguments typed on the command line imply `--mode upgrade`: an unchanged
/// wasm is installed anyway rather than silently dropping them.
#[cfg(unix)] // moc
#[tokio::test]
async fn deploy_with_args_installs_an_unchanged_canister() {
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

    // Installs with the manifest's 1.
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

    // The wasm has not changed, but 2 was typed here and must not be dropped.
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "my-canister",
            "--yes",
            "--args",
            "(opt 2 : opt nat8)",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success()
        .stderr(contains("Already up to date").not());

    // `lastArg` is transient, so a 2 here means the upgrade ran and handed the
    // typed args back to the class body. A skip would have left 1.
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
        .stdout(eq("(\"2\")").trim());
}

/// The ordinary case still upgrades: a wasm that actually changed is installed.
#[cfg(unix)] // moc
#[tokio::test]
async fn deploy_installs_when_the_wasm_changes() {
    let ctx = TestContext::new();

    let project_dir = ctx.create_project_dir("icp");
    // Brought in for its `mops.toml`; `main.mo` is replaced below.
    ctx.copy_asset_dir("echo_install_arg_canister", &project_dir);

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

    let main_mo = project_dir.join("main.mo");
    write_string(
        &main_mo,
        indoc! {r#"
            persistent actor {
                public query func get() : async Text { "before" };
            };
        "#},
    )
    .expect("failed to write main.mo");

    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    ctx.icp()
        .current_dir(&project_dir)
        .args(["deploy", "--environment", "random-environment"])
        .assert()
        .success();

    // Change the source, so the build produces a different module.
    write_string(
        &main_mo,
        indoc! {r#"
            persistent actor {
                public query func get() : async Text { "after" };
            };
        "#},
    )
    .expect("failed to rewrite main.mo");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["deploy", "--yes", "--environment", "random-environment"])
        .assert()
        .success()
        .stderr(contains("Already up to date").not());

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
        .stdout(eq("(\"after\")").trim());
}

/// A canister left alone is reported even when a different canister's install
/// fails. The whole point of the notice is the run where nobody saw the task
/// widgets, and a failing deploy is not a reason to leave the untouched
/// canister unaccounted for.
#[tokio::test]
async fn deploy_reports_an_unchanged_canister_when_another_install_fails() {
    let ctx = TestContext::new();

    let project_dir = ctx.create_project_dir("icp");
    let wasm = ctx.make_asset("example_icp_mo.wasm");

    // `broken` builds bytes that are not a wasm module, so its install fails
    // every time while `good` installs, and then stays unchanged.
    let pm = formatdoc! {r#"
        canisters:
          - name: good
            build:
              steps:
                - type: script
                  command: cp '{wasm}' "$ICP_WASM_OUTPUT_PATH"
          - name: broken
            build:
              steps:
                - type: script
                  command: printf 'not a wasm module' > "$ICP_WASM_OUTPUT_PATH"

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    // First deploy: `good` installs, `broken` fails. `--yes` skips the candid
    // compatibility check, which has no interface to read from the bad module.
    ctx.icp()
        .current_dir(&project_dir)
        .args(["deploy", "--yes", "--environment", "random-environment"])
        .assert()
        .failure();

    // Second deploy: `good` is now unchanged and is skipped, `broken` fails
    // again. The deploy still fails, and still says what it left alone.
    ctx.icp()
        .current_dir(&project_dir)
        .args(["deploy", "--yes", "--environment", "random-environment"])
        .assert()
        .failure()
        .stderr(contains("Already up to date: good"));
}

/// Verifies that `deploy --subnet <id>` routes the canister to the requested subnet.
///
/// The network is configured with multiple application subnets so the placement is an actual
/// choice: if `--subnet` were ignored (and a subnet picked by default instead), the canister
/// could land on a different one and the assertion would fail.
#[tokio::test]
async fn deploy_routes_canister_to_requested_subnet() {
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

        networks:
          - name: random-network
            mode: managed
            gateway:
              port: 0
            subnets: [application, application]
        {ENVIRONMENT_RANDOM_PORT}
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    let subnet_id = ctx.application_subnet_id().await;

    let icp_client = clients::icp(&ctx, &project_dir, Some("random-environment".to_string()));
    icp_client.mint_cycles(10 * TRILLION);

    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "my-canister",
            "--subnet",
            &subnet_id,
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    // The canister must end up on exactly the subnet we requested.
    let actual_subnet = clients::registry(&ctx)
        .get_subnet_for_canister(icp_client.get_canister_id("my-canister"))
        .await;
    assert_eq!(
        actual_subnet.to_string(),
        subnet_id,
        "canister should be deployed on the requested subnet"
    );
}

#[tokio::test]
async fn canister_create_colocates_canisters() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");

    let pm = formatdoc! {r#"
        canisters:
          - name: canister-a
            build:
              steps:
                - type: script
                  command: touch "$ICP_WASM_OUTPUT_PATH"
          - name: canister-b
            build:
              steps:
                - type: script
                  command: touch "$ICP_WASM_OUTPUT_PATH"

          - name: canister-c
            build:
              steps:
                - type: script
                  command: touch "$ICP_WASM_OUTPUT_PATH"

          - name: canister-d
            build:
              steps:
                - type: script
                  command: touch "$ICP_WASM_OUTPUT_PATH"

          - name: canister-e
            build:
              steps:
                - type: script
                  command: touch "$ICP_WASM_OUTPUT_PATH"

          - name: canister-f
            build:
              steps:
                - type: script
                  command: touch "$ICP_WASM_OUTPUT_PATH"
        networks:
          - name: random-network
            mode: managed
            gateway:
                port: 0
            subnets: [application, application, application]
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

    // Deploy first three canisters
    let icp_client = clients::icp(&ctx, &project_dir, Some("random-environment".to_string()));
    icp_client.mint_cycles(20 * TRILLION);
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "canister-a",
            "canister-b",
            "canister-c",
            "--environment",
            "random-environment",
        ])
        .assert()
        .failure(); // no valid wasm - should fail but still creates canisters

    let registry = clients::registry(&ctx);

    let subnet_a = registry
        .get_subnet_for_canister(icp_client.get_canister_id("canister-a"))
        .await;

    let subnet_b = registry
        .get_subnet_for_canister(icp_client.get_canister_id("canister-b"))
        .await;

    let subnet_c = registry
        .get_subnet_for_canister(icp_client.get_canister_id("canister-c"))
        .await;

    assert_eq!(
        subnet_a, subnet_b,
        "Canister A and B should be on the same subnet"
    );
    assert_eq!(
        subnet_a, subnet_c,
        "Canister B and C should be on the same subnet"
    );

    // Deploy remaining canisters
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "canister-d",
            "canister-e",
            "canister-f",
            "--environment",
            "random-environment",
        ])
        .assert()
        .failure(); // no valid wasm - should fail but still creates canisters

    let subnet_d = registry
        .get_subnet_for_canister(icp_client.get_canister_id("canister-d"))
        .await;

    let subnet_e = registry
        .get_subnet_for_canister(icp_client.get_canister_id("canister-e"))
        .await;

    let subnet_f = registry
        .get_subnet_for_canister(icp_client.get_canister_id("canister-f"))
        .await;

    assert_eq!(
        subnet_a, subnet_d,
        "Canister D should be on the same subnet as canister A"
    );
    assert_eq!(
        subnet_a, subnet_e,
        "Canister E should be on the same subnet as canister A"
    );
    assert_eq!(
        subnet_a, subnet_f,
        "Canister F should be on the same subnet as canister A"
    );
}

#[tokio::test]
async fn deploy_prints_canister_urls() {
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

    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    // Deploy project and verify Candid UI URLs are printed
    // The example_icp_mo.wasm doesn't have http_request, so it should show Candid UI
    ctx.icp()
        .current_dir(&project_dir)
        .args(["deploy", "--environment", "random-environment"])
        .assert()
        .success()
        .stdout(contains("Deployed canisters:"))
        .stdout(contains("Backends (Candid UI):"))
        .stdout(contains("my-canister:"))
        .stdout(contains(".localhost:"))
        .stdout(contains("?id="));
}

#[tokio::test]
async fn deploy_prints_friendly_url_for_asset_canister() {
    let ctx = TestContext::new();

    // Setup project
    let project_dir = ctx.create_project_dir("icp");

    // Project manifest with a pre-built asset canister
    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: pre-built
                  url: https://github.com/dfinity/sdk/raw/refs/tags/0.27.0/src/distributed/assetstorage.wasm.gz
                  sha256: 865eb25df5a6d857147e078bb33c727797957247f7af2635846d65c5397b36a6

        {NETWORK_RANDOM_PORT}
        {ENVIRONMENT_RANDOM_PORT}
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    // Start network
    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    // Deploy and check that the friendly URL is printed (not the Candid UI form)
    ctx.icp()
        .current_dir(&project_dir)
        .args(["deploy", "--environment", "random-environment"])
        .assert()
        .success()
        .stdout(contains("Deployed canisters:"))
        .stdout(contains("Frontends (serving http_request):"))
        .stdout(contains(
            "my-canister: http://my-canister.random-environment.localhost:",
        ));
}

/// The probe classifies a canister by the *presence* of an `http_request`
/// method, not by whether it conforms to the HTTP gateway protocol. A canister
/// exposing a dummy `http_request` — here a zero-arg Motoko query that bears no
/// resemblance to a real request handler — must still get a frontend URL. This
/// is the false-positive-tolerant behavior, and it exercises the "call replied"
/// branch of the probe (the empty argument decodes fine against a no-arg method).
#[cfg(unix)] // moc
#[tokio::test]
async fn deploy_prints_frontend_url_for_canister_with_dummy_http_request() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");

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

    // A dummy `http_request`: takes no arguments and returns text. It does not
    // implement the gateway protocol at all — it only needs to *exist*.
    write_string(
        &project_dir.join("main.mo"),
        indoc! {r#"
            persistent actor {
                public query func http_request() : async Text {
                    return "ok";
                };
            };
        "#},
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

    // The dummy `http_request` is enough to earn a frontend URL, not Candid UI.
    ctx.icp()
        .current_dir(&project_dir)
        .args(["deploy", "--environment", "random-environment"])
        .assert()
        .success()
        .stdout(contains("Frontends (serving http_request):"))
        .stdout(contains(
            "my-canister: http://my-canister.random-environment.localhost:",
        ));
}

#[cfg(unix)] // moc
#[tokio::test]
async fn deploy_upgrade_rejects_incompatible_candid() {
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

    // Start network and deploy initial version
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

    // Deploy upgrade should fail with candid incompatibility error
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
        .stderr(contains("Candid interface compatibility check failed"));

    // Deploy with --yes should succeed
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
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

#[tag(docker)]
#[tokio::test]
async fn deploy_cloud_engine() {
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

        {NETWORK_DOCKER_ENGINE}
        {ENVIRONMENT_DOCKER_ENGINE}
    "#};

    write_string(&project_dir.join("icp.yaml"), &pm).expect("failed to write project manifest");

    ctx.docker_pull_engine_network();
    let _guard = ctx
        .start_network_in(&project_dir, "docker-engine-network")
        .await;
    ctx.ping_until_healthy(&project_dir, "docker-engine-network");

    // Find the CloudEngine subnet by querying the topology endpoint
    // TODO replace with a subnet selection parameter once we have one
    let cloud_engine_subnet_id = ctx.cloud_engine_subnet_id().await;

    // Deploy to the CloudEngine subnet
    // Only the admin can do this. In local envs, the admin is the anonymous principal
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "--subnet",
            &cloud_engine_subnet_id,
            "--environment",
            "docker-engine-environment",
        ])
        .assert()
        .success();

    // Query canister to verify it works
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "docker-engine-environment",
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
async fn deploy_with_inline_args_candid() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");

    ctx.copy_asset_dir("echo_init_arg_canister", &project_dir);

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
        .args([
            "deploy",
            "my-canister",
            "--environment",
            "random-environment",
            "--args",
            "(opt (42 : nat8))",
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
async fn deploy_with_args_overrides_manifest_init_args() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");

    ctx.copy_asset_dir("echo_init_arg_canister", &project_dir);

    // Manifest sets init_args to 7; CLI --args should override it with 42
    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            init_args: "(opt (7 : nat8))"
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
        .args([
            "deploy",
            "my-canister",
            "--environment",
            "random-environment",
            "--args",
            "(opt (42 : nat8))",
        ])
        .assert()
        .success();

    // CLI --args (42) should take priority over manifest init_args (7)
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
async fn deploy_with_args_file() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");

    ctx.copy_asset_dir("echo_init_arg_canister", &project_dir);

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
    write_string(&project_dir.join("args.txt"), "(opt (42 : nat8))")
        .expect("failed to write args file");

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
            "--args-file",
            "args.txt",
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
async fn deploy_with_args_hex_format() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");

    ctx.copy_asset_dir("echo_init_arg_canister", &project_dir);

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

    // Hex encoding of "(opt 100 : opt nat8)" — didc encode '(opt 100 : opt nat8)'
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "my-canister",
            "--environment",
            "random-environment",
            "--args",
            "4449444c016e7b01000164",
            "--args-format",
            "hex",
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
        .stdout(eq("(\"100\")").trim());
}

#[test]
fn deploy_with_args_multiple_canisters_fails() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");

    let pm = indoc! {r#"
        canisters:
          - name: canister-a
            build:
              steps:
                - type: script
                  command: echo hi
          - name: canister-b
            build:
              steps:
                - type: script
                  command: echo hi
    "#};

    write_string(&project_dir.join("icp.yaml"), pm).expect("failed to write project manifest");

    ctx.icp()
        .current_dir(&project_dir)
        .args(["deploy", "canister-a", "canister-b", "--args", "()"])
        .assert()
        .failure()
        .stderr(contains(
            "--args and --args-file can only be used when deploying a single canister",
        ));
}

#[tokio::test]
async fn deploy_through_proxy() {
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

    // Deploy through proxy
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "deploy",
            "--proxy",
            &proxy_cid,
            "--environment",
            "random-environment",
        ])
        .assert()
        .success();

    // Verify canister works by calling it through proxy (proxy is the controller)
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "--environment",
            "random-environment",
            "my-canister",
            "greet",
            "(\"proxy\")",
            "--proxy",
            &proxy_cid,
        ])
        .assert()
        .success()
        .stdout(eq("(\"Hello, proxy!\")").trim());

    // Verify canister status through proxy shows the proxy as controller
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "status",
            "my-canister",
            "--environment",
            "random-environment",
            "--proxy",
            &proxy_cid,
        ])
        .assert()
        .success()
        .stdout(contains("Status: Running").and(contains(&proxy_cid)));
}

#[tokio::test]
async fn deploy_with_fixed_controller_principals() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");

    let wasm = ctx.make_asset("example_icp_mo.wasm");

    // "aaaaa-aa" is the management canister principal — a convenient fixed value.
    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{wasm}' "$ICP_WASM_OUTPUT_PATH"
            settings:
              controllers:
                - "aaaaa-aa"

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
        .args(["deploy", "--environment", "random-environment"])
        .assert()
        .success();

    // The controller list must include both the declared principal and the active identity
    // (2vxsx-fae = anonymous principal). Greenfield injection ensures the caller retains access.
    ctx.icp()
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
        .stdout(
            contains("Controllers:")
                .and(contains("aaaaa-aa"))
                .and(contains("2vxsx-fae")),
        );
}

#[tokio::test]
async fn deploy_with_canister_controller() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");

    let wasm = ctx.make_asset("example_icp_mo.wasm");

    // Canister "a" lists "b" as a controller by name. Both are deployed together, so all
    // references are resolved by sync_settings_many after creation.
    let pm = formatdoc! {r#"
        canisters:
          - name: a
            build:
              steps:
                - type: script
                  command: cp '{wasm}' "$ICP_WASM_OUTPUT_PATH"
            settings:
              controllers:
                - b
          - name: b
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

    let client = clients::icp(&ctx, &project_dir, Some("random-environment".to_string()));
    client.mint_cycles(10 * TRILLION);

    ctx.icp()
        .current_dir(&project_dir)
        .args(["deploy", "--environment", "random-environment"])
        .assert()
        .success();

    let b_principal = client.get_canister_id("b").to_string();

    // "a"'s controllers must include "b"'s principal and the active identity (2vxsx-fae).
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "settings",
            "show",
            "a",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success()
        .stdout(
            contains("Controllers:")
                .and(contains(b_principal.as_str()))
                .and(contains("2vxsx-fae")),
        );
}

#[tokio::test]
async fn deploy_sync_script_icp_env_vars() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm = ctx.make_asset("example_icp_mo.wasm");

    // canister-a verifies env/network vars during deploy; canister-b verifies cross-canister
    // CID visibility during the explicit sync step.
    let pm = formatdoc! {r#"
        canisters:
          - name: canister-a
            build:
              steps:
                - type: script
                  command: cp '{wasm}' "$ICP_WASM_OUTPUT_PATH"
            sync:
              steps:
                - type: script
                  command: echo "ENV=$ICP_CLI_ENVIRONMENT NET=$ICP_CLI_NETWORK CID=$ICP_CLI_CID B_CID=$ICP_CLI_CID_CANISTER_B"
          - name: canister-b
            build:
              steps:
                - type: script
                  command: cp '{wasm}' "$ICP_WASM_OUTPUT_PATH"
            sync:
              steps:
                - type: script
                  command: echo "B_SEES_A=$ICP_CLI_CID_CANISTER_A"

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
        .args(["--debug", "deploy", "--environment", "random-environment"])
        .assert()
        .success()
        .stderr(contains("ENV=random-environment"))
        .stderr(contains("NET=random-network"));

    // Read the assigned canister IDs and verify CID vars and cross-canister visibility.
    let id_mapping: IdMapping = icp_project::fs::json::load(
        &project_dir
            .join(".icp")
            .join("cache")
            .join("mappings")
            .join("random-environment.ids.json"),
    )
    .expect("failed to read ID mapping");

    let cid_a = id_mapping
        .get("canister-a")
        .expect("canister-a ID not found")
        .to_text();

    let cid_b = id_mapping
        .get("canister-b")
        .expect("canister-b ID not found")
        .to_text();

    ctx.icp()
        .current_dir(&project_dir)
        .args(["--debug", "sync", "--environment", "random-environment"])
        .assert()
        .success()
        .stderr(contains(format!("CID={cid_a}")))
        .stderr(contains(format!("B_CID={cid_b}")))
        .stderr(contains(format!("B_SEES_A={cid_a}")));
}

/// Regression: a canister that enters `icp deploy` non-Running (e.g. parked
/// Stopped by a canister pool, or left Stopped by an earlier interrupted deploy)
/// must be started before the asset sync plugin runs. `install_code` is
/// status-preserving, so without the explicit start the plugin's first canister
/// call would fail with IC0508 ("canister is stopped ... does not have a
/// CallContextManager"). After deploy the canister is left Running.
#[tokio::test]
async fn deploy_starts_stopped_canister_before_sync() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");

    let (canister_wasm, plugin_wasm) = build_sync_plugin_example();

    // Seed data the plugin uploads via direct canister calls during sync.
    let seed_data = project_dir.join("seed-data");
    create_dir_all(&seed_data).expect("failed to create seed-data");
    write_string(&seed_data.join("fruit-01.txt"), "apple").expect("failed to write fruit-01.txt");

    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{canister_wasm}' "$ICP_WASM_OUTPUT_PATH"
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

    let _g = ctx.start_network_in(&project_dir, "random-network").await;
    ctx.ping_until_healthy(&project_dir, "random-network");

    clients::icp(&ctx, &project_dir, Some("random-environment".to_string()))
        .mint_cycles(10 * TRILLION);

    // First deploy creates, installs, and syncs; the canister ends Running.
    ctx.icp()
        .current_dir(&project_dir)
        .args(["deploy", "--environment", "random-environment"])
        .assert()
        .success();

    // Stop it to simulate a canister handed to deploy in a non-Running state.
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "stop",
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
            "status",
            "my-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success()
        .stdout(contains("Status: Stopped"));

    // Deploy again. install_code leaves the canister Stopped, so deploy must
    // start it before the plugin sync runs. Before the fix this failed with
    // IC0508 inside the sync plugin's first canister call.
    ctx.icp()
        .current_dir(&project_dir)
        .args(["deploy", "--environment", "random-environment"])
        .assert()
        .success();

    // The canister is left Running after a deploy that syncs.
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "status",
            "my-canister",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success()
        .stdout(contains("Status: Running"));

    // The plugin's direct canister calls succeeded against the restarted canister.
    ctx.icp()
        .current_dir(&project_dir)
        .args([
            "canister",
            "call",
            "my-canister",
            "show",
            "()",
            "--query",
            "--environment",
            "random-environment",
        ])
        .assert()
        .success()
        .stdout(contains("apple"));
}

/// A canister created before a later phase fails still exists, so its id must
/// still reach the user — it is the only place the run reports it, and without
/// it a follow-up deploy is the only way to find out what was made.
#[tokio::test]
async fn deploy_prints_created_ids_when_a_later_phase_fails() {
    let ctx = TestContext::new();
    let project_dir = ctx.create_project_dir("icp");
    let wasm = ctx.make_asset("example_icp_mo.wasm");

    // Build, create and install all succeed; the sync step then fails.
    let pm = formatdoc! {r#"
        canisters:
          - name: my-canister
            build:
              steps:
                - type: script
                  command: cp '{wasm}' "$ICP_WASM_OUTPUT_PATH"
            sync:
              steps:
                - type: script
                  command: exit 1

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
        .args(["deploy", "--environment", "random-environment"])
        .assert()
        .failure()
        .stdout(contains("Created canister my-canister with ID"));
}
