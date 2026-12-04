use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use tokio::sync::{Mutex, MutexGuard};

pub(crate) struct TempDirGuard(Option<PathBuf>);

impl TempDirGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    pub(crate) fn cleanup(mut self) -> std::io::Result<()> {
        self.0.take().map_or(Ok(()), std::fs::remove_dir_all)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

static PROVIDER_COMMAND_ENV_LOCK: Mutex<()> = Mutex::const_new(());

pub(crate) async fn lock_provider_command_env() -> MutexGuard<'static, ()> {
    PROVIDER_COMMAND_ENV_LOCK.lock().await
}

pub(crate) struct EnvVarGuard {
    key: &'static str,
    previous: Option<OsString>,
}

impl EnvVarGuard {
    pub(crate) fn set(key: &'static str, value: &OsStr) -> Self {
        let previous = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, previous }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        if let Some(value) = &self.previous {
            std::env::set_var(self.key, value);
        } else {
            std::env::remove_var(self.key);
        }
    }
}
