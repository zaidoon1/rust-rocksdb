// Copyright 2020 Tyler Neely
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
//

use libc::{c_char, c_int, c_uchar, c_void, size_t};
use std::ffi::{CStr, CString};
use std::slice;

/// Decision about how to handle compacting an object
///
/// This is returned by a compaction filter callback. Depending
/// on the value, the object may be kept, removed, or changed
/// in the database during a compaction.
pub enum Decision {
    /// Keep the old value
    Keep,
    /// Remove the object from the database
    Remove,
    /// Change the value for the key
    Change(&'static [u8]),
}

/// CompactionFilter allows an application to modify/delete a key-value at
/// the time of compaction.
pub trait CompactionFilter {
    /// The compaction process invokes this
    /// method for kv that is being compacted. The application can inspect
    /// the existing value of the key and make decision based on it.
    ///
    /// Key-Values that are results of merge operation during compaction are not
    /// passed into this function. Currently, when you have a mix of Put()s and
    /// Merge()s on a same key, we only guarantee to process the merge operands
    /// through the compaction filters. Put()s might be processed, or might not.
    ///
    /// When the value is to be preserved, the application has the option
    /// to modify the existing_value and pass it back through new_value.
    /// value_changed needs to be set to true in this case.
    ///
    /// Note that RocksDB snapshots (i.e. call GetSnapshot() API on a
    /// DB* object) will not guarantee to preserve the state of the DB with
    /// CompactionFilter. Data seen from a snapshot might disappear after a
    /// compaction finishes. If you use snapshots, think twice about whether you
    /// want to use compaction filter and whether you are using it in a safe way.
    ///
    /// If the CompactionFilter was created by a factory, then it will only ever
    /// be used by a single thread that is doing the compaction run, and this
    /// call does not need to be thread-safe.  However, multiple filters may be
    /// in existence and operating concurrently.
    fn filter(&mut self, level: u32, key: &[u8], value: &[u8]) -> Decision;

