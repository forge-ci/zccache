//! Runtime-only child adapters. Keep the registry itself usable by build
//! scripts and Dylint libraries without a Tokio or kernal-api dependency.

use super::env_key::{CommandEnvExt, EnvKey, SpawnSpecEnvExt};
use std::ffi::OsStr;

impl CommandEnvExt for tokio::process::Command {
    fn replace_env<'a>(
        &mut self,
        values: impl IntoIterator<Item = (EnvKey, &'a str)>,
    ) -> &mut Self {
        self.env_clear();
        for (key, value) in values {
            self.env_key(key, value);
        }
        self
    }

    fn env_key<V: AsRef<OsStr>>(&mut self, key: EnvKey, value: V) -> &mut Self {
        self.env(key.name(), value)
    }

    fn env_remove_key(&mut self, key: EnvKey) -> &mut Self {
        self.env_remove(key.name())
    }
}

impl SpawnSpecEnvExt for kernal_api::SpawnSpec {
    fn env_key<V: Into<std::ffi::OsString>>(self, key: EnvKey, value: V) -> Self {
        self.env(key.name(), value)
    }
}

/// Replay native toolchain variables after clearing the inherited environment.
/// A UI dependency build starts a new front-door invocation.
#[must_use]
pub fn ui_build_env(mut spec: kernal_api::SpawnSpec) -> kernal_api::SpawnSpec {
    for (key, value) in super::snapshot_vars_os() {
        if !key
            .to_string_lossy()
            .eq_ignore_ascii_case(EnvKey::InSoldrPid.name())
        {
            spec = spec.env(key, value);
        }
    }
    spec
}

/// Daemon launch policies pass through the full ZCCACHE_ namespace, including
/// future keys. Only the compiler daemon also inherits the crash opt-out.
#[derive(Clone, Copy)]
pub enum DaemonConfig {
    Compiler,
    Download,
}

impl DaemonConfig {
    /// Apply only the daemon's own settings to a sanitized child.
    pub fn forward<K: AsRef<OsStr>, V: AsRef<OsStr>>(
        self,
        cmd: &mut std::process::Command,
        vars: impl IntoIterator<Item = (K, V)>,
    ) {
        for (key, value) in vars {
            let Some(name) = key.as_ref().to_str() else {
                continue;
            };
            if name.starts_with("ZCCACHE_")
                || (matches!(self, Self::Compiler)
                    && name == EnvKey::KernalApiNoCrashHandler.name())
            {
                cmd.env(key, value);
            }
        }
    }
}

/// Environment inputs named by the caller of an exec or configure request.
/// These names are open-ended, unlike zccache configuration switches.
pub struct DeclaredInputs<'a>(pub &'a [(String, String)]);

impl DeclaredInputs<'_> {
    /// Preserve request order and the existing empty fallback for absent or
    /// non-Unicode values. Read only the declared names.
    #[must_use]
    pub fn snapshot(names: &[String]) -> Vec<(String, String)> {
        Self::read_with(names, |name| std::env::var(name))
    }

    fn read_with(
        names: &[String],
        read: impl Fn(&str) -> Result<String, std::env::VarError>,
    ) -> Vec<(String, String)> {
        names
            .iter()
            .map(|name| (name.clone(), read(name).unwrap_or_default()))
            .collect()
    }

    /// Replay exactly the cache-key inputs, without the daemon's environment.
    #[must_use]
    pub fn apply(self, spec: kernal_api::SpawnSpec) -> kernal_api::SpawnSpec {
        self.0
            .iter()
            .fold(spec.clear_env(true), |spec, (k, v)| spec.env(k, v))
    }
}

#[cfg(test)]
#[path = "env_child_tests.rs"]
mod tests;
