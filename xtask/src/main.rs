// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Project automation. Run `cargo xtask help` for the task list.
//!
//! Each task runs the same commands as CI, so a green `cargo xtask ci` locally
//! means the CI checks pass on this platform.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail};

mod flood;
mod guard_helper;
mod updater;

const BINDINGS: &str = "apps/desktop/src/ipc/bindings.ts";

const HELP: &str = "\
Usage: cargo xtask <task>

Tasks:
  ci        Run every check CI runs: format, lint, types, tests, bindings, layers
  rust      Rust format check, clippy, and tests
  deps      Check that inner layers depend only on what they are allowed to
  web       Frontend format check, lint, type check, and tests
  bindings  Regenerate the TypeScript IPC bindings
  guard-helper  Build and check the static guard helper for each host target
  flood     Benchmark output: flood text <MiB> | yes <seconds> | report <hex> | note <hex>
  updater-sign  Sign a release's update bundles and write latest.json (see --help)
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("flood") => flood::run(&args[1..]),
        Some("guard-helper") => guard_helper::run(&args[1..], &workspace_root()),
        Some("updater-sign") => updater::run(&args[1..], &workspace_root()),
        task => run(task),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            #[expect(clippy::print_stderr, reason = "a CLI reports failures on stderr")]
            {
                eprintln!("xtask: {error:#}");
            }
            ExitCode::FAILURE
        }
    }
}

fn run(task: Option<&str>) -> Result<()> {
    let root = workspace_root();
    match task {
        Some("ci") => {
            check_layers(&root)?;
            rust(&root)?;
            check_bindings(&root)?;
            web(&root)
        }
        Some("deps") => check_layers(&root),
        Some("rust") => rust(&root),
        Some("web") => web(&root),
        Some("bindings") => bindings(&root),
        Some("help") | None => {
            #[expect(clippy::print_stdout, reason = "help text is the output")]
            {
                print!("{HELP}");
            }
            Ok(())
        }
        Some(other) => bail!("unknown task `{other}`\n\n{HELP}"),
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives one level below the workspace root")
        .to_path_buf()
}

/// The cargo runs of the Rust check, in order.
const RUST_STEPS: &[&[&str]] = &[
    &["fmt", "--all", "--check"],
    &[
        "clippy",
        "--workspace",
        "--all-targets",
        "--locked",
        "--",
        "-D",
        "warnings",
    ],
    &["test", "--workspace", "--locked"],
    // Timing budgets hold in release builds only; debug runs check a looser
    // bound.
    &[
        "test",
        "--release",
        "--locked",
        "--package",
        "tauminus-agents",
        "--test",
        "fixtures",
    ],
];

fn rust(root: &Path) -> Result<()> {
    for step in RUST_STEPS {
        cargo(root, step)?;
    }
    Ok(())
}

fn web(root: &Path) -> Result<()> {
    for script in ["format:check", "lint", "typecheck", "test"] {
        pnpm(root, &[script])?;
    }
    Ok(())
}

fn bindings(root: &Path) -> Result<()> {
    cargo(
        root,
        &[
            "test",
            "--package",
            "tauminus-desktop",
            "--locked",
            "export_typescript_bindings",
        ],
    )
}

/// The test suite regenerates the bindings; a diff means the committed file is
/// stale.
fn check_bindings(root: &Path) -> Result<()> {
    run_command(
        Command::new("git")
            .args(["diff", "--exit-code", "--", BINDINGS])
            .current_dir(root),
    )
    .with_context(|| format!("{BINDINGS} is out of date; run `cargo xtask bindings` and commit it"))
}

/// Normal dependencies each inner crate may have. The compiler already stops
/// a crate from using what it does not list; this stops the list itself from
/// growing a runtime, serializer, or driver. Dev-dependencies are not checked.
const LAYER_RULES: &[(&str, &[&str])] = &[
    // regex and its parser: pure matching with no I/O, for highlight rules;
    // the domain checks and matches them with one engine (ADR 0020).
    // zmodem2: the Zmodem protocol as a state machine the caller drives,
    // with no I/O, for files a host sends with `sz` (ADR 0025). memchr:
    // the substring search that finds its offer in every output chunk.
    // data-encoding, flate2 (Rust backend) and md5: base64, zlib and the
    // MD5 check with no I/O, for trzsz's lines (ADR 0031). png, zune-jpeg
    // and image-webp: decoders over a byte slice with no I/O, so an avatar
    // is kept only when it decodes (issue #121).
    (
        "tauminus-domain",
        &[
            "data-encoding",
            "flate2",
            "image-webp",
            "md5",
            "memchr",
            "png",
            "regex",
            "regex-syntax",
            "thiserror",
            "zmodem2",
            "zune-jpeg",
        ],
    ),
    // zeroize: a dependency-free crate that wipes secrets when they drop.
    // sha2: SHA-256 with no I/O, for the fingerprint another device must
    // not be able to match with a different host (ADR 0030).
    (
        "tauminus-app",
        &[
            "sha2",
            "tauminus-domain",
            "thiserror",
            "tokio",
            "tracing",
            "zeroize",
        ],
    ),
    // The helper that runs on a guarded host (ADR 0045): a binary of its
    // own that reuses the domain's guard and depends on no adapter, the app
    // crate or an async runtime. nix: peer credentials, flock and umask
    // through safe wrappers. serde and serde_json: the strict wire format.
    // sha2: the spool's command digests and the helper's own hash.
    (
        "tauminus-guard",
        &["nix", "serde", "serde_json", "sha2", "tauminus-domain"],
    ),
];

/// `cargo metadata` for the workspace members, without their dependencies.
fn workspace_metadata(root: &Path) -> Result<serde_json::Value> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .args(["metadata", "--format-version", "1", "--no-deps", "--locked"])
        .current_dir(root)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .and_then(std::process::Child::wait_with_output)
        .context("failed to run cargo metadata")?;
    if !output.status.success() {
        bail!("cargo metadata failed with {}", output.status);
    }
    serde_json::from_slice(&output.stdout).context("cargo metadata returned invalid JSON")
}

