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

use std::sync::{
    Arc, Condvar, Mutex, PoisonError,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

use rust_rocksdb::{
    BlockBasedOptions, Cache, ColumnFamilyDescriptor, DB, DBPinnableBatch, DBPinnableSlice, Error,
    ErrorKind, MergeOperands, MultiThreaded, Options, ReadOptions, SnapshotWithThreadMode,
    ThreadMode, TransactionDB, TransactionDBOptions, TxnDBWritePolicy, statistics::Ticker,
};
use util::DBPath;

struct CountedKey {
    bytes: &'static [u8],
    calls: Arc<AtomicUsize>,
}

impl AsRef<[u8]> for CountedKey {
    fn as_ref(&self) -> &[u8] {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.bytes
    }
}

fn copied_values(results: Vec<Result<Option<DBPinnableSlice<'_>>, Error>>) -> Vec<Option<Vec<u8>>> {
    results
        .into_iter()
        .map(|result| result.unwrap().map(|value| value.to_vec()))
        .collect()
}

#[test]
fn multi_get_pinned_uses_one_native_batch() {
    let path = DBPath::new("_rust_rocksdb_multi_get_pinned_native_batch");
    let mut options = Options::default();
    options.create_if_missing(true);
    options.enable_statistics();
    let db = DB::open(&options, &path).unwrap();
    db.put(b"a", b"va").unwrap();
    db.put(b"c", b"vc").unwrap();

    let as_ref_calls = Arc::new(AtomicUsize::new(0));
    let keys = [b"c".as_slice(), b"missing", b"a", b"c"].map(|bytes| CountedKey {
        bytes,
        calls: Arc::clone(&as_ref_calls),
    });
    let calls_before = options.get_ticker_count(Ticker::NumberMultigetCalls);
    let keys_before = options.get_ticker_count(Ticker::NumberMultigetKeysRead);

    let values = copied_values(db.multi_get_pinned(keys));

    assert_eq!(
        values,
        vec![
            Some(b"vc".to_vec()),
            None,
            Some(b"va".to_vec()),
            Some(b"vc".to_vec()),
        ]
    );
    assert_eq!(as_ref_calls.load(Ordering::Relaxed), 4);
    assert_eq!(
        options.get_ticker_count(Ticker::NumberMultigetCalls) - calls_before,
        1
    );
    assert_eq!(
        options.get_ticker_count(Ticker::NumberMultigetKeysRead) - keys_before,
        4
    );
}

#[test]
fn multi_get_pinned_keeps_single_key_on_point_read_path() {
    let path = DBPath::new("_rust_rocksdb_multi_get_pinned_single_key");
    let mut options = Options::default();
    options.create_if_missing(true);
    options.enable_statistics();
    let db = DB::open(&options, &path).unwrap();
    db.put(b"a", b"va").unwrap();
    let calls_before = options.get_ticker_count(Ticker::NumberMultigetCalls);

    let values = copied_values(db.multi_get_pinned([b"a".as_slice()]));

    assert_eq!(values, vec![Some(b"va".to_vec())]);
    assert_eq!(
        options.get_ticker_count(Ticker::NumberMultigetCalls),
        calls_before
    );
}

#[test]
fn batched_multi_get_pinned_handles_sorted_duplicates_and_empty_input() {
    let path = DBPath::new("_rust_rocksdb_batched_multi_get_pinned_sorted");
    let mut options = Options::default();
    options.create_if_missing(true);
    options.enable_statistics();
    let db = DB::open(&options, &path).unwrap();
    db.put(b"a", b"va").unwrap();
    db.put(b"b", b"vb").unwrap();

    let mut results = db.batched_multi_get_pinned([b"a".as_slice(), b"a", b"b", b"z"], true);
    assert_eq!(results.len(), 4);
    assert!(results.pop().unwrap().unwrap().is_none());
    assert_eq!(results.pop().unwrap().unwrap().unwrap().as_ref(), b"vb");
    let second = results.pop().unwrap().unwrap().unwrap();
    let first = results.pop().unwrap().unwrap().unwrap();
    assert_eq!(first.as_ref(), b"va");
    drop(first);
    assert_eq!(second.as_ref(), b"va");

    let calls_before = options.get_ticker_count(Ticker::NumberMultigetCalls);
    let empty = db.batched_multi_get_pinned(Vec::<Vec<u8>>::new(), false);
    assert!(empty.is_empty());
    assert_eq!(
        options.get_ticker_count(Ticker::NumberMultigetCalls),
        calls_before
    );
}

#[test]
fn batched_multi_get_pinned_cf_honors_snapshot_and_column_family() {
    let path = DBPath::new("_rust_rocksdb_batched_multi_get_pinned_cf_snapshot");
    let mut options = Options::default();
    options.create_if_missing(true);
    options.create_missing_column_families(true);
    options.enable_statistics();
    let db = DB::open_cf_descriptors(
        &options,
        &path,
        [ColumnFamilyDescriptor::new("cf", Options::default())],
    )
    .unwrap();
    let cf = db.cf_handle("cf").unwrap();

    db.put(b"same", b"default").unwrap();
    db.put_cf(&cf, b"same", b"before").unwrap();
    let snapshot = db.snapshot();
    db.put_cf(&cf, b"same", b"after").unwrap();
    let mut readopts = ReadOptions::default();
    readopts.set_snapshot(&snapshot);
    let calls_before = options.get_ticker_count(Ticker::NumberMultigetCalls);

    let values = copied_values(db.batched_multi_get_pinned_cf_opt(
        &cf,
        [b"same".as_slice(), b"missing", b"same"],
        false,
        &readopts,
    ));

    assert_eq!(
        values,
        vec![Some(b"before".to_vec()), None, Some(b"before".to_vec()),]
    );
    assert_eq!(
        options.get_ticker_count(Ticker::NumberMultigetCalls) - calls_before,
        1
    );

    let calls_before = options.get_ticker_count(Ticker::NumberMultigetCalls);
    let empty = db.batched_multi_get_pinned_cf(&cf, Vec::<Vec<u8>>::new(), false);
    assert!(empty.is_empty());
    assert_eq!(
        options.get_ticker_count(Ticker::NumberMultigetCalls),
        calls_before
    );
}

fn failing_merge(_key: &[u8], _value: Option<&[u8]>, _operands: &MergeOperands) -> Option<Vec<u8>> {
    None
}

#[test]
fn batched_multi_get_pinned_preserves_mixed_results() {
    let path = DBPath::new("_rust_rocksdb_batched_multi_get_pinned_mixed");
    let mut options = Options::default();
    options.create_if_missing(true);
    options.set_merge_operator_associative("failing merge", failing_merge);
    let db = DB::open(&options, &path).unwrap();

    db.put(b"ok", b"value").unwrap();
    db.put(b"bad", b"base").unwrap();
    db.merge(b"bad", b"operand").unwrap();

    let results = db.batched_multi_get_pinned([b"ok".as_slice(), b"bad", b"missing"], false);

    assert_eq!(
        results[0].as_ref().unwrap().as_ref().unwrap().as_ref(),
        b"value"
    );
    let error = match &results[1] {
        Err(error) => error,
        Ok(_) => panic!("expected the failing merge to return an error"),
    };
    assert!(error.to_string().contains("Merge operator failed"));
    assert!(results[2].as_ref().unwrap().is_none());
}

#[test]
fn batch_owned_multiget_borrows_values_without_per_key_handles() {
    let path = DBPath::new("_rust_rocksdb_batch_owned_multiget");
    let mut options = Options::default();
    options.create_if_missing(true);
    options.set_merge_operator_associative("failing merge", failing_merge);
    let db = DB::open(&options, &path).unwrap();

    db.put(b"a", b"value-a").unwrap();
    db.put(b"empty", b"").unwrap();
    db.put(b"bad", b"base").unwrap();
    db.merge(b"bad", b"operand").unwrap();

    let batch = db
        .batched_multi_get_pinned_batch(
            [b"a".as_slice(), b"empty", b"missing", b"bad", b"a"],
            false,
        )
        .unwrap();

    assert_eq!(batch.len(), 5);
    assert!(!batch.is_empty());
    assert_eq!(batch.get(0).unwrap().unwrap().unwrap(), b"value-a");
    assert_eq!(batch.get(1).unwrap().unwrap().unwrap(), b"");
    assert!(batch.get(2).unwrap().unwrap().is_none());
    assert!(
        batch
            .get(3)
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("Merge operator failed")
    );
    assert_eq!(batch.get(4).unwrap().unwrap().unwrap(), b"value-a");
    assert!(batch.get(5).is_none());

    let values = batch
        .iter()
        .map(|result| result.map(|value| value.map(<[u8]>::to_vec)))
        .collect::<Vec<_>>();
    assert_eq!(
        values[0].as_ref().unwrap().as_deref(),
        Some(b"value-a".as_slice())
    );
    assert_eq!(values[1].as_ref().unwrap().as_deref(), Some(b"".as_slice()));
    assert!(values[2].as_ref().unwrap().is_none());
    assert!(values[3].is_err());
    assert_eq!(
        values[4].as_ref().unwrap().as_deref(),
        Some(b"value-a".as_slice())
    );

    let empty = db
        .batched_multi_get_pinned_batch(Vec::<Vec<u8>>::new(), false)
        .unwrap();
    assert!(empty.is_empty());
    assert_eq!(empty.iter().len(), 0);
}

#[test]
fn transaction_db_batched_multi_get_pinned_handles_sorted_duplicates_and_empty_input() {
    let path = DBPath::new("_rust_rocksdb_txn_db_batched_multi_get_pinned_sorted");
    let mut options = Options::default();
    options.create_if_missing(true);
    options.enable_statistics();
    // `open` with no column families, so the default one is not in the crate's
    // handle map and has to be looked up through the base DB.
    let db: TransactionDB =
        TransactionDB::open(&options, &TransactionDBOptions::default(), &path).unwrap();
    db.put(b"a", b"va").unwrap();
    db.put(b"b", b"vb").unwrap();

    let calls_before = options.get_ticker_count(Ticker::NumberMultigetCalls);
    let mut results = db.batched_multi_get_pinned([b"a".as_slice(), b"a", b"b", b"z"], true);
    assert_eq!(
        options.get_ticker_count(Ticker::NumberMultigetCalls) - calls_before,
        1,
        "four keys should take one native MultiGet"
    );
    assert_eq!(results.len(), 4);
    assert!(results.pop().unwrap().unwrap().is_none());
    assert_eq!(results.pop().unwrap().unwrap().unwrap().as_ref(), b"vb");
    let second = results.pop().unwrap().unwrap().unwrap();
    let first = results.pop().unwrap().unwrap().unwrap();
    assert_eq!(first.as_ref(), b"va");
    drop(first);
    assert_eq!(second.as_ref(), b"va");

    // RocksDB returns before counting a call when it gets no keys, so no
    // ticker can tell whether the Rust side skipped the call. Only the result
    // is observable.
    let empty = db.batched_multi_get_pinned(Vec::<Vec<u8>>::new(), false);
    assert!(empty.is_empty());
}

#[test]
fn transaction_db_batched_multi_get_pinned_cf_honors_snapshot_and_column_family() {
    let path = DBPath::new("_rust_rocksdb_txn_db_batched_multi_get_pinned_cf_snapshot");
    let mut options = Options::default();
    options.create_if_missing(true);
    options.create_missing_column_families(true);
    options.enable_statistics();
    let db: TransactionDB = TransactionDB::open_cf_descriptors(
        &options,
        &TransactionDBOptions::default(),
        &path,
        [ColumnFamilyDescriptor::new("cf", Options::default())],
    )
    .unwrap();
    let cf = db.cf_handle("cf").unwrap();

    db.put(b"same", b"default").unwrap();
    db.put_cf(&cf, b"same", b"before").unwrap();
    let snapshot = db.snapshot();
    db.put_cf(&cf, b"same", b"after").unwrap();
    db.put(b"same", b"default-after").unwrap();
    let mut readopts = ReadOptions::default();
    readopts.set_snapshot(&snapshot);

    let calls_before = options.get_ticker_count(Ticker::NumberMultigetCalls);
    let values = copied_values(db.batched_multi_get_pinned_cf_opt(
        &cf,
        [b"same".as_slice(), b"missing", b"same"],
        false,
        &readopts,
    ));
    assert_eq!(
        values,
        vec![Some(b"before".to_vec()), None, Some(b"before".to_vec())]
    );
    assert_eq!(
        options.get_ticker_count(Ticker::NumberMultigetCalls) - calls_before,
        1
    );

    // Without a column family the default one is read, not `cf`, and the
    // snapshot still applies.
    let values = copied_values(db.batched_multi_get_pinned_opt(
        [b"same".as_slice(), b"missing"],
        false,
        &readopts,
    ));
    assert_eq!(values, vec![Some(b"default".to_vec()), None]);
    let values = copied_values(db.batched_multi_get_pinned_cf(&cf, [b"same"], false));
    assert_eq!(values, vec![Some(b"after".to_vec())]);

    let calls_before = options.get_ticker_count(Ticker::NumberMultigetCalls);
    let empty = db.batched_multi_get_pinned_cf(&cf, Vec::<Vec<u8>>::new(), false);
    assert!(empty.is_empty());
    assert_eq!(
        options.get_ticker_count(Ticker::NumberMultigetCalls),
        calls_before
    );
}

#[test]
fn transaction_db_batched_multi_get_pinned_preserves_mixed_results() {
    let path = DBPath::new("_rust_rocksdb_txn_db_batched_multi_get_pinned_mixed");
    let mut options = Options::default();
    options.create_if_missing(true);
    options.set_merge_operator_associative("failing merge", failing_merge);
    let db: TransactionDB =
        TransactionDB::open(&options, &TransactionDBOptions::default(), &path).unwrap();

    db.put(b"ok", b"value").unwrap();
    db.put(b"bad", b"base").unwrap();
    db.merge(b"bad", b"operand").unwrap();

    let results = db.batched_multi_get_pinned([b"ok".as_slice(), b"bad", b"missing"], false);

    assert_eq!(results.len(), 3);
    assert_eq!(
        results[0].as_ref().unwrap().as_ref().unwrap().as_ref(),
        b"value"
    );
    let error = match &results[1] {
        Err(error) => error,
        Ok(_) => panic!("expected the failing merge to return an error"),
    };
    assert!(error.to_string().contains("Merge operator failed"));
    assert!(results[2].as_ref().unwrap().is_none());
}

#[test]
fn transaction_db_batched_multi_get_pinned_does_not_see_uncommitted_writes() {
    let path = DBPath::new("_rust_rocksdb_txn_db_batched_multi_get_pinned_uncommitted");
    let db: TransactionDB = TransactionDB::open_default(&path).unwrap();
    db.put(b"k", b"committed").unwrap();

    let txn = db.transaction();
    txn.put(b"k", b"pending").unwrap();
    txn.put(b"new", b"pending").unwrap();
    assert_eq!(
        copied_values(db.batched_multi_get_pinned([b"k".as_slice(), b"new"], false)),
        vec![Some(b"committed".to_vec()), None]
    );

    txn.commit().unwrap();
    assert_eq!(
        copied_values(db.batched_multi_get_pinned([b"k".as_slice(), b"new"], false)),
        vec![Some(b"pending".to_vec()), Some(b"pending".to_vec())]
    );
}

#[test]
fn transaction_db_batch_owned_multiget_borrows_values_without_per_key_handles() {
    let path = DBPath::new("_rust_rocksdb_txn_db_batch_owned_multiget");
    let mut options = Options::default();
    options.create_if_missing(true);
    options.enable_statistics();
    options.set_merge_operator_associative("failing merge", failing_merge);
    let db: TransactionDB =
        TransactionDB::open(&options, &TransactionDBOptions::default(), &path).unwrap();

    db.put(b"a", b"value-a").unwrap();
    db.put(b"empty", b"").unwrap();
    db.put(b"bad", b"base").unwrap();
    db.merge(b"bad", b"operand").unwrap();

    let calls_before = options.get_ticker_count(Ticker::NumberMultigetCalls);
    let batch = db
        .batched_multi_get_pinned_batch(
            [b"a".as_slice(), b"empty", b"missing", b"bad", b"a"],
            false,
        )
        .unwrap();
    assert_eq!(
        options.get_ticker_count(Ticker::NumberMultigetCalls) - calls_before,
        1
    );

    assert_eq!(batch.len(), 5);
    assert_eq!(batch.get(0).unwrap().unwrap().unwrap(), b"value-a");
    assert_eq!(batch.get(1).unwrap().unwrap().unwrap(), b"");
    assert!(batch.get(2).unwrap().unwrap().is_none());
    assert!(
        batch
            .get(3)
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("Merge operator failed")
    );
    assert_eq!(batch.get(4).unwrap().unwrap().unwrap(), b"value-a");
    assert!(batch.get(5).is_none());

    let empty = db
        .batched_multi_get_pinned_batch(Vec::<Vec<u8>>::new(), false)
        .unwrap();
    assert!(empty.is_empty());
}

#[test]
fn transaction_db_batch_owned_multiget_reads_the_right_column_family_and_snapshot() {
    let path = DBPath::new("_rust_rocksdb_txn_db_batch_owned_multiget_cf");
    let mut options = Options::default();
    options.create_if_missing(true);
    options.create_missing_column_families(true);
    let db: TransactionDB = TransactionDB::open_cf_descriptors(
        &options,
        &TransactionDBOptions::default(),
        &path,
        [ColumnFamilyDescriptor::new("cf", Options::default())],
    )
    .unwrap();
    let cf = db.cf_handle("cf").unwrap();

    db.put(b"same", b"default").unwrap();
    db.put_cf(&cf, b"same", b"before").unwrap();
    let snapshot = db.snapshot();
    db.put_cf(&cf, b"same", b"after").unwrap();
    db.put(b"same", b"default-after").unwrap();
    let mut readopts = ReadOptions::default();
    readopts.set_snapshot(&snapshot);

    let batch_values = |batch: rust_rocksdb::DBPinnableBatch<'_>| -> Vec<Option<Vec<u8>>> {
        batch
            .iter()
            .map(|result| result.unwrap().map(<[u8]>::to_vec))
            .collect()
    };

    let batch = db
        .batched_multi_get_pinned_batch_cf_opt(
            &cf,
            [b"same".as_slice(), b"missing"],
            false,
            &readopts,
        )
        .unwrap();
    assert_eq!(batch_values(batch), vec![Some(b"before".to_vec()), None]);

    let batch = db
        .batched_multi_get_pinned_batch_opt([b"same".as_slice()], false, &readopts)
        .unwrap();
    assert_eq!(batch_values(batch), vec![Some(b"default".to_vec())]);

    let batch = db
        .batched_multi_get_pinned_batch_cf(&cf, [b"same"], false)
        .unwrap();
    assert_eq!(batch_values(batch), vec![Some(b"after".to_vec())]);
}

