use super::{Connection, open_state_rw, uuid_v4};
use std::path::PathBuf;
use std::sync::MutexGuard;

pub(crate) struct TestState {
    _guard: MutexGuard<'static, ()>,
    pub(super) home: PathBuf,
    previous_home: Option<std::ffi::OsString>,
}

impl TestState {
    pub(crate) fn new(tag: &str) -> Self {
        let guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous_home = std::env::var_os("SYNARA_HOME");
        let home = std::env::temp_dir().join(format!(
            "synara-test-{}-{tag}-{}",
            std::process::id(),
            uuid_v4()
        ));
        std::fs::create_dir_all(&home).unwrap();
        unsafe {
            std::env::set_var("SYNARA_HOME", &home);
        }
        let state = Self {
            _guard: guard,
            home,
            previous_home,
        };
        crate::migrations::run_state_migrations()
            .map_err(|error| error.0)
            .unwrap();
        state
    }

    pub(crate) fn conn(&self) -> Connection {
        open_state_rw().map_err(|error| error.0).unwrap()
    }
}

impl Drop for TestState {
    fn drop(&mut self) {
        match &self.previous_home {
            Some(value) => unsafe {
                std::env::set_var("SYNARA_HOME", value);
            },
            None => unsafe {
                std::env::remove_var("SYNARA_HOME");
            },
        }
        let _ = std::fs::remove_dir_all(&self.home);
    }
}