    /// Returns a name that identifies this compaction filter.
    /// The name will be printed to LOG file on start up for diagnosis.
    fn name(&self) -> &CStr;
}

/// Function to filter compaction with.
///
/// This function takes the level of compaction, the key, and the existing value
/// and returns the decision about how to handle the Key-Value pair.
///
/// RocksDB shares one filter set through
/// [Options::set_compaction_filter][set_compaction_filter] between every
/// compaction, and calls it from several threads at once when subcompactions or
/// concurrent compactions run. So the function is `Fn + Send + Sync`: state it
/// changes has to sit behind an atomic or a lock. For state that belongs to one
/// compaction, use a [`CompactionFilterFactory`](crate::compaction_filter_factory::CompactionFilterFactory)
/// instead, which hands each compaction its own filter.
///
/// A closure that mutates what it captures is refused:
///
/// ```compile_fail,E0525
/// # use rust_rocksdb::{CompactionDecision, Options};
/// let mut seen = 0_u64;
/// let mut opts = Options::default();
/// opts.set_compaction_filter("counter", move |_level: u32, _key: &[u8], _value: &[u8]| {
///     seen += 1;
///     CompactionDecision::Keep
/// });
/// ```
///
/// and so is one that captures something that is not `Sync`:
///
/// ```compile_fail,E0277
/// # use rust_rocksdb::{CompactionDecision, Options};
/// let seen = std::cell::Cell::new(0_u64);
/// let mut opts = Options::default();
/// opts.set_compaction_filter("counter", move |_level: u32, _key: &[u8], _value: &[u8]| {
///     seen.set(seen.get() + 1);
///     CompactionDecision::Keep
/// });
/// ```
///
/// An atomic works:
///
/// ```
/// # use rust_rocksdb::{CompactionDecision, Options};
/// use std::sync::atomic::{AtomicU64, Ordering};
///
/// let seen = AtomicU64::new(0);
/// let mut opts = Options::default();
/// opts.set_compaction_filter("counter", move |_level: u32, _key: &[u8], _value: &[u8]| {
///     seen.fetch_add(1, Ordering::Relaxed);
///     CompactionDecision::Keep
/// });
/// ```
///
/// [set_compaction_filter]: ../struct.Options.html#method.set_compaction_filter
pub trait CompactionFilterFn: Fn(u32, &[u8], &[u8]) -> Decision + Send + Sync {}
impl<F> CompactionFilterFn for F where F: Fn(u32, &[u8], &[u8]) -> Decision + Send + Sync + 'static {}

pub struct CompactionFilterCallback<F>
where
    F: CompactionFilterFn,
{
    pub name: CString,
    pub filter_fn: F,
}

impl<F> CompactionFilter for CompactionFilterCallback<F>
where
    F: CompactionFilterFn,
{
    fn name(&self) -> &CStr {
        self.name.as_c_str()
    }

    fn filter(&mut self, level: u32, key: &[u8], value: &[u8]) -> Decision {
        (self.filter_fn)(level, key, value)
    }
}

pub unsafe extern "C" fn destructor_callback<F>(raw_cb: *mut c_void)
where
    F: CompactionFilter,
{
    unsafe {
        drop(Box::from_raw(raw_cb as *mut F));
    }
}

pub unsafe extern "C" fn name_callback<F>(raw_cb: *mut c_void) -> *const c_char
where
    F: CompactionFilter,
{
    unsafe {
        let cb = &*(raw_cb as *mut F);
        cb.name().as_ptr()
    }
}

pub unsafe extern "C" fn filter_callback<F>(
    raw_cb: *mut c_void,
    level: c_int,
    raw_key: *const c_char,
    key_length: size_t,
    existing_value: *const c_char,
    value_length: size_t,
    new_value: *mut *mut c_char,
    new_value_length: *mut size_t,
    value_changed: *mut c_uchar,
) -> c_uchar
where
    F: CompactionFilter,
{
    unsafe {
        // This crate only uses it for filters a factory created, and RocksDB keeps
        // each of those on the one thread running its compaction, so nothing else
        // holds a reference while this one is live.
        let cb = &mut *(raw_cb as *mut F);
        let key = slice::from_raw_parts(raw_key.cast::<u8>(), key_length);
        let oldval = slice::from_raw_parts(existing_value.cast::<u8>(), value_length);
        let result = cb.filter(level as u32, key, oldval);
        write_decision(result, new_value, new_value_length, value_changed)
    }
}

/// Filter callback for a [`CompactionFilterCallback`] set directly on the options,
/// rather than made by a factory.
///
/// RocksDB shares such a filter between every compaction and can call it from
/// several threads at once, so this only ever takes a shared reference. That is
/// sound because `F` is `Fn + Sync`.
pub(crate) unsafe extern "C" fn shared_filter_callback<F>(
    raw_cb: *mut c_void,
    level: c_int,
    raw_key: *const c_char,
    key_length: size_t,
    existing_value: *const c_char,
    value_length: size_t,
    new_value: *mut *mut c_char,
    new_value_length: *mut size_t,
    value_changed: *mut c_uchar,
) -> c_uchar
where
    F: CompactionFilterFn,
{
    unsafe {
        let cb = &*(raw_cb.cast_const() as *const CompactionFilterCallback<F>);
        let key = slice::from_raw_parts(raw_key.cast::<u8>(), key_length);
        let oldval = slice::from_raw_parts(existing_value.cast::<u8>(), value_length);
        let result = (cb.filter_fn)(level as u32, key, oldval);
        write_decision(result, new_value, new_value_length, value_changed)
    }
}

/// Turns a [`Decision`] into the C callback's return value and out parameters.
///
/// This runs once per key a compaction sees, from callbacks that are generic and
/// so compiled in the caller's crate. `#[inline]` lets them inline it there
/// without LTO.
#[inline]
unsafe fn write_decision(
    decision: Decision,
    new_value: *mut *mut c_char,
    new_value_length: *mut size_t,
    value_changed: *mut c_uchar,
) -> c_uchar {
    match decision {
        Decision::Keep => 0,
        Decision::Remove => 1,
        Decision::Change(newval) => unsafe {
            *new_value = newval.as_ptr().cast_mut().cast::<c_char>();
            *new_value_length = newval.len() as size_t;
            *value_changed = 1_u8;
            0
        },
    }
}

#[cfg(test)]
#[allow(unused_variables)]
fn test_filter(level: u32, key: &[u8], value: &[u8]) -> Decision {
    use self::Decision::{Change, Keep, Remove};
    match key.first() {
        Some(&b'_') => Remove,
        Some(&b'%') => Change(b"secret"),
        _ => Keep,
    }
}

#[test]
fn compaction_filter_test() {
    use crate::{DB, Options};

    let tempdir = tempfile::Builder::new()
        .prefix("_rust_rocksdb_filter_test")
        .tempdir()
        .expect("Failed to create temporary path for the _rust_rocksdb_filter_test");
    let path = tempdir.path();
    let mut opts = Options::default();
    opts.create_if_missing(true);
    opts.set_compaction_filter("test", test_filter);
    {
        let db = DB::open(&opts, path).unwrap();
        let _r = db.put(b"k1", b"a");
        let _r = db.put(b"_k", b"b");
        let _r = db.put(b"%k", b"c");
        db.compact_range(None::<&[u8]>, None::<&[u8]>);
        assert_eq!(&*db.get(b"k1").unwrap().unwrap(), b"a");
        assert!(db.get(b"_k").unwrap().is_none());
        assert_eq!(&*db.get(b"%k").unwrap().unwrap(), b"secret");
    }
    let result = DB::destroy(&opts, path);
    assert!(result.is_ok());
}
