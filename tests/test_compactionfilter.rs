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

mod util;

use pretty_assertions::assert_eq;

use rust_rocksdb::{CompactionDecision, DB, Options};
use util::DBPath;

#[cfg(test)]
#[allow(unused_variables)]
fn test_filter(level: u32, key: &[u8], value: &[u8]) -> CompactionDecision {
    use self::CompactionDecision::*;
    match key.first() {
        Some(&b'_') => Remove,
        Some(&b'%') => Change(b"secret"),
        _ => Keep,
    }
}

#[test]
fn compaction_filter_test() {
    let path = DBPath::new("_rust_rocksdb_filter_test");
    let mut opts = Options::default();
    opts.create_if_missing(true);
    opts.set_compaction_filter("test", test_filter);

    let rocksdb_other_dir = tempfile::tempdir().unwrap();
    let rocksdb_other = DB::open(&opts, rocksdb_other_dir.path()).unwrap();

    {
        let db = DB::open(&opts, &path).unwrap();
        let _ = db.put(b"k1", b"a");
        let _ = db.put(b"_k", b"b");
        let _ = db.put(b"%k", b"c");
        db.compact_range(None::<&[u8]>, None::<&[u8]>);
        assert_eq!(&*db.get(b"k1").unwrap().unwrap(), b"a");
        assert!(db.get(b"_k").unwrap().is_none());
        assert_eq!(&*db.get(b"%k").unwrap().unwrap(), b"secret");
    }

    // rocksdb_other must still work
    rocksdb_other.put(b"%k", b"c").unwrap();
    rocksdb_other.compact_range(None::<&[u8]>, None::<&[u8]>);
    assert_eq!(&*rocksdb_other.get(b"%k").unwrap().unwrap(), b"secret");
}

/// One filter set on the options is shared by every compaction that uses them, and
/// RocksDB runs those on several threads, so calls overlap. Opening two DBs from
/// the same `Options` and compacting both at once forces that overlap. The filter
/// waits inside its first call until the other thread is inside too, which can
/// only happen if nothing serializes the calls.
#[test]
fn direct_filter_is_called_from_several_threads_at_once() {
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Duration;

    #[derive(Default)]
    struct Overlap {
        inside: usize,
        overlapped: bool,
        timed_out: bool,
        calls: usize,
    }

    let state = Arc::new((Mutex::new(Overlap::default()), Condvar::new()));
    let filter_state = Arc::clone(&state);

    let mut opts = Options::default();
    opts.create_if_missing(true);
    opts.set_disable_auto_compactions(true);
    // Room for both manual compactions to run at the same time.
    opts.set_max_background_jobs(4);
    opts.set_compaction_filter("overlap", move |_level: u32, key: &[u8], _value: &[u8]| {
        let (lock, wake) = &*filter_state;
        let mut s = lock.lock().unwrap();
        s.calls += 1;
        s.inside += 1;
        if s.inside > 1 {
            s.overlapped = true;
            wake.notify_all();
        }
        if !s.overlapped && !s.timed_out {
            let (guard, wait) = wake
                .wait_timeout_while(s, Duration::from_secs(10), |s| !s.overlapped)
                .unwrap();
            s = guard;
            s.timed_out = wait.timed_out();
        }
        s.inside -= 1;
        if key == b"drop" {
            CompactionDecision::Remove
        } else {
            CompactionDecision::Keep
        }
    });

    let a_path = DBPath::new("_rust_rocksdb_direct_filter_overlap_a");
    let b_path = DBPath::new("_rust_rocksdb_direct_filter_overlap_b");
    let a = DB::open(&opts, &a_path).unwrap();
    let b = DB::open(&opts, &b_path).unwrap();
    for db in [&a, &b] {
        db.put(b"keep", b"v").unwrap();
        db.put(b"drop", b"v").unwrap();
        db.flush().unwrap();
    }

    std::thread::scope(|scope| {
        for db in [&a, &b] {
            scope.spawn(move || db.compact_range(None::<&[u8]>, None::<&[u8]>));
        }
    });

    {
        let s = state.0.lock().unwrap();
        assert_eq!(
            s.calls, 4,
            "each DB should run its two keys through the filter"
        );
        assert!(
            !s.timed_out,
            "the two compactions never called the filter together"
        );
        assert!(s.overlapped);
    }
    for db in [&a, &b] {
        assert_eq!(db.get(b"keep").unwrap().as_deref(), Some(&b"v"[..]));
        assert_eq!(db.get(b"drop").unwrap(), None);
    }
}
