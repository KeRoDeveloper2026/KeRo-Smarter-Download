//! Locks that keep working after a thread panicked while holding them.
//!
//! A plain `lock().unwrap()` turns one panic into a panic in every later
//! user of the same lock: once a lock is poisoned, every `unwrap` on it
//! fails, even though the data behind it is usually fine. The data behind
//! our locks is always left in a usable state (lists, counters, settings),
//! so taking the lock over after a panic is safe — and much better than
//! the whole program falling over because one worker thread did.
//!
//! Use `lock_ok` / `read_ok` / `write_ok` instead of `lock().unwrap()`
//! and friends throughout the engine.

use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// `lock()` / `read()` / `write()` that recover from poisoning instead
/// of panicking: a poisoned lock hands over its data as it was left.
///
/// Each lock type supports its own methods: a `Mutex` has `lock_ok`, an
/// `RwLock` has `read_ok` and `write_ok`. Calling another lock type's
/// method is a programming error and panics with a clear message.
pub trait LockOk<T: ?Sized> {
    /// Lock a `Mutex`, taking over the data if a panicked thread held it.
    fn lock_ok(&self) -> MutexGuard<'_, T>;
    /// Take the read side of an `RwLock`, ignoring poisoning.
    fn read_ok(&self) -> RwLockReadGuard<'_, T>;
    /// Take the write side of an `RwLock`, ignoring poisoning.
    fn write_ok(&self) -> RwLockWriteGuard<'_, T>;
}

impl<T: ?Sized> LockOk<T> for Mutex<T> {
    fn lock_ok(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read_ok(&self) -> RwLockReadGuard<'_, T> {
        unreachable!("read_ok is only available on RwLock, not on Mutex")
    }

    fn write_ok(&self) -> RwLockWriteGuard<'_, T> {
        unreachable!("write_ok is only available on RwLock, not on Mutex")
    }
}

impl<T: ?Sized> LockOk<T> for RwLock<T> {
    fn lock_ok(&self) -> MutexGuard<'_, T> {
        unreachable!("lock_ok is only available on Mutex, not on RwLock")
    }

    fn read_ok(&self) -> RwLockReadGuard<'_, T> {
        self.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write_ok(&self) -> RwLockWriteGuard<'_, T> {
        self.write().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn poisoned_mutex_still_locks() {
        let m = Arc::new(Mutex::new(41));
        let m2 = Arc::clone(&m);
        let worker = std::thread::spawn(move || {
            let _guard = m2.lock().unwrap();
            panic!("worker died while holding the lock");
        });
        let _ = worker.join();
        assert!(m.is_poisoned(), "the panic must have poisoned the lock");
        // a plain lock().unwrap() would panic here; lock_ok must not
        let mut guard = m.lock_ok();
        *guard += 1;
        assert_eq!(*guard, 42);
    }

    #[test]
    fn poisoned_rwlock_still_reads_and_writes() {
        let lock = Arc::new(RwLock::new(vec![1, 2, 3]));
        let lock2 = Arc::clone(&lock);
        let worker = std::thread::spawn(move || {
            let _guard = lock2.write().unwrap();
            panic!("worker died while holding the write lock");
        });
        let _ = worker.join();
        assert!(lock.is_poisoned(), "the panic must have poisoned the lock");
        assert_eq!(*lock.read_ok(), vec![1, 2, 3]);
        lock.write_ok().push(4);
        assert_eq!(*lock.read_ok(), vec![1, 2, 3, 4]);
    }

    #[test]
    fn healthy_locks_behave_like_plain_ones() {
        let m = Mutex::new(String::from("a"));
        m.lock_ok().push('b');
        assert_eq!(*m.lock_ok(), "ab");
        let lock = RwLock::new(7);
        *lock.write_ok() += 1;
        assert_eq!(*lock.read_ok(), 8);
    }
}
