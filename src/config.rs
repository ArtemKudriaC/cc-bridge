//! Paths and overrides, all taken from the environment.

use std::ffi::OsString;
use std::path::PathBuf;

use crate::error::{Error, Result};

#[derive(Clone, Debug)]
pub struct Config {
    pub state_dir: PathBuf,
    pub claude_bin: OsString,
    /// Where Claude Code keeps its data (`~/.claude` unless CLAUDE_CONFIG_DIR is set).
    pub claude_dir: PathBuf,
    /// Set by a caller that must never reach `bypassPermissions`, not even through an old job.
    pub refuse_bypass: bool,
    /// Test only: skip the check that other processes are visible to us.
    pub assume_visible: bool,
}

fn var(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|v| !v.is_empty())
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let home = var("HOME").map(PathBuf::from);
        let need_home = || {
            home.clone()
                .ok_or_else(|| Error::new("no_home", "HOME is not set; set CC_BRIDGE_STATE_DIR"))
        };
        let state_dir = match (var("CC_BRIDGE_STATE_DIR"), var("XDG_STATE_HOME")) {
            (Some(dir), _) => std::path::absolute(dir)?,
            (None, Some(xdg)) if PathBuf::from(&xdg).is_absolute() => {
                PathBuf::from(xdg).join("cc-bridge")
            }
            _ => need_home()?.join(".local/state/cc-bridge"),
        };
        let claude_dir = match var("CLAUDE_CONFIG_DIR") {
            Some(dir) => PathBuf::from(dir),
            None => need_home()?.join(".claude"),
        };
        Ok(Self {
            state_dir,
            claude_bin: var("CLAUDE_BIN").unwrap_or_else(|| "claude".into()),
            claude_dir,
            refuse_bypass: var("CC_BRIDGE_REFUSE_BYPASS").is_some(),
            assume_visible: var("CC_BRIDGE_TEST_ASSUME_VISIBLE").is_some(),
        })
    }
}
