//! A measurement owns its server, including all clients and stats queries.
//! Never send stop or zero-stats to the caller's sccache daemon.
use std::path::Path;
use std::process::Command;
use zccache_core::config::{CommandEnvExt as _, EnvKey};

pub(crate) struct Sccache {
    binary: std::path::PathBuf,
    root: tempfile::TempDir,
    #[cfg(not(unix))]
    port: u16,
    running: bool,
}

impl Sccache {
    pub(crate) fn start(binary: &Path) -> std::io::Result<Self> {
        let mut server = Self {
            binary: binary.into(),
            root: tempfile::tempdir()?,
            #[cfg(not(unix))]
            port: std::net::TcpListener::bind(("127.0.0.1", 0))?
                .local_addr()?
                .port(),
            running: false,
        };
        let output = server.command().arg("--start-server").output()?;
        if !output.status.success() {
            return Err(std::io::Error::other(format!(
                "sccache startup failed: {output:?}"
            )));
        }
        server.running = true;
        Ok(server)
    }

    pub(crate) fn cache_dir(&self) -> &Path {
        self.root.path()
    }

    pub(crate) fn command(&self) -> Command {
        let mut cmd = Command::new(&self.binary);
        cmd.env_key(EnvKey::SccacheDir, self.cache_dir());
        #[cfg(unix)]
        cmd.env_remove_key(EnvKey::SccacheServerPort).env_key(
            EnvKey::SccacheServerUds,
            self.root.path().join("server.sock"),
        );
        #[cfg(not(unix))]
        cmd.env_remove_key(EnvKey::SccacheServerUds)
            .env_key(EnvKey::SccacheServerPort, self.port.to_string());
        cmd
    }
}

impl Drop for Sccache {
    fn drop(&mut self) {
        if self.running {
            let _ = self.command().arg("--stop-server").output();
        }
    }
}
