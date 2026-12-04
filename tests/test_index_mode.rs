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

//! `BlockBasedOptions::set_index_mode`, `ReadOptions::set_read_index` and the
//! `standard_index_is_stub` table property, added in RocksDB 11.14.
//!
//! The expected values come from the upstream docs in `table.h`, `options.h`
//! and `c.cc`, not from what the getters return.

mod util;

use std::sync::{Arc, Mutex};

use rust_rocksdb::{
    BlockBasedIndexMode, BlockBasedOptions, DB, FlushOptions, Options, ReadIndex, ReadOptions,
    event_listener::{EventListener, FlushJobInfo},
};
use util::DBPath;

/// The custom index RocksDB registers itself.
const TRIE_INDEX: &str = "trie_index";

const ALL_MODES: [BlockBasedIndexMode; 5] = [
    BlockBasedIndexMode::StandardOnly,
    BlockBasedIndexMode::StandardDefault,
    BlockBasedIndexMode::StandardRequired,
    BlockBasedIndexMode::CustomDefault,
    BlockBasedIndexMode::CustomOnly,
];

#[test]
fn index_mode_defaults_to_standard_default_and_round_trips() {
    assert_eq!(
        BlockBasedOptions::default().get_index_mode(),
        Some(BlockBasedIndexMode::StandardDefault)
    );
    for mode in ALL_MODES {
        let mut opts = BlockBasedOptions::default();
        opts.set_index_mode(mode);
        assert_eq!(opts.get_index_mode(), Some(mode), "{mode:?}");
    }
}

#[test]
#[allow(deprecated)]
fn deprecated_udi_setters_still_pick_a_mode_until_index_mode_is_set() {
    // `GetEffectiveIndexMode` in table.h: use_udi_as_primary_index gives
    // kCustomDefault, fail_if_no_udi_on_open alone gives kStandardRequired.
    let mut opts = BlockBasedOptions::default();
    opts.set_use_udi_as_primary_index(true);
    assert_eq!(
        opts.get_index_mode(),
        Some(BlockBasedIndexMode::CustomDefault)
    );

    let mut opts = BlockBasedOptions::default();
    opts.set_fail_if_no_udi_on_open(true);
    assert_eq!(
        opts.get_index_mode(),
        Some(BlockBasedIndexMode::StandardRequired)
    );

    let mut opts = BlockBasedOptions::default();
    opts.set_use_udi_as_primary_index(true);
    opts.set_fail_if_no_udi_on_open(true);
    assert_eq!(
        opts.get_index_mode(),
        Some(BlockBasedIndexMode::CustomDefault),
        "use_udi_as_primary_index is checked first"
    );
}

#[test]
#[allow(deprecated)]
fn explicit_index_mode_wins_over_deprecated_setters_in_either_order() {
    // Deprecated setter first, then the mode.
    let mut opts = BlockBasedOptions::default();
    opts.set_use_udi_as_primary_index(true);
    opts.set_index_mode(BlockBasedIndexMode::StandardOnly);
    assert_eq!(
        opts.get_index_mode(),
        Some(BlockBasedIndexMode::StandardOnly)
    );
    // The deprecated getter still reports what it was given.
    assert!(opts.get_use_udi_as_primary_index());

    // The mode first, then deprecated setters that would otherwise change it.
    let mut opts = BlockBasedOptions::default();
    opts.set_index_mode(BlockBasedIndexMode::StandardDefault);
    opts.set_use_udi_as_primary_index(true);
    opts.set_fail_if_no_udi_on_open(true);
    assert_eq!(
        opts.get_index_mode(),
        Some(BlockBasedIndexMode::StandardDefault)
    );
}

#[test]
fn read_index_defaults_to_default_and_round_trips() {
    assert_eq!(
        ReadOptions::default().get_read_index(),
        Some(ReadIndex::Default)
    );
    for index in [
        ReadIndex::Default,
        ReadIndex::Builtin,
        ReadIndex::PreferCustom,
    ] {
        let mut opts = ReadOptions::default();
        opts.set_read_index(index);
        assert_eq!(opts.get_read_index(), Some(index), "{index:?}");
    }
}