/// Under WritePrepared, `prepare` writes the transaction's data into the DB
/// before it commits, and only `TransactionDB::MultiGet` knows to hide it. Both
/// batched APIs have to reach that override rather than the base DB's.
#[test]
fn write_prepared_batched_reads_hide_prepared_writes() {
    let path = DBPath::new("_rust_rocksdb_txn_db_batched_write_prepared");
    let mut options = Options::default();
    options.create_if_missing(true);
    let mut txn_db_opts = TransactionDBOptions::default();
    txn_db_opts.set_write_policy(TxnDBWritePolicy::WritePrepared);
    let db: TransactionDB = TransactionDB::open(&options, &txn_db_opts, &path).unwrap();
    db.put(b"k", b"committed").unwrap();

    let txn = db.transaction();
    txn.set_name(b"prepared").unwrap();
    txn.put(b"k", b"prepared").unwrap();
    txn.put(b"new", b"prepared").unwrap();
    txn.prepare().unwrap();

    let keys = [b"k".as_slice(), b"new"];
    let expected_before = vec![Some(b"committed".to_vec()), None];
    assert_eq!(
        copied_values(db.batched_multi_get_pinned(keys, false)),
        expected_before
    );
    let batch = db.batched_multi_get_pinned_batch(keys, false).unwrap();
    let values: Vec<_> = batch
        .iter()
        .map(|result| result.unwrap().map(<[u8]>::to_vec))
        .collect();
    assert_eq!(values, expected_before);
    drop(batch);

    txn.commit().unwrap();
    let expected_after = vec![Some(b"prepared".to_vec()), Some(b"prepared".to_vec())];
    assert_eq!(
        copied_values(db.batched_multi_get_pinned(keys, false)),
        expected_after
    );
    let batch = db.batched_multi_get_pinned_batch(keys, false).unwrap();
    let values: Vec<_> = batch
        .iter()
        .map(|result| result.unwrap().map(<[u8]>::to_vec))
        .collect();
    assert_eq!(values, expected_after);
}

