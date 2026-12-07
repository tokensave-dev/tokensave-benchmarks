//! Process and filesystem isolation for controlled benchmark runs.
//!
//! Ensures every benchmark uses private configuration, registry, cache, and
//! database directories and never touches the user's real `~/.tokensave`,
//! registered projects, git hooks, or existing indexes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

/// Isolated temporary workspace owning private home/config/cache/global-db dirs.
pub struct IsolatedEnv {
    _root: TempDir,
    pub home: PathBuf,
    pub config_home: PathBuf,
    pub cache_home: PathBuf,
    pub data_home: PathBuf,
    pub global_db: PathBuf,
    pub cpu_usage: String,
}

impl IsolatedEnv {
    /// Creates a brand-new isolated environment with telemetry, update checks,
    /// agent maintenance, and auto-init disabled.
    pub fn new(cpu_usage: &str) -> std::io::Result<Self> {
        let root = TempDir::with_prefix("tokensave-bench-iso-")?;
        let home = root.path().join("home");
        let config_home = root.path().join("xdg-config");
        let cache_home = root.path().join("xdg-cache");
        let data_home = root.path().join("xdg-data");
        let tokensave_home = home.join(".tokensave");
        let global_db = tokensave_home.join("global.db");

        std::fs::create_dir_all(&tokensave_home)?;
        std::fs::create_dir_all(&config_home)?;
        std::fs::create_dir_all(&cache_home)?;
        std::fs::create_dir_all(&data_home)?;

        // Write an explicit offline global config so neither core nor external
        // CLI binaries attempt uploads, update checks, or hardware probes.
        let config_toml = format!(
            "upload_enabled = false\ncpu_usage = \"{}\"\n\n[benchmark]\nenabled = false\nauto_run = false\n",
            cpu_usage
        );
        std::fs::write(tokensave_home.join("config.toml"), config_toml)?;

        Ok(Self {
            _root: root,
            home,
            config_home,
            cache_home,
            data_home,
            global_db,
            cpu_usage: cpu_usage.to_string(),
        })
    }

    /// Root path of this isolated environment.
    pub fn root(&self) -> &Path {
        self._root.path()
    }

    /// Returns the deterministic environment map applied to child processes.
    pub fn env_vars(&self) -> BTreeMap<String, String> {
        let mut vars = BTreeMap::new();
        let home = self.home.display().to_string();
        vars.insert("HOME".into(), home.clone());
        vars.insert("USERPROFILE".into(), home);
        vars.insert(
            "XDG_CONFIG_HOME".into(),
            self.config_home.display().to_string(),
        );
        vars.insert(
            "XDG_CACHE_HOME".into(),
            self.cache_home.display().to_string(),
        );
        vars.insert("XDG_DATA_HOME".into(), self.data_home.display().to_string());
        vars.insert("TOKENSAVE_UPDATE_CHECK".into(), "off".into());
        vars.insert("TOKENSAVE_TELEMETRY".into(), "off".into());
        vars.insert("DO_NOT_TRACK".into(), "1".into());
        vars.insert("TOKENSAVE_SKIP_AGENT_MAINTENANCE".into(), "1".into());
        vars.insert("TOKENSAVE_AUTO_INIT".into(), "0".into());
        vars.insert("TOKENSAVE_CLAUDE_HOOKS".into(), "false".into());
        vars.insert("TOKENSAVE_REPORT_SAVINGS".into(), "false".into());
        vars.insert("TOKENSAVE_CPU_USAGE".into(), self.cpu_usage.clone());
        vars
    }

    /// Applies isolation variables to a child [`Command`] and strips variables
    /// that would otherwise leak host tuning or toolset overrides.
    pub fn configure_command<'a>(&self, cmd: &'a mut Command) -> &'a mut Command {
        for var in [
            "TOKENSAVE_TOOLS",
            "TOKENSAVE_WORKERS",
            "RAYON_NUM_THREADS",
            "TOKENSAVE_DISABLE_SUBPROCESS",
            "TOKENSAVE_MEMORY_USAGE",
            "TOKENSAVE_STATE_DIR",
        ] {
            cmd.env_remove(var);
        }
        for (k, v) in self.env_vars() {
            cmd.env(k, v);
        }
        cmd
    }

    /// Applies isolation variables to the current process for in-process runs.
    /// Call only in single-threaded startup before launching benchmark tasks.
    pub fn apply_to_current_process(&self) {
        for var in [
            "TOKENSAVE_TOOLS",
            "TOKENSAVE_WORKERS",
            "RAYON_NUM_THREADS",
            "TOKENSAVE_MEMORY_USAGE",
            "TOKENSAVE_STATE_DIR",
        ] {
            std::env::remove_var(var);
        }
        for (k, v) in self.env_vars() {
            std::env::set_var(k, v);
        }
    }
}
