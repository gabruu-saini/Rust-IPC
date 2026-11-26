use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub root: PathBuf,
    pub db_path: PathBuf,
    pub settings_path: PathBuf,
    pub web_users_path: PathBuf,
    pub secrets_bin_path: PathBuf,
    pub secrets_salt_path: PathBuf,
    pub recordings_dir: PathBuf,
    pub snapshots_dir: PathBuf,
    pub logs_dir: PathBuf,
}

impl AppPaths {
    pub fn default_app_paths() -> Self {
        let root = dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Rust-IPC");
        Self::from_root(root)
    }

    pub fn from_root(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref().to_path_buf();
        Self {
            db_path: root.join("rust-ipc.db"),
            settings_path: root.join("usersettings.json"),
            web_users_path: root.join("web-users.json"),
            secrets_bin_path: root.join("secrets.bin"),
            secrets_salt_path: root.join("secrets.salt"),
            recordings_dir: root.join("recordings"),
            snapshots_dir: root.join("snapshots"),
            logs_dir: root.join("logs"),
            root,
        }
    }

    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.root)?;
        std::fs::create_dir_all(&self.recordings_dir)?;
        std::fs::create_dir_all(&self.snapshots_dir)?;
        std::fs::create_dir_all(&self.logs_dir)?;
        Ok(())
    }
}