/// Keys passed in descending order, each with a 10-byte value.
const DESCENDING_KEYS: [&[u8]; 3] = [b"c", b"b", b"a"];
const TEN_BYTES: &[u8] = b"0123456789";

/// The order RocksDB reads keys in, made observable.
///
/// Once the values read so far exceed `value_size_soft_limit`, every key not
/// yet read comes back `Aborted` (`options.h`), and with `sorted_input =
/// false` RocksDB sorts the keys before reading them. At a limit of 15 bytes
/// it reads `a` (10 bytes) and `b` (20 > 15) and aborts `c`, wherever `c` sits
/// in the input. Had the flag not reached RocksDB, it would read the keys in
/// input order and abort `a` instead. Nothing else tells the two apart: with
/// this RocksDB, unsorted keys wrongly declared sorted are still found.
fn soft_limit_readopts() -> ReadOptions {
    let mut readopts = ReadOptions::default();
    readopts.set_value_size_soft_limit(15);
    readopts
}

type Outcome = Result<Option<Vec<u8>>, ErrorKind>;

fn sorted_read_outcome() -> Vec<Outcome> {
    vec![
        Err(ErrorKind::Aborted),
        Ok(Some(TEN_BYTES.to_vec())),
        Ok(Some(TEN_BYTES.to_vec())),
    ]
}