#[test]
fn table_index_factory_setters_move_the_read_index() {
    let mut opts = ReadOptions::default();
    opts.set_table_index_factory_from_string(TRIE_INDEX)
        .unwrap();
    assert_eq!(opts.get_read_index(), Some(ReadIndex::PreferCustom));

    // Choosing afterwards sticks.
    opts.set_read_index(ReadIndex::Builtin);
    assert_eq!(opts.get_read_index(), Some(ReadIndex::Builtin));

    opts.clear_table_index_factory();
    assert_eq!(opts.get_read_index(), Some(ReadIndex::Default));

    // A failed set still clears the factory and resets the read index first.
    opts.set_read_index(ReadIndex::Builtin);
    assert!(
        opts.set_table_index_factory_from_string("no_such_index")
            .is_err()
    );
    assert_eq!(opts.get_read_index(), Some(ReadIndex::Default));
    assert_eq!(opts.get_table_index_factory_name(), None);
}

/// The two index properties of every file a flush wrote.
#[derive(Clone, Default)]
struct IndexProps(Arc<Mutex<Vec<(bool, bool)>>>);

impl EventListener for IndexProps {
    fn on_flush_completed(&self, info: &FlushJobInfo) {
        let props = info.table_properties();
        self.0
            .lock()
            .unwrap()
            .push((props.udi_is_primary_index(), props.standard_index_is_stub()));
    }
}

const KEYS: u32 = 200;

fn key(i: u32) -> Vec<u8> {
    format!("key{i:05}").into_bytes()
}

fn value(i: u32) -> Vec<u8> {
    format!("value{i}").into_bytes()
}

/// Opens a DB that builds the trie index in `mode`, writes `KEYS` keys, and
/// flushes them into one file.
fn open_flushed(path: &DBPath, mode: BlockBasedIndexMode) -> (DB, IndexProps) {
    let mut table = BlockBasedOptions::default();
    table
        .set_user_defined_index_factory_from_string(TRIE_INDEX)
        .unwrap();
    table.set_index_mode(mode);

    let props = IndexProps::default();
    let mut opts = Options::default();
    opts.create_if_missing(true);
    opts.set_disable_auto_compactions(true);
    opts.set_block_based_table_factory(&table);
    opts.add_event_listener(props.clone());

    let db = DB::open(&opts, path).unwrap();
    for i in 0..KEYS {
        db.put(key(i), value(i)).unwrap();
    }
    // `flush` alone may return before `on_flush_completed` has run.
    let mut flush = FlushOptions::default();
    flush.set_listener_wait(true);
    db.flush_opt(&flush).unwrap();
    (db, props)
}

fn read_with(db: &DB, index: ReadIndex, i: u32) -> Result<Option<Vec<u8>>, rust_rocksdb::Error> {
    let mut readopts = ReadOptions::default();
    readopts.set_read_index(index);
    db.get_opt(key(i), &readopts)
}

#[test]
fn custom_only_files_have_a_stub_standard_index() {
    let path = DBPath::new("_rust_rocksdb_index_mode_custom_only");
    let (db, props) = open_flushed(&path, BlockBasedIndexMode::CustomOnly);

    assert_eq!(
        *props.0.lock().unwrap(),
        vec![(true, true)],
        "a CustomOnly file reads through the UDI and has only a stub standard index"
    );

    for i in [0, KEYS / 2, KEYS - 1] {
        assert_eq!(
            read_with(&db, ReadIndex::Default, i).unwrap(),
            Some(value(i))
        );
        assert_eq!(
            read_with(&db, ReadIndex::PreferCustom, i).unwrap(),
            Some(value(i))
        );
        // The stub cannot serve reads, and upstream promises a loud failure
        // rather than an OK empty result.
        assert!(
            read_with(&db, ReadIndex::Builtin, i).is_err(),
            "reading key {i} through the stub standard index should fail"
        );
    }
    assert_eq!(read_with(&db, ReadIndex::Default, KEYS).unwrap(), None);
}

