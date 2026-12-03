use std::ffi::OsStr;
use std::sync::{Mutex, MutexGuard, OnceLock};

use platform::env::EnvGuard as VarGuard;

fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Scoped environment guard for test-only mutations.
///
/// Holds the global environment lock for its lifetime. Each change is a
/// `platform::env::EnvGuard`; they are restored newest first on drop, so a
/// variable touched more than once ends at the value it had before the guard.
#[cfg(test)]
pub(crate) struct EnvGuard {
    vars: Vec<VarGuard>,
    _lock: MutexGuard<'static, ()>,
}

#[cfg(test)]
impl EnvGuard {
    /// Acquires the global environment lock and prepares to track mutations.
    pub(crate) fn new() -> Self {
        Self {
            vars: Vec::new(),
            _lock: env_lock().lock().expect("env lock poisoned"),
        }
    }

    /// Records the current value of an environment variable so it is restored on drop.
    pub(crate) fn track(&mut self, key: &'static str) {
        let guard = match std::env::var_os(key) {
            Some(value) => VarGuard::set(key, value),
            None => VarGuard::remove(key),
        };
        self.vars.push(guard);
    }

    /// Sets an environment variable, recording its previous value for restoration.
    pub(crate) fn set(&mut self, key: &'static str, value: impl AsRef<OsStr>) {
        self.vars.push(VarGuard::set(key, value));
    }

    /// Removes an environment variable while preserving its prior value.
    pub(crate) fn remove(&mut self, key: &'static str) {
        self.vars.push(VarGuard::remove(key));
    }
}

#[cfg(test)]
impl Drop for EnvGuard {
    fn drop(&mut self) {
        // A Vec drops front to back; restore newest first instead.
        while self.vars.pop().is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use super::{EnvGuard, VarGuard};

    fn churn(key: &'static str) {
        let mut env = EnvGuard::new();
        env.track(key);
        env.set(key, "first");
        env.remove(key);
        env.set(key, "second");
        assert_eq!(std::env::var(key).as_deref(), Ok("second"));
    }

    #[test]
    fn a_key_changed_several_times_is_restored_to_its_original_value() {
        const KEY: &str = "OC_RSYNC_XTASK_ENV_GUARD_PRESENT";
        let _outer = VarGuard::set(KEY, "original");
        churn(KEY);
        assert_eq!(std::env::var(KEY).as_deref(), Ok("original"));
    }

    #[test]
    fn a_key_absent_before_the_guard_is_absent_after_it() {
        const KEY: &str = "OC_RSYNC_XTASK_ENV_GUARD_ABSENT";
        churn(KEY);
        assert_eq!(std::env::var_os(KEY), None);
    }
}