fn per_key_outcome(results: Vec<Result<Option<DBPinnableSlice<'_>>, Error>>) -> Vec<Outcome> {
    results
        .into_iter()
        .map(|result| {
            result
                .map(|value| value.map(|value| value.to_vec()))
                .map_err(|error| error.kind())
        })
        .collect()
}

fn batch_outcome(batch: &DBPinnableBatch<'_>) -> Vec<Outcome> {
    batch
        .iter()
        .map(|result| {
            result
                .map(|value| value.map(<[u8]>::to_vec))
                .map_err(|error| error.kind())
        })
        .collect()
}

#[test]
fn batched_multi_get_pinned_sorts_unsorted_keys_before_reading() {
    let path = DBPath::new("_rust_rocksdb_multi_get_pinned_sorts_unsorted_keys");
    let db = DB::open_default(&path).unwrap();
    for key in DESCENDING_KEYS {
        db.put(key, TEN_BYTES).unwrap();
    }
    let readopts = soft_limit_readopts();

    assert_eq!(
        per_key_outcome(db.batched_multi_get_pinned_opt(DESCENDING_KEYS, false, &readopts)),
        sorted_read_outcome()
    );
    let batch = db
        .batched_multi_get_pinned_batch_opt(DESCENDING_KEYS, false, &readopts)
        .unwrap();
    assert_eq!(batch_outcome(&batch), sorted_read_outcome());
}

#[test]
fn transaction_db_batched_multi_get_pinned_sorts_unsorted_keys_before_reading() {
    let path = DBPath::new("_rust_rocksdb_txn_db_multi_get_pinned_sorts_unsorted_keys");
    let mut options = Options::default();
    options.create_if_missing(true);
    let db: TransactionDB =
        TransactionDB::open(&options, &TransactionDBOptions::default(), &path).unwrap();
    for key in DESCENDING_KEYS {
        db.put(key, TEN_BYTES).unwrap();
    }
    let readopts = soft_limit_readopts();

    assert_eq!(
        per_key_outcome(db.batched_multi_get_pinned_opt(DESCENDING_KEYS, false, &readopts)),
        sorted_read_outcome()
    );
    let batch = db
        .batched_multi_get_pinned_batch_opt(DESCENDING_KEYS, false, &readopts)
        .unwrap();
    assert_eq!(batch_outcome(&batch), sorted_read_outcome());
}

/// Where [`MidRead`]'s two threads are in their handshake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    /// The read is stopped inside the merge of `a`.
    ReaderWaiting,
    /// The other thread has done its part, so the read can go on.
    OtherDone,
}

struct MidReadState {
    armed: AtomicBool,
    /// Set by a read that stopped waiting for the other thread.
    reader_gave_up: AtomicBool,
    phase: Mutex<Phase>,
    changed: Condvar,
    timeout: Duration,
}

/// Runs something on another thread while a read is part-way through `a` and
/// `b`.
///
/// `a` holds a merge operand, so reading it runs the merge operator on the
/// reading thread. When armed, the operator blocks there until the other
/// thread is done.
#[derive(Clone)]
struct MidRead(Arc<MidReadState>);

