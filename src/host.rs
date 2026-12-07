//! Minimal host services required by `tokensave-core` and `tokensave-mcp`.
//!
//! Disables all network calls, telemetry uploads, update checks, and
//! application-specific integrations so benchmark measurements are strictly
//! offline and deterministic.

use std::path::Path;
use std::sync::Once;

use tokensave_core::errors::Result;
use tokensave_core::host;
use tokensave_core::tokensave::TokenSave;
use tokensave_mcp::host_services::{self, HostServices};
use tokensave_mcp::serve::{ensure_initialized, HostFuture, ServeHost};

/// Stable host version stamped into persisted benchmark indexes.
///
/// Deliberately contains no `-` prerelease tag so `tokensave_core::host::is_beta()`
/// stays `false` and indexes use the standard `.tokensave/` layout matching
/// production stable builds.
pub const BENCH_HOST_VERSION: &str = "8.0.0";

/// Offline, inert [`HostServices`] implementation for benchmark runs.
///
/// Explicitly disables telemetry uploads, update checks, live activity feeds,
/// Caveman cooperation prose, and all outbound HTTP requests.
#[derive(Debug, Default, Clone, Copy)]
pub struct BenchHostServices;

impl HostServices for BenchHostServices {
    fn telemetry_enabled(&self) -> bool {
        false
    }

    fn update_check_enabled(&self) -> bool {
        false
    }

    fn caveman_cooperation_enabled(&self, _project: Option<&Path>) -> bool {
        false
    }
}

/// Minimal [`ServeHost`] for controlled MCP benchmark servers.
///
/// Opens existing indexes only; never runs `auto_init`, never installs git
/// hooks, and never emits CLI-specific scope warnings.
#[derive(Debug, Default, Clone, Copy)]
pub struct BenchServeHost;

impl ServeHost for BenchServeHost {
    fn open_implicit<'a>(&'a self, project_path: &'a Path) -> HostFuture<'a, Result<TokenSave>> {
        Box::pin(ensure_initialized(project_path))
    }

    fn on_project_opened(&self, _project_root: &Path) {}
}

static INIT: Once = Once::new();

/// Initializes `tokensave-core` host version and installs [`BenchHostServices`]
/// in `tokensave-mcp`. Safe to call multiple times; idempotent per process.
pub fn init_bench_host() {
    INIT.call_once(|| {
        let _ = host::set_version(BENCH_HOST_VERSION);
        let _ = host_services::install(Box::new(BenchHostServices));
    });
}

/// Returns whether the currently running executable will use subprocess
/// extraction workers (`tokensave-core` gates subprocess workers on the
/// executable file stem being `"tokensave"` and `TOKENSAVE_DISABLE_SUBPROCESS`
/// being unset).
pub fn extraction_mode() -> &'static str {
    if std::env::var_os("TOKENSAVE_DISABLE_SUBPROCESS").is_some() {
        return "in-process";
    }
    let is_tokensave_stem = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_stem().map(|s| s == "tokensave"))
        .unwrap_or(false);
    if is_tokensave_stem {
        "subprocess"
    } else {
        "in-process"
    }
}
