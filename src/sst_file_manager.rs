use std::ptr::NonNull;
use std::sync::{Arc, Mutex, PoisonError};

use crate::env::Env;
use crate::ffi;

pub(crate) struct SstFileManagerWrapper {
    pub(crate) inner: NonNull<ffi::rocksdb_sst_file_manager_t>,
    // RocksDB's `DeleteScheduler::SetRateBytesPerSecond` checks and sets its
    // background thread without a lock, so two concurrent calls with a positive
    // rate can both start a thread, and replacing the first one while it is
    // still joinable calls `std::terminate`. Only the C API calls it, so this
    // lock serializes every caller.
    delete_rate_lock: Mutex<()>,
    pub(crate) _env: Env,
}

unsafe impl Send for SstFileManagerWrapper {}
unsafe impl Sync for SstFileManagerWrapper {}

impl Drop for SstFileManagerWrapper {
    fn drop(&mut self) {
        unsafe {
            ffi::rocksdb_sst_file_manager_destroy(self.inner.as_ptr());
        }
    }
}

#[derive(Clone)]
pub struct SstFileManager(pub(crate) Arc<SstFileManagerWrapper>);

impl SstFileManager {
    /// Creates a new `SstFileManager` using the default `Env`.
    ///
    /// SstFileManager tracks and controls total SST file space usage, enabling
    /// applications to cap disk utilization and throttle deletions.
    /// see [docs](https://github.com/facebook/rocksdb/wiki/SST-File-Manager) for more details.
    pub fn new() -> Self {
        Self::with_env(&Env::new().expect("Could not create default Env"))
    }

    /// Creates a new `SstFileManager` that tracks files through `env`.
    ///
    /// Use the same `Env` as the DB it is attached to, or the manager will look
    /// at a different filesystem than the one the DB writes to. The manager keeps
    /// its own reference to `env`.
    ///
    /// ```
    /// use rust_rocksdb::{Env, Options, SstFileManager};
    ///
    /// let env = Env::new().unwrap();
    /// let sst_file_manager = SstFileManager::with_env(&env);
    /// let mut opts = Options::default();
    /// opts.set_env(&env);
    /// opts.set_sst_file_manager(&sst_file_manager);
    /// ```
    pub fn with_env(env: &Env) -> Self {
        let inner = NonNull::new(unsafe { ffi::rocksdb_sst_file_manager_create(env.0.inner) })
            .expect("Could not create RocksDB sst file manager");
        SstFileManager(Arc::new(SstFileManagerWrapper {
            inner,
            delete_rate_lock: Mutex::new(()),
            _env: env.clone(),
        }))
    }

    /// Sets the maximum allowed total SST file size in bytes.
    pub fn set_max_allowed_space_usage(&self, bytes: u64) {
        unsafe {
            ffi::rocksdb_sst_file_manager_set_max_allowed_space_usage(self.0.inner.as_ptr(), bytes);
        }
    }

    /// Sets the compaction buffer size in bytes used by the manager for space accounting.
    pub fn set_compaction_buffer_size(&self, bytes: u64) {
        unsafe {
            ffi::rocksdb_sst_file_manager_set_compaction_buffer_size(self.0.inner.as_ptr(), bytes);
        }
    }

    /// Returns true if the total SST file size has reached or exceeded the configured limit.
    pub fn is_max_allowed_space_reached(&self) -> bool {
        unsafe { ffi::rocksdb_sst_file_manager_is_max_allowed_space_reached(self.0.inner.as_ptr()) }
    }

    /// Returns true if the space limit is reached, including compaction output under accounting.
    pub fn is_max_allowed_space_reached_including_compactions(&self) -> bool {
        unsafe {
            ffi::rocksdb_sst_file_manager_is_max_allowed_space_reached_including_compactions(
                self.0.inner.as_ptr(),
            )
        }
    }

    /// Returns the total size of SST files tracked by this manager in bytes.
    pub fn get_total_size(&self) -> u64 {
        unsafe { ffi::rocksdb_sst_file_manager_get_total_size(self.0.inner.as_ptr()) }
    }

    /// Returns the configured file deletion rate in bytes per second. Negative means unlimited.
    pub fn get_delete_rate_bytes_per_second(&self) -> i64 {
        unsafe {
            ffi::rocksdb_sst_file_manager_get_delete_rate_bytes_per_second(self.0.inner.as_ptr())
        }
    }

    /// Sets the file deletion rate in bytes per second. Use a negative value to disable limiting.
    pub fn set_delete_rate_bytes_per_second(&self, rate: i64) {
        let _guard = self
            .0
            .delete_rate_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        unsafe {
            ffi::rocksdb_sst_file_manager_set_delete_rate_bytes_per_second(
                self.0.inner.as_ptr(),
                rate,
            );
        }
    }

    /// Returns the maximum trash-to-DB size ratio used for trash space control.
    pub fn get_max_trash_db_ratio(&self) -> f64 {
        unsafe { ffi::rocksdb_sst_file_manager_get_max_trash_db_ratio(self.0.inner.as_ptr()) }
    }

    /// Sets the maximum trash-to-DB size ratio used for trash space control.
    ///
    /// `ratio` must not be negative: a negative or NaN `ratio` is clamped to `0`.
    pub fn set_max_trash_db_ratio(&self, ratio: f64) {
        // RocksDB asserts `ratio >= 0`, which aborts a debug build of a system
        // RocksDB.
        let ratio = ratio.max(0.0);
        unsafe {
            ffi::rocksdb_sst_file_manager_set_max_trash_db_ratio(self.0.inner.as_ptr(), ratio);
        }
    }

    /// Returns the total trash size tracked by this manager in bytes.
    pub fn get_total_trash_size(&self) -> u64 {
        unsafe { ffi::rocksdb_sst_file_manager_get_total_trash_size(self.0.inner.as_ptr()) }
    }
}

impl Default for SstFileManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};
    use std::thread;

    use super::SstFileManager;
    use crate::Env;

    #[test]
    fn negative_and_nan_trash_ratios_clamp_to_zero() {
        let manager = SstFileManager::new();
        manager.set_max_trash_db_ratio(-1.0);
        assert_eq!(manager.get_max_trash_db_ratio(), 0.0);
        manager.set_max_trash_db_ratio(0.5);
        manager.set_max_trash_db_ratio(f64::NAN);
        assert_eq!(manager.get_max_trash_db_ratio(), 0.0);
    }

    #[test]
    fn the_manager_keeps_its_env_alive() {
        let env = Env::new().unwrap();
        let manager = SstFileManager::with_env(&env);
        assert_eq!(Arc::strong_count(&env.0), 2);
        drop(manager);
        assert_eq!(Arc::strong_count(&env.0), 1);
    }

    // Without the lock, threads racing on a fresh manager can each start a
    // background deletion thread; the process aborts, and TSan reports the race.
    #[test]
    fn concurrent_delete_rate_updates_are_serialized() {
        for _ in 0..20 {
            let manager = SstFileManager::new();
            let barrier = Barrier::new(8);
            thread::scope(|scope| {
                for _ in 0..8 {
                    scope.spawn(|| {
                        barrier.wait();
                        manager.set_delete_rate_bytes_per_second(1 << 20);
                    });
                }
            });
            assert_eq!(manager.get_delete_rate_bytes_per_second(), 1 << 20);
        }
    }
}