impl Default for MidRead {
    fn default() -> Self {
        Self::with_timeout(Duration::from_secs(10))
    }
}

/// Takes the lock even if a thread panicked holding it.
fn lock_phase(phase: &Mutex<Phase>) -> std::sync::MutexGuard<'_, Phase> {
    phase.lock().unwrap_or_else(PoisonError::into_inner)
}

impl MidRead {
    fn with_timeout(timeout: Duration) -> Self {
        Self(Arc::new(MidReadState {
            armed: AtomicBool::new(false),
            reader_gave_up: AtomicBool::new(false),
            phase: Mutex::new(Phase::Idle),
            changed: Condvar::new(),
            timeout,
        }))
    }

    /// The merge operator. RocksDB calls it from an `extern "C"` function, and
    /// a panic unwinding out of one aborts the whole test binary. So nothing
    /// here may panic: a poisoned lock is taken over, and a timeout is left for
    /// [`Self::during_read`] to report once the read has returned.
    fn merge(&self, existing: Option<&[u8]>, operands: &MergeOperands) -> Option<Vec<u8>> {
        let state = &*self.0;
        if state.armed.swap(false, Ordering::SeqCst) {
            let mut phase = lock_phase(&state.phase);
            *phase = Phase::ReaderWaiting;
            state.changed.notify_all();
            let (_phase, wait) = state
                .changed
                .wait_timeout_while(phase, state.timeout, |phase| *phase != Phase::OtherDone)
                .unwrap_or_else(PoisonError::into_inner);
            if wait.timed_out() {
                state.reader_gave_up.store(true, Ordering::SeqCst);
            }
        }
        let mut merged = existing.unwrap_or_default().to_vec();
        for operand in operands {
            merged.extend_from_slice(operand);
        }
        Some(merged)
    }

    /// Runs `read`, and `during` on another thread while `read` is inside the
    /// merge of `a`.
    fn during_read<R>(&self, during: impl FnOnce() + Send, read: impl FnOnce() -> R) -> R {
        let state = &*self.0;
        *lock_phase(&state.phase) = Phase::Idle;
        state.reader_gave_up.store(false, Ordering::SeqCst);
        state.armed.store(true, Ordering::SeqCst);
        let result = std::thread::scope(|scope| {
            let other = scope.spawn(|| {
                let (phase, wait) = state
                    .changed
                    .wait_timeout_while(lock_phase(&state.phase), state.timeout, |phase| {
                        *phase != Phase::ReaderWaiting
                    })
                    .unwrap_or_else(PoisonError::into_inner);
                drop(phase);
                assert!(!wait.timed_out(), "the read never reached the merge of `a`");
                during();
                *lock_phase(&state.phase) = Phase::OtherDone;
                state.changed.notify_all();
            });
            let result = read();
            // Joined here so its own panic, not `scope`'s generic one, fails
            // the test.
            if let Err(panic) = other.join() {
                std::panic::resume_unwind(panic);
            }
            result
        });
        assert!(
            !state.reader_gave_up.load(Ordering::SeqCst),
            "the read stopped waiting before the other thread was done"
        );
        result
    }

    /// Runs `read` with `b = "old"`, committing `b = "new"` while `read` is
    /// inside the merge of `a`.
    fn read_during_commit<T: ThreadMode>(
        &self,
        db: &TransactionDB<T>,
        read: impl FnOnce() -> Vec<Option<Vec<u8>>>,
    ) -> Vec<Option<Vec<u8>>> {
        db.put(b"b", b"old").unwrap();
        self.during_read(|| db.put(b"b", b"new").unwrap(), read)
    }
}

/// A TransactionDB whose merge operator is `handshake`, with `a` = base + op.
fn open_mid_read_db<T: ThreadMode>(
    path: &DBPath,
    policy: TxnDBWritePolicy,
    handshake: &MidRead,
) -> TransactionDB<T> {
    let mut options = Options::default();
    options.create_if_missing(true);
    let merge = handshake.clone();
    options.set_merge_operator_associative("mid-read", move |_, existing, operands| {
        merge.merge(existing, operands)
    });
    let db = open_txn_db(path, policy, &options);
    db.put(b"a", b"base").unwrap();
    db.merge(b"a", b"+op").unwrap();
    db
}

/// A failure on the other thread must fail one test, not abort the binary
/// from inside the merge callback.
#[test]
#[should_panic(expected = "the other thread failed")]
fn mid_read_reports_a_failure_of_the_other_thread() {
    let path = DBPath::new("_rust_rocksdb_mid_read_other_thread_fails");
    let handshake = MidRead::with_timeout(Duration::from_millis(200));
    let db: TransactionDB = open_mid_read_db(&path, TxnDBWritePolicy::WriteCommitted, &handshake);
    handshake.during_read(
        || panic!("the other thread failed"),
        || db.batched_multi_get_pinned([b"a".as_slice()], true).len(),
    );
}

#[test]
#[should_panic(expected = "the read stopped waiting before the other thread was done")]
fn mid_read_reports_a_read_that_gave_up_waiting() {
    let path = DBPath::new("_rust_rocksdb_mid_read_reader_gives_up");
    let handshake = MidRead::with_timeout(Duration::from_millis(200));
    let db: TransactionDB = open_mid_read_db(&path, TxnDBWritePolicy::WriteCommitted, &handshake);
    handshake.during_read(
        || std::thread::sleep(Duration::from_millis(600)),
        || db.batched_multi_get_pinned([b"a".as_slice()], true).len(),
    );
}

/// Read options carrying `snapshot`, if there is one. Checks first that `db`
/// holds that snapshot and no other, so the reads without one run with no
/// snapshot in the DB at all.
fn read_options_with(
    db: &TransactionDB<MultiThreaded>,
    snapshot: Option<&SnapshotWithThreadMode<'_, TransactionDB<MultiThreaded>>>,
) -> ReadOptions {
    assert_eq!(
        db.property_int_value("rocksdb.num-snapshots").unwrap(),
        Some(u64::from(snapshot.is_some())),
        "snapshots in the DB before the read"
    );
    let mut readopts = ReadOptions::default();
    if let Some(snapshot) = snapshot {
        readopts.set_snapshot(snapshot);
    }
    readopts
}