#[test]
fn standard_default_files_keep_a_full_standard_index() {
    let path = DBPath::new("_rust_rocksdb_index_mode_standard_default");
    let (db, props) = open_flushed(&path, BlockBasedIndexMode::StandardDefault);

    assert_eq!(
        *props.0.lock().unwrap(),
        vec![(false, false)],
        "a StandardDefault file reads through the standard index, which is complete"
    );

    // Both indexes are built, so every choice finds every key.
    for index in [
        ReadIndex::Default,
        ReadIndex::Builtin,
        ReadIndex::PreferCustom,
    ] {
        for i in [0, KEYS / 2, KEYS - 1] {
            assert_eq!(
                read_with(&db, index, i).unwrap(),
                Some(value(i)),
                "{index:?}"
            );
        }
        assert_eq!(read_with(&db, index, KEYS).unwrap(), None, "{index:?}");
    }
}

#[test]
fn custom_default_files_read_through_the_custom_index_but_keep_the_standard_one() {
    let path = DBPath::new("_rust_rocksdb_index_mode_custom_default");
    let (db, props) = open_flushed(&path, BlockBasedIndexMode::CustomDefault);

    // The only mode where the two properties differ: the UDI is primary, and
    // the standard index is still fully built as a fallback.
    assert_eq!(
        *props.0.lock().unwrap(),
        vec![(true, false)],
        "a CustomDefault file reads through the UDI and keeps a full standard index"
    );

    for index in [
        ReadIndex::Default,
        ReadIndex::Builtin,
        ReadIndex::PreferCustom,
    ] {
        for i in [0, KEYS / 2, KEYS - 1] {
            assert_eq!(
                read_with(&db, index, i).unwrap(),
                Some(value(i)),
                "{index:?}"
            );
        }
    }
}

/// Reopens the DB at `path` with the trie factory cleared and `mode` set.
fn reopen_without_factory(
    path: &DBPath,
    mode: BlockBasedIndexMode,
) -> Result<DB, rust_rocksdb::Error> {
    let mut table = BlockBasedOptions::default();
    table
        .set_user_defined_index_factory_from_string(TRIE_INDEX)
        .unwrap();
    table.set_index_mode(mode);
    table.clear_user_defined_index_factory();
    assert_eq!(table.get_user_defined_index_factory_name(), None);
    let mut opts = Options::default();
    opts.set_disable_auto_compactions(true);
    opts.set_block_based_table_factory(&table);
    DB::open(&opts, path)
}

#[test]
fn clearing_the_factory_keeps_the_custom_modes_that_need_it() {
    // table.h: kCustomDefault and kCustomOnly require
    // user_defined_index_factory, and clearing it leaves index_mode alone.
    for mode in [
        BlockBasedIndexMode::CustomDefault,
        BlockBasedIndexMode::CustomOnly,
    ] {
        let path = DBPath::new(&format!("_rust_rocksdb_index_mode_clear_keeps_{mode:?}"));
        drop(open_flushed(&path, BlockBasedIndexMode::StandardDefault));
        let error = reopen_without_factory(&path, mode)
            .err()
            .unwrap_or_else(|| panic!("{mode:?} with no factory opened"));
        assert_eq!(
            error.kind(),
            rust_rocksdb::ErrorKind::InvalidArgument,
            "{error}"
        );
    }
}

#[test]
fn clearing_the_factory_keeps_custom_default_files_readable() {
    let path = DBPath::new("_rust_rocksdb_index_mode_clear_custom_default");
    drop(open_flushed(&path, BlockBasedIndexMode::CustomDefault));
    let db = reopen_without_factory(&path, BlockBasedIndexMode::StandardDefault).unwrap();
    for i in [0, KEYS / 2, KEYS - 1] {
        assert_eq!(db.get(key(i)).unwrap(), Some(value(i)));
    }
}

#[test]
fn clearing_the_factory_leaves_custom_only_files_unreadable() {
    // A CustomOnly file has only a stub standard index, which
    // BlockBasedTable::Open refuses without the factory.
    let path = DBPath::new("_rust_rocksdb_index_mode_clear_custom_only");
    drop(open_flushed(&path, BlockBasedIndexMode::CustomOnly));
    let read = reopen_without_factory(&path, BlockBasedIndexMode::StandardDefault)
        .and_then(|db| db.get(key(0)));
    assert!(
        read.is_err(),
        "a CustomOnly file read without its factory: {read:?}"
    );
}
