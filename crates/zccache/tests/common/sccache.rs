//! A measurement owns its server, including all clients and stats queries.
//! Never send stop or zero-stats to the caller's sccache daemon.
use std::path::Path;
use std::process::Command;
use zccache_core::config::{CommandEnvExt as _, EnvKey};

pub(crate) struct Sccache {
    binary: std::path::PathBuf,
    root: tempfile::TempDir,
    port: u16,
}

impl Sccache {
    pub(crate) fn start(binary: &Path) -> std::io::Result<Self> {
        let mut server = Self {
            binary: binary.into(),
            root: tempfile::tempdir()?,
            // Have sccache bind an ephemeral port itself. Reserving a port
            // and releasing it before spawn races other concurrent fixtures.
            port: 0,
        };
        let output = server.command().arg("--start-server").output()?;
        if !output.status.success() {
            return Err(std::io::Error::other(format!(
                "sccache startup failed: {output:?}"
            )));
        }
        server.port = String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .filter_map(|word| word.parse::<std::net::SocketAddr>().ok())
            .find(|addr| addr.ip().is_loopback() && addr.port() != 0)
            .ok_or_else(|| std::io::Error::other(format!("missing sccache address: {output:?}")))?
            .port();
        Ok(server)
    }

    pub(crate) fn cache_dir(&self) -> &Path {
        self.root.path()
    }

    pub(crate) fn command(&self) -> Command {
        let mut cmd = Command::new(&self.binary);
        cmd.env_key(EnvKey::SccacheDir, self.cache_dir());
        cmd.env_remove_key(EnvKey::SccacheServerUds)
            .env_key(EnvKey::SccacheServerPort, self.port.to_string());
        cmd
    }
}

impl Drop for Sccache {
    fn drop(&mut self) {
        if self.port != 0 {
            let _ = self.command().arg("--stop-server").output();
        }
    }
}