/// The values of `a` and `b`, read per key and then batch-owned, each while
/// `b = "new"` is committed part-way through the read. With `with_snapshot`,
/// each read gets a snapshot taken just before it starts.
fn reads_during_commit(
    handshake: &MidRead,
    db: &TransactionDB<MultiThreaded>,
    with_snapshot: bool,
) -> [Vec<Option<Vec<u8>>>; 2] {
    let keys = [b"a".as_slice(), b"b"];
    let per_key = handshake.read_during_commit(db, || {
        let snapshot = with_snapshot.then(|| db.snapshot());
        let readopts = read_options_with(db, snapshot.as_ref());
        copied_values(db.batched_multi_get_pinned_opt(keys, true, &readopts))
    });
    let batch = handshake.read_during_commit(db, || {
        let snapshot = with_snapshot.then(|| db.snapshot());
        let readopts = read_options_with(db, snapshot.as_ref());
        batch_values(
            &db.batched_multi_get_pinned_batch_opt(keys, true, &readopts)
                .unwrap(),
        )
    });
    [per_key, batch]
}

#[test]
fn transaction_db_batched_reads_see_one_point_in_time_under_every_write_policy() {
    for policy in ALL_WRITE_POLICIES {
        let path = DBPath::new(&format!(
            "_rust_rocksdb_txn_db_batched_point_in_time_{policy:?}"
        ));
        let handshake = MidRead::default();
        // `property_int_value` is on the multi-threaded TransactionDB.
        let db = open_mid_read_db::<MultiThreaded>(&path, policy, &handshake);

        // db.h promises MultiGet "a consistent Get of many keys ... without
        // the need for an explicit snapshot": `b` as it was when the call
        // started, not the value committed while `a` was being read.
        let one_point = vec![Some(b"base+op".to_vec()), Some(b"old".to_vec())];
        // What reading each key at its own latest sequence number gives.
        let key_by_key = vec![Some(b"base+op".to_vec()), Some(b"new".to_vec())];
        let without_snapshot = if db.batched_multi_get_is_point_in_time() {
            &one_point
        } else {
            &key_by_key
        };
        let [per_key, batch] = reads_during_commit(&handshake, &db, false);
        assert_eq!(
            &per_key, without_snapshot,
            "per-key results under {policy:?}"
        );
        assert_eq!(
            &batch, without_snapshot,
            "batch-owned results under {policy:?}"
        );

        // With a snapshot from the caller, every build reads at one point.
        let [per_key, batch] = reads_during_commit(&handshake, &db, true);
        assert_eq!(
            per_key, one_point,
            "per-key results with a snapshot under {policy:?}"
        );
        assert_eq!(
            batch, one_point,
            "batch-owned results with a snapshot under {policy:?}"
        );
        assert_eq!(
            db.get(b"b").unwrap(),
            Some(b"new".to_vec()),
            "the write did commit"
        );
    }
}

/// How many snapshots `db` holds while `read` is inside the merge of `a`.
fn snapshots_mid_read(
    handshake: &MidRead,
    db: &TransactionDB<MultiThreaded>,
    read: impl FnOnce(),
) -> u64 {
    let mut held = None;
    handshake.during_read(
        || held = db.property_int_value("rocksdb.num-snapshots").unwrap(),
        read,
    );
    held.expect("rocksdb.num-snapshots is an integer property")
}

#[test]
fn transaction_db_batched_reads_hold_a_snapshot_only_for_two_keys_or_more() {
    // One key is read at one point in time anyway, and under WritePrepared
    // taking a snapshot locks the DB mutex.
    for policy in ALL_WRITE_POLICIES {
        let path = DBPath::new(&format!(
            "_rust_rocksdb_txn_db_batched_snapshot_per_size_{policy:?}"
        ));
        let handshake = MidRead::default();
        // `property_int_value` is on the multi-threaded TransactionDB.
        let db = open_mid_read_db::<MultiThreaded>(&path, policy, &handshake);
        db.put(b"b", b"vb").unwrap();
        for keys in [&[b"a".as_slice()][..], &[b"a".as_slice(), b"b"]] {
            // A system RocksDB takes none; see `batched_multi_get_is_point_in_time`.
            let expected = u64::from(
                policy != TxnDBWritePolicy::WriteCommitted
                    && keys.len() > 1
                    && db.batched_multi_get_is_point_in_time(),
            );
            let per_key = snapshots_mid_read(&handshake, &db, || {
                copied_values(db.batched_multi_get_pinned(keys, true));
            });
            assert_eq!(
                per_key,
                expected,
                "per-key read of {} keys under {policy:?}",
                keys.len()
            );
            let batch = snapshots_mid_read(&handshake, &db, || {
                db.batched_multi_get_pinned_batch(keys, true).unwrap();
            });
            assert_eq!(
                batch,
                expected,
                "batch read of {} keys under {policy:?}",
                keys.len()
            );
        }
    }
}

const ALL_WRITE_POLICIES: [TxnDBWritePolicy; 3] = [
    TxnDBWritePolicy::WriteCommitted,
    TxnDBWritePolicy::WritePrepared,
    TxnDBWritePolicy::WriteUnprepared,
];

fn open_txn_db<T: ThreadMode>(
    path: &DBPath,
    policy: TxnDBWritePolicy,
    options: &Options,
) -> TransactionDB<T> {
    let mut txn_db_opts = TransactionDBOptions::default();
    txn_db_opts.set_write_policy(policy);
    TransactionDB::open(options, &txn_db_opts, path).unwrap()
}

fn batch_values(batch: &DBPinnableBatch<'_>) -> Vec<Option<Vec<u8>>> {
    batch
        .iter()
        .map(|result| result.unwrap().map(<[u8]>::to_vec))
        .collect()
}

#[test]
fn transaction_db_batched_reads_keep_an_explicit_snapshot_under_every_write_policy() {
    // The snapshot these reads take for themselves must not replace one the
    // caller set.
    for policy in ALL_WRITE_POLICIES {
        let path = DBPath::new(&format!("_rust_rocksdb_txn_db_batched_explicit_{policy:?}"));
        let mut options = Options::default();
        options.create_if_missing(true);
        let db: TransactionDB = open_txn_db(&path, policy, &options);
        db.put(b"k", b"before").unwrap();
        let snapshot = db.snapshot();
        db.put(b"k", b"after").unwrap();
        let mut readopts = ReadOptions::default();
        readopts.set_snapshot(&snapshot);

        let expected = vec![Some(b"before".to_vec())];
        assert_eq!(
            copied_values(db.batched_multi_get_pinned_opt([b"k"], false, &readopts)),
            expected,
            "per-key results under {policy:?}"
        );
        let batch = db
            .batched_multi_get_pinned_batch_opt([b"k"], false, &readopts)
            .unwrap();
        assert_eq!(
            batch_values(&batch),
            expected,
            "batch-owned results under {policy:?}"
        );
    }
}

