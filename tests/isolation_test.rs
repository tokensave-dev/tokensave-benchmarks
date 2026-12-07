//! Verifies sandbox isolation, offline host services, and absence of CLI crate dependency.

use std::path::{Path, PathBuf};

use tokensave_benchmarks::host::{init_bench_host, BenchHostServices};
use tokensave_benchmarks::isolation::IsolatedEnv;
use tokensave_benchmarks::manifest::BuildInfo;
use tokensave_mcp::host_services::HostServices;

#[test]
fn test_run_uses_sandbox_home() {
    let sandbox = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("test-home");
    for var in ["HOME", "USERPROFILE"] {
        let value = std::env::var_os(var).map(PathBuf::from);
        assert_eq!(
            value.as_deref(),
            Some(sandbox.as_path()),
            "{var} must point at the sandbox home set in .cargo/config.toml"
        );
    }
}

#[test]
fn host_services_disable_telemetry_and_network() {
    init_bench_host();
    let svc = BenchHostServices;
    assert!(!svc.telemetry_enabled());
    assert!(!svc.update_check_enabled());
    assert!(!svc.caveman_cooperation_enabled(None));
    assert!(svc.fetch_latest_version().is_none());
    assert!(svc.flush_pending(100).is_none());
}

#[test]
fn isolated_env_creates_private_offline_config() {
    let iso = IsolatedEnv::new("balanced").unwrap();
    let cfg = iso.home.join(".tokensave").join("config.toml");
    assert!(cfg.is_file());
    let text = std::fs::read_to_string(&cfg).unwrap();
    assert!(text.contains("upload_enabled = false"));
    assert!(text.contains("cpu_usage = \"balanced\""));
    let vars = iso.env_vars();
    assert_eq!(vars.get("TOKENSAVE_TELEMETRY").map(String::as_str), Some("off"));
    assert_eq!(vars.get("TOKENSAVE_UPDATE_CHECK").map(String::as_str), Some("off"));
    assert_eq!(vars.get("DO_NOT_TRACK").map(String::as_str), Some("1"));
}

#[test]
fn manifest_does_not_depend_on_production_cli_crate() {
    let manifest = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"),
    )
    .unwrap();
    for line in manifest.lines().map(str::trim) {
        assert!(
            !line.starts_with("tokensave =") && !line.starts_with("tokensave="),
            "tokensave-benchmarks must never depend on the production tokensave CLI crate: {line}"
        );
    }
    let build = BuildInfo::current();
    assert!(
        build.db_backend_kind == "patched" || build.db_backend_kind == "registry",
        "db_backend_kind must be patched or registry, got {}",
        build.db_backend_kind
    );
}