fn check_layers(root: &Path) -> Result<()> {
    let metadata = workspace_metadata(root)?;
    let mut violations = layer_violations(&metadata);
    violations.extend(adapter_violations(&metadata));
    if violations.is_empty() {
        return Ok(());
    }
    bail!("layer rules broken:\n  {}", violations.join("\n  "))
}

/// O(p * d) for p packages with d dependencies each; both are small.
fn layer_violations(metadata: &serde_json::Value) -> Vec<String> {
    let mut violations = Vec::new();
    let packages = metadata["packages"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    for (crate_name, allowed) in LAYER_RULES {
        let Some(package) = packages.iter().find(|p| p["name"] == *crate_name) else {
            violations.push(format!("{crate_name} is missing from the workspace"));
            continue;
        };
        let dependencies = package["dependencies"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        for dependency in dependencies {
            if dependency["kind"] == "dev" {
                continue;
            }
            let name = dependency["name"].as_str().unwrap_or_default();
            if !allowed.contains(&name) {
                violations.push(format!("{crate_name} must not depend on {name}"));
            }
        }
    }
    violations
}

/// Every adapter crate. A workspace crate named `tauminus-*` that is neither the
/// domain, the app crate nor the desktop shell must be listed here, and adding
/// one means changing ADR 0003 first (`### Edges between adapters`).
const ADAPTERS: &[&str] = &[
    "tauminus-agents",
    "tauminus-charset",
    "tauminus-cli",
    "tauminus-cloud",
    "tauminus-fido",
    "tauminus-forge",
    "tauminus-import",
    "tauminus-mosh",
    "tauminus-presence",
    "tauminus-pty",
    "tauminus-secrets",
    "tauminus-serial",
    "tauminus-ssh",
    "tauminus-store",
    "tauminus-sync",
    "tauminus-team",
    "tauminus-telnet",
];

/// Crates with no port of their own, which any adapter may use (ADR 0003).
const LEAVES: &[&str] = &[
    "tauminus-charset",
    "tauminus-cli",
    "tauminus-fido",
    "tauminus-team",
];

/// Edges where one transport is built on another: `(from, to)` (ADR 0003).
const COMPOSITION_EDGES: &[(&str, &str)] = &[
    ("tauminus-ssh", "tauminus-pty"),
    ("tauminus-ssh", "tauminus-mosh"),
    ("tauminus-mosh", "tauminus-pty"),
    ("tauminus-sync", "tauminus-store"),
];

/// Crates that are not adapters: the two inner layers and the host helper,
/// which `LAYER_RULES` checks, and the composition root, which may depend on
/// any of them.
const NOT_ADAPTERS: &[&str] = &[
    "tauminus-domain",
    "tauminus-app",
    "tauminus-desktop",
    "tauminus-guard",
];

/// An adapter may depend on the app and domain crates, the leaf crates, and its
/// composition edges. O(p * d) for p workspace packages with d dependencies
/// each. Dev-dependencies are not checked, as in `layer_violations`.
fn adapter_violations(metadata: &serde_json::Value) -> Vec<String> {
    let Some(packages) = metadata["packages"].as_array() else {
        return vec!["cargo metadata has no packages list".to_string()];
    };
    let workspace: Vec<&str> = packages
        .iter()
        .filter_map(|package| package["name"].as_str())
        .collect();
    let mut violations = Vec::new();
    if workspace.len() != packages.len() {
        violations.push("cargo metadata has a package without a name".to_string());
    }
    for name in &workspace {
        // Every member is an adapter or a known non-adapter, whatever its name.
        if *name != "xtask" && !NOT_ADAPTERS.contains(name) && !ADAPTERS.contains(name) {
            violations.push(format!(
                "{name} is not in the adapter table: change the edge list in ADR 0003 first, then add it to ADAPTERS in xtask/src/main.rs"
            ));
        }
    }
    for adapter in ADAPTERS {
        if !workspace.contains(adapter) {
            violations.push(format!(
                "{adapter} is in the adapter table but not in the workspace: remove it from ADAPTERS"
            ));
        }
    }
    for package in packages {
        let name = package["name"].as_str().unwrap_or_default();
        if !ADAPTERS.contains(&name) {
            continue;
        }
        let Some(dependencies) = package["dependencies"].as_array() else {
            violations.push(format!("{name} has no dependencies list in cargo metadata"));
            continue;
        };
        for dependency in dependencies {
            if dependency["kind"] == "dev" {
                continue;
            }
            let to = dependency["name"].as_str().unwrap_or_default();
            if !workspace.contains(&to) || NOT_ADAPTERS.contains(&to) && to != "tauminus-desktop" {
                continue;
            }
            let allowed = LEAVES.contains(&to) || COMPOSITION_EDGES.contains(&(name, to));
            if !allowed {
                violations.push(format!(
                    "{name} must not depend on {to}: adapters may use only tauminus-app, tauminus-domain, the leaf crates and the composition edges of ADR 0003"
                ));
            }
        }
    }
    violations
}

fn cargo(root: &Path, args: &[&str]) -> Result<()> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    run_command(Command::new(cargo).args(args).current_dir(root))
}

fn pnpm(root: &Path, args: &[&str]) -> Result<()> {
    run_command(Command::new("pnpm").args(args).current_dir(root))
}

fn run_command(command: &mut Command) -> Result<()> {
    let status = command
        .status()
        .with_context(|| format!("failed to start {command:?}"))?;
    if !status.success() {
        bail!("{command:?} failed with {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{ADAPTERS, RUST_STEPS, adapter_violations, layer_violations};

    fn metadata(domain_deps: &[(&str, Option<&str>)]) -> serde_json::Value {
        let deps: Vec<_> = domain_deps
            .iter()
            .map(|(name, kind)| serde_json::json!({ "name": name, "kind": kind }))
            .collect();
        serde_json::json!({ "packages": [
            { "name": "tauminus-domain", "dependencies": deps },
            { "name": "tauminus-app", "dependencies": [
                { "name": "tauminus-domain", "kind": null },
                { "name": "tokio", "kind": null },
            ] },
            { "name": "tauminus-guard", "dependencies": [
                { "name": "tauminus-domain", "kind": null },
                { "name": "nix", "kind": null },
            ] },
        ] })
    }

    #[test]
    fn the_rust_check_runs_the_agent_timing_test_in_release() {
        assert!(RUST_STEPS.iter().any(|step| step.contains(&"--release")
            && step.contains(&"tauminus-agents")
            && step.contains(&"fixtures")));
        // After the debug run, which builds what clippy did not.
        let release = RUST_STEPS
            .iter()
            .position(|step| step.contains(&"--release"));
        let debug = RUST_STEPS
            .iter()
            .position(|step| step == &["test", "--workspace", "--locked"]);
        assert!(debug < release);
    }

    #[test]
    fn allowed_dependencies_pass() {
        assert_eq!(
            layer_violations(&metadata(&[("thiserror", None)])),
            Vec::<String>::new()
        );
    }

    #[test]
    fn dev_dependencies_are_not_checked() {
        assert_eq!(
            layer_violations(&metadata(&[("proptest", Some("dev"))])),
            Vec::<String>::new()
        );
    }

    #[test]
    fn forbidden_normal_or_build_dependency_is_reported() {
        let found = layer_violations(&metadata(&[("serde", None), ("cc", Some("build"))]));
        assert_eq!(
            found,
            [
                "tauminus-domain must not depend on serde",
                "tauminus-domain must not depend on cc"
            ]
        );
    }

    #[test]
    fn the_guard_helper_may_not_reach_the_app_or_a_runtime() {
        let mut metadata = metadata(&[]);
        metadata["packages"][2]["dependencies"] = serde_json::json!([
            { "name": "tauminus-app", "kind": null },
            { "name": "tokio", "kind": null },
        ]);
        assert_eq!(
            layer_violations(&metadata),
            [
                "tauminus-guard must not depend on tauminus-app",
                "tauminus-guard must not depend on tokio"
            ]
        );
    }

    #[test]
    fn missing_crate_is_reported() {
        let found = layer_violations(&serde_json::json!({ "packages": [] }));
        assert_eq!(found.len(), super::LAYER_RULES.len());
    }

    /// A workspace of the real adapters plus the inner crates, with `extra`
    /// edges `(from, to)` and `extra_crates` added on top.
    fn adapters(extra: &[(&str, &str)], extra_crates: &[&str]) -> serde_json::Value {
        let mut packages: Vec<serde_json::Value> = ADAPTERS
            .iter()
            .chain(["tauminus-domain", "tauminus-app", "tauminus-desktop"].iter())
            .chain(extra_crates.iter())
            .map(|name| {
                let mut deps = vec![serde_json::json!({ "name": "tauminus-app", "kind": null })];
                for (from, to) in extra {
                    if from == name {
                        deps.push(serde_json::json!({ "name": to, "kind": null }));
                    }
                }
                serde_json::json!({ "name": name, "dependencies": deps })
            })
            .collect();
        packages.push(serde_json::json!({ "name": "xtask", "dependencies": [] }));
        serde_json::json!({ "packages": packages })
    }

    #[test]
    fn the_listed_adapter_edges_pass() {
        let edges = [
            ("tauminus-ssh", "tauminus-pty"),
            ("tauminus-ssh", "tauminus-mosh"),
            ("tauminus-ssh", "tauminus-fido"),
            ("tauminus-mosh", "tauminus-pty"),
            ("tauminus-sync", "tauminus-store"),
            ("tauminus-cloud", "tauminus-cli"),
            ("tauminus-import", "tauminus-charset"),
        ];
        assert_eq!(
            adapter_violations(&adapters(&edges, &[])),
            Vec::<String>::new()
        );
    }

    #[test]
    fn an_unlisted_edge_between_adapters_names_both_crates() {
        let found = adapter_violations(&adapters(&[("tauminus-store", "tauminus-ssh")], &[]));
        assert_eq!(found.len(), 1);
        assert!(found[0].starts_with("tauminus-store must not depend on tauminus-ssh"));
    }

    #[test]
    fn a_composition_edge_does_not_work_backwards() {
        let found = adapter_violations(&adapters(&[("tauminus-pty", "tauminus-ssh")], &[]));
        assert_eq!(found.len(), 1);
        assert!(found[0].starts_with("tauminus-pty must not depend on tauminus-ssh"));
    }

    #[test]
    fn an_adapter_missing_from_the_table_must_be_added_to_adr_0003_first() {
        let found = adapter_violations(&adapters(&[], &["tauminus-forge"]));
        assert_eq!(found.len(), 1);
        assert!(found[0].starts_with("tauminus-forge is not in the adapter table"));
        assert!(found[0].contains("ADR 0003"));
    }

    #[test]
    fn a_table_entry_without_a_crate_is_reported() {
        let mut metadata = adapters(&[], &[]);
        let packages = metadata["packages"].as_array_mut().unwrap();
        packages.retain(|package| package["name"] != "tauminus-telnet");
        let found = adapter_violations(&metadata);
        assert_eq!(found.len(), 1);
        assert!(
            found[0]
                .starts_with("tauminus-telnet is in the adapter table but not in the workspace")
        );
    }

    #[test]
    fn dev_dependencies_between_adapters_are_not_checked() {
        let mut metadata = adapters(&[], &[]);
        let store = metadata["packages"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|package| package["name"] == "tauminus-store")
            .unwrap();
        store["dependencies"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({ "name": "tauminus-ssh", "kind": "dev" }));
        assert_eq!(adapter_violations(&metadata), Vec::<String>::new());
    }

    #[test]
    fn third_party_and_inner_dependencies_are_not_adapter_edges() {
        let mut metadata = adapters(&[], &[]);
        let ssh = metadata["packages"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|package| package["name"] == "tauminus-ssh")
            .unwrap();
        let deps = ssh["dependencies"].as_array_mut().unwrap();
        deps.push(serde_json::json!({ "name": "russh", "kind": null }));
        deps.push(serde_json::json!({ "name": "tauminus-domain", "kind": null }));
        assert_eq!(adapter_violations(&metadata), Vec::<String>::new());
    }

    #[test]
    fn the_real_workspace_passes() {
        let metadata = super::workspace_metadata(&super::workspace_root()).unwrap();
        assert_eq!(adapter_violations(&metadata), Vec::<String>::new());
        assert_eq!(layer_violations(&metadata), Vec::<String>::new());
    }

    /// A throwaway workspace with every inner crate and adapter, written to disk so
    /// the check runs through the real `cargo metadata` and `check_layers` path.
    struct Fixture(std::path::PathBuf);

    impl Fixture {
        fn new(name: &str, deps: &[(&str, &str)], extra_crates: &[&str]) -> Self {
            let root = std::env::temp_dir().join(format!("xtask-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let crates: Vec<&str> = ["tauminus-domain", "tauminus-app", "tauminus-guard"]
                .into_iter()
                .chain(ADAPTERS.iter().copied())
                .chain(extra_crates.iter().copied())
                .collect();
            std::fs::create_dir_all(&root).expect("create fixture root");
            std::fs::write(
                root.join("Cargo.toml"),
                "[workspace]\nresolver = \"3\"\nmembers = [\"crates/*\"]\n",
            )
            .expect("write workspace manifest");
            for krate in crates {
                let dir = root.join("crates").join(krate);
                std::fs::create_dir_all(dir.join("src")).expect("create crate dir");
                std::fs::write(dir.join("src/lib.rs"), "").expect("write lib.rs");
                let mut lines = String::new();
                for (_, line) in deps.iter().filter(|(from, _)| *from == krate) {
                    lines.push_str(line);
                    lines.push('\n');
                }
                std::fs::write(
                    dir.join("Cargo.toml"),
                    format!(
                        "[package]\nname = \"{krate}\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n{lines}"
                    ),
                )
                .expect("write crate manifest");
            }
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let status = std::process::Command::new(cargo)
                .args(["generate-lockfile", "--offline"])
                .current_dir(&root)
                .status()
                .expect("run cargo generate-lockfile");
            assert!(status.success(), "fixture lockfile");
            Self(root)
        }

        fn check(&self) -> String {
            super::check_layers(&self.0)
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const STORE_TO_SSH: (&str, &str) = (
        "tauminus-store",
        "[dependencies]\ntauminus-ssh = { path = \"../tauminus-ssh\" }",
    );

    #[test]
    fn manifest_with_an_unlisted_adapter_edge_fails_naming_both_crates() {
        let message = Fixture::new("edge", &[STORE_TO_SSH], &[]).check();
        assert!(message.contains("tauminus-store"), "{message}");
        assert!(message.contains("tauminus-ssh"), "{message}");
    }

    #[test]
    fn manifest_edge_through_a_rename_a_build_or_a_target_table_fails() {
        let renamed = (
            "tauminus-store",
            "[dependencies]\nother = { package = \"tauminus-ssh\", path = \"../tauminus-ssh\" }",
        );
        let build = (
            "tauminus-store",
            "[build-dependencies]\ntauminus-ssh = { path = \"../tauminus-ssh\" }",
        );
        let target = (
            "tauminus-store",
            "[target.'cfg(windows)'.dependencies]\ntauminus-ssh = { path = \"../tauminus-ssh\" }",
        );
        for (name, dep) in [("rename", renamed), ("build", build), ("target", target)] {
            let message = Fixture::new(name, &[dep], &[]).check();
            assert!(message.contains("tauminus-ssh"), "{name}: {message}");
        }
    }

    #[test]
    fn manifest_with_a_dev_dependency_between_adapters_passes() {
        let dev = (
            "tauminus-store",
            "[dev-dependencies]\ntauminus-ssh = { path = \"../tauminus-ssh\" }",
        );
        assert_eq!(Fixture::new("dev", &[dev], &[]).check(), "");
    }

    #[test]
    fn manifest_with_an_unprefixed_unlisted_adapter_fails() {
        let message = Fixture::new("unprefixed", &[], &["workspace-metrics"]).check();
        assert!(message.contains("workspace-metrics"), "{message}");
        assert!(message.contains("ADR 0003"), "{message}");
    }

    #[test]
    fn manifest_with_an_adapter_missing_from_the_table_fails_with_the_fix() {
        let message = Fixture::new("unlisted", &[], &["tauminus-newcomer"]).check();
        assert!(message.contains("tauminus-newcomer"), "{message}");
        assert!(message.contains("ADR 0003"), "{message}");
    }
}