#[test]
fn transaction_db_batched_reads_release_the_snapshot_they_take() {
    for policy in ALL_WRITE_POLICIES {
        let path = DBPath::new(&format!("_rust_rocksdb_txn_db_batched_release_{policy:?}"));
        let mut options = Options::default();
        options.create_if_missing(true);
        // `property_int_value` is on the multi-threaded TransactionDB.
        let db = open_txn_db::<MultiThreaded>(&path, policy, &options);
        db.put(b"k", b"v").unwrap();
        let snapshots = || db.property_int_value("rocksdb.num-snapshots").unwrap();
        assert_eq!(snapshots(), Some(0));

        for _ in 0..3 {
            let values = db.batched_multi_get_pinned([b"k".as_slice(), b"missing"], false);
            // A pinned value holds the memtable it points into, not a
            // snapshot, so none is left even while the values live.
            assert_eq!(snapshots(), Some(0), "per-key read under {policy:?}");
            assert_eq!(copied_values(values), vec![Some(b"v".to_vec()), None]);
            let batch = db
                .batched_multi_get_pinned_batch([b"k".as_slice(), b"missing"], false)
                .unwrap();
            assert_eq!(snapshots(), Some(0), "batch read under {policy:?}");
            assert_eq!(batch_values(&batch), vec![Some(b"v".to_vec()), None]);
        }
    }
}

/// Options whose block cache is `cache`, with values written to an SST so
/// reading them pins data blocks in that cache.
fn options_with_block_cache(cache: &Cache) -> Options {
    let mut table = BlockBasedOptions::default();
    table.set_block_cache(cache);
    let mut options = Options::default();
    options.create_if_missing(true);
    options.set_block_based_table_factory(&table);
    options
}

/// Reads `keys` through `read` and checks the block cache pins the values
/// hold: more than before the read while they live, back to it once dropped.
/// RocksDB pins a little of its own after a flush, so the baseline is not 0.
fn assert_values_release_their_pins<'a>(
    cache: &Cache,
    what: &str,
    read: impl FnOnce() -> Vec<Result<Option<DBPinnableSlice<'a>>, Error>>,
) {
    let baseline = cache.get_pinned_usage();
    let values = read();
    assert!(
        cache.get_pinned_usage() > baseline,
        "{what}: the values should pin their block"
    );
    assert_eq!(
        copied_values(values),
        vec![Some(b"value-a".to_vec()), Some(b"value-b".to_vec()), None]
    );
    assert_eq!(
        cache.get_pinned_usage(),
        baseline,
        "{what}: dropping the values should release their pins"
    );
}

const PINNED_KEYS: [&[u8]; 3] = [b"a", b"b", b"missing"];

#[test]
fn per_key_batched_values_hold_their_block_cache_pins_until_dropped() {
    let cache = Cache::new_lru_cache(8 << 20);
    let path = DBPath::new("_rust_rocksdb_batched_pinned_values_release_pins");
    let db = DB::open(&options_with_block_cache(&cache), &path).unwrap();
    db.put(b"a", b"value-a").unwrap();
    db.put(b"b", b"value-b").unwrap();
    db.flush().unwrap();
    assert_values_release_their_pins(&cache, "DB", || {
        db.batched_multi_get_pinned(PINNED_KEYS, false)
    });

    for policy in ALL_WRITE_POLICIES {
        let cache = Cache::new_lru_cache(8 << 20);
        let path = DBPath::new(&format!(
            "_rust_rocksdb_txn_batched_release_pins_{policy:?}"
        ));
        let db: TransactionDB = open_txn_db(&path, policy, &options_with_block_cache(&cache));
        db.put(b"a", b"value-a").unwrap();
        db.put(b"b", b"value-b").unwrap();
        db.flush().unwrap();
        assert_values_release_their_pins(&cache, &format!("TransactionDB {policy:?}"), || {
            db.batched_multi_get_pinned(PINNED_KEYS, false)
        });
    }
}

#[test]
fn batched_reads_keep_order_and_duplicates_beyond_the_inline_batch() {
    // Batches of up to 32 keys keep their key slices and results on the
    // stack. Larger ones go to the heap, straight away when the length is
    // known and partway through when it is not.
    let path = DBPath::new("_rust_rocksdb_batched_pinned_sizes");
    let mut options = Options::default();
    options.create_if_missing(true);
    // Opened by name so `cf_handle` finds the default family.
    let db = DB::open_cf(&options, &path, ["default"]).unwrap();
    let txn_path = DBPath::new("_rust_rocksdb_txn_batched_pinned_sizes");
    let txn_db: TransactionDB = open_txn_db(&txn_path, TxnDBWritePolicy::WritePrepared, &options);
    for i in (0..40u8).step_by(2) {
        db.put([i], [i, i]).unwrap();
        txn_db.put([i], [i, i]).unwrap();
    }

    for count in [1usize, 31, 32, 33, 40, 65] {
        // `count` keys, descending, each twice in a row (the last one once
        // when `count` is odd), every other pair missing.
        let keys: Vec<Vec<u8>> = (0..count).map(|i| vec![(39 - i / 2) as u8]).collect();
        assert_eq!(keys.len(), count);
        let expected: Vec<Option<Vec<u8>>> = keys
            .iter()
            .map(|key| (key[0] % 2 == 0).then(|| vec![key[0], key[0]]))
            .collect();

        assert_eq!(
            copied_values(db.batched_multi_get_pinned(&keys, false)),
            expected,
            "DB per-key, {} keys",
            keys.len()
        );
        let unknown_length = || keys.iter().filter(|_| true);
        assert_eq!(
            copied_values(db.batched_multi_get_pinned(unknown_length(), false)),
            expected,
            "DB per-key, {} keys of unknown length",
            keys.len()
        );
        assert_eq!(
            copied_values(txn_db.batched_multi_get_pinned(unknown_length(), false)),
            expected,
            "TransactionDB per-key, {} keys of unknown length",
            keys.len()
        );
        let borrowed: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
        let cf = db.cf_handle("default").unwrap();
        assert_eq!(
            copied_values(db.batched_multi_get_cf(&cf, &borrowed, false)),
            expected,
            "DB borrowed keys, {} keys",
            keys.len()
        );
        assert_eq!(
            batch_values(&db.batched_multi_get_pinned_batch(&keys, false).unwrap()),
            expected,
            "DB batch, {} keys",
            keys.len()
        );
        assert_eq!(
            copied_values(txn_db.batched_multi_get_pinned(&keys, false)),
            expected,
            "TransactionDB per-key, {} keys",
            keys.len()
        );
        assert_eq!(
            batch_values(&txn_db.batched_multi_get_pinned_batch(&keys, false).unwrap()),
            expected,
            "TransactionDB batch, {} keys",
            keys.len()
        );
    }
}

#[test]
fn write_prepared_and_unprepared_batched_reads_go_key_by_key() {
    // The caveats `TransactionDB::batched_multi_get_pinned` documents: these
    // policies' MultiGet runs one Get per key, so the statistics count gets,
    // and `value_size_soft_limit` aborts nothing. `WriteCommitted` is the
    // control: one MultiGet, and the limit cuts off the third value.
    for policy in ALL_WRITE_POLICIES {
        let path = DBPath::new(&format!(
            "_rust_rocksdb_txn_db_batched_key_by_key_{policy:?}"
        ));
        let mut options = Options::default();
        options.create_if_missing(true);
        options.enable_statistics();
        let db: TransactionDB = open_txn_db(&path, policy, &options);
        for key in DESCENDING_KEYS {
            db.put(key, TEN_BYTES).unwrap();
        }
        let multigets = options.get_ticker_count(Ticker::NumberMultigetCalls);
        let gets = options.get_ticker_count(Ticker::NumberKeysRead);

        let outcome = per_key_outcome(db.batched_multi_get_pinned_opt(
            DESCENDING_KEYS,
            false,
            &soft_limit_readopts(),
        ));

        let key_by_key = policy != TxnDBWritePolicy::WriteCommitted;
        let multigets = options.get_ticker_count(Ticker::NumberMultigetCalls) - multigets;
        let gets = options.get_ticker_count(Ticker::NumberKeysRead) - gets;
        assert_eq!(
            (multigets, gets),
            if key_by_key { (0, 3) } else { (1, 0) },
            "(MultiGet calls, Get keys) under {policy:?}"
        );
        let expected = if key_by_key {
            vec![Ok(Some(TEN_BYTES.to_vec())); 3]
        } else {
            sorted_read_outcome()
        };
        assert_eq!(outcome, expected, "{policy:?}");
    }
}

/// Writes `good` and `bad` to SSTs of their own and flips the start of the
/// one holding `bad`, which is its only data block, so reading `bad` fails
/// with a checksum mismatch and opening the DB does not.
fn db_with_a_corrupt_block(path: &DBPath) {
    let mut options = Options::default();
    options.create_if_missing(true);
    let db = DB::open(&options, path).unwrap();
    db.put(b"good", b"value").unwrap();
    db.flush().unwrap();
    db.put(b"bad", b"value").unwrap();
    db.flush().unwrap();
    let file = db
        .live_files()
        .unwrap()
        .into_iter()
        .find(|file| file.start_key.as_deref() == Some(b"bad".as_slice()))
        .unwrap();
    drop(db);

    let dir: &std::path::Path = path.as_ref();
    let sst = dir.join(file.name.trim_start_matches('/'));
    let mut bytes = std::fs::read(&sst).unwrap();
    for byte in &mut bytes[..8] {
        *byte ^= 0xff;
    }
    std::fs::write(&sst, &bytes).unwrap();
}

/// What each of `good`, `bad` and `missing` should read as.
fn assert_only_the_corrupt_key_fails<'a>(
    results: impl IntoIterator<Item = Result<Option<&'a [u8]>, Error>>,
    read: &str,
) {
    let results: Vec<_> = results.into_iter().collect();
    assert_eq!(results.len(), 3, "{read}");
    assert_eq!(results[0], Ok(Some(b"value".as_slice())), "{read}");
    let error = results[1].as_ref().unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Corruption, "{read}: {error}");
    // RocksDB's own message, not a generic one: it names the damage.
    assert!(
        error.to_string().contains("checksum mismatch"),
        "{read}: {error}"
    );
    assert_eq!(results[2], Ok(None), "{read}");
}

/// Per-key results in the shape `DBPinnableBatch::iter` yields.
fn borrowed<'a>(
    results: &'a [Result<Option<DBPinnableSlice<'_>>, Error>],
) -> impl Iterator<Item = Result<Option<&'a [u8]>, Error>> {
    results.iter().map(|result| match result {
        Ok(value) => Ok(value.as_ref().map(|value| value.as_ref())),
        Err(error) => Err(error.clone()),
    })
}

const GOOD_BAD_MISSING: [&[u8]; 3] = [b"good", b"bad", b"missing"];

#[test]
fn a_corrupt_block_fails_only_its_own_keys_with_rocksdbs_message() {
    // Unlike a failed merge or an aborted key, whose statuses carry no
    // message, this one owns a heap-allocated message, so under
    // LeakSanitizer the test also checks that the shims destroy every
    // status they hold.
    let path = DBPath::new("_rust_rocksdb_batched_corrupt_block");
    db_with_a_corrupt_block(&path);

    {
        let db = DB::open(&Options::default(), &path).unwrap();
        let per_key = db.batched_multi_get_pinned(GOOD_BAD_MISSING, true);
        assert_only_the_corrupt_key_fails(borrowed(&per_key), "DB per key");
        let batch = db
            .batched_multi_get_pinned_batch(GOOD_BAD_MISSING, true)
            .unwrap();
        assert_only_the_corrupt_key_fails(batch.iter(), "DB batch");
    }

    for policy in ALL_WRITE_POLICIES {
        let db: TransactionDB = open_txn_db(&path, policy, &Options::default());
        let per_key = db.batched_multi_get_pinned(GOOD_BAD_MISSING, true);
        assert_only_the_corrupt_key_fails(
            borrowed(&per_key),
            &format!("TransactionDB per key under {policy:?}"),
        );
        let batch = db
            .batched_multi_get_pinned_batch(GOOD_BAD_MISSING, true)
            .unwrap();
        assert_only_the_corrupt_key_fails(
            batch.iter(),
            &format!("TransactionDB batch under {policy:?}"),
        );
    }
}
