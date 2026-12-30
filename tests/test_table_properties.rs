//! Coverage for [`rust_rocksdb::TableProperties`].
//!
//! `TableProperties` is only reachable from an event listener callback, and every string
//! getter hands back a `&[u8]` pointing straight into a C++ `std::string` that RocksDB owns
//! for the length of that callback. So each test here drives a real flush, compaction or
//! ingestion, copies what it needs into owned values inside the callback, and asserts on the
//! copies afterwards. Anything read after the callback returns would be a use after free, and
//! the copy is what makes these tests safe to run under ASAN.
//!
//! The borrow cannot escape by accident. `FlushJobInfo::table_properties` returns
//! `TableProperties<'_>` tied to the `&FlushJobInfo` the callback was handed, and
//! `TableProperties::from_ptr` is `pub(crate)`, so there is no way to name a
//! `TableProperties<'static>` from outside the crate. Stashing one in the listener's own state
//! is rejected by the borrow checker, which is why no test tries it. A `compile_fail` doctest
//! would be the way to pin that down, but doctests do not run for integration tests, so this
//! note stands in for one.

mod util;

use std::collections::BTreeMap;
use std::ffi::CStr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rust_rocksdb::{
    BlockBasedOptions, ColumnFamilyDescriptor, DB, FlushOptions, MergeOperands, Options, Range,
    SstFileWriter, TablePropertiesCollector, TablePropertiesCollectorContext,
    TablePropertiesCollectorFactory, TablePropertiesEntryType, WriteBatch,
    event_listener::{CompactionJobInfo, EventListener, FlushJobInfo, IngestionInfo},
    table_properties::TableProperties,
};
use util::DBPath;

/// Keys are 8 bytes each and values 40, both fixed, so the raw size properties work out to
/// exact totals and a getter reading the wrong field lands nowhere near them. 500 keys is
/// enough to fill several data blocks without making the O(n^2) property map walks slow.
const KEY_COUNT: u64 = 500;
const KEY_LEN: u64 = 8;
const VALUE_LEN: u64 = 40;

fn key(i: u64) -> Vec<u8> {
    let k = format!("key{i:05}");
    assert_eq!(k.len() as u64, KEY_LEN);
    k.into_bytes()
}

fn value(i: u64) -> Vec<u8> {
    let v = format!("{i:040}");
    assert_eq!(v.len() as u64, VALUE_LEN);
    v.into_bytes()
}

/// Everything [`TableProperties`] exposes, copied out of the borrowed C++ strings so the test
/// can assert on it once the callback that produced it has returned.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PropsSnapshot {
    orig_file_number: u64,
    data_size: u64,
    uncompressed_data_size: u64,
    index_size: u64,
    index_partitions: u64,
    top_level_index_size: u64,
    filter_size: u64,
    raw_key_size: u64,
    raw_value_size: u64,
    num_data_blocks: u64,
    num_data_blocks_compression_rejected: u64,
    num_data_blocks_compression_bypassed: u64,
    num_uniform_blocks: u64,
    num_entries: u64,
    num_filter_entries: u64,
    num_deletions: u64,
    num_merge_operands: u64,
    num_range_deletions: u64,
    format_version: u64,
    fixed_key_len: u64,
    column_family_id: u64,
    creation_time: u64,
    oldest_key_time: u64,
    newest_key_time: u64,
    file_creation_time: u64,
    slow_compression_estimated_data_size: u64,
    fast_compression_estimated_data_size: u64,
    tail_start_offset: u64,
    key_largest_seqno: u64,
    key_smallest_seqno: u64,
    data_block_restart_interval: u64,
    index_block_restart_interval: u64,

    index_key_is_user_key: bool,
    index_value_is_delta_encoded: bool,
    udi_is_primary_index: bool,
    user_defined_timestamps_persisted: bool,
    has_key_largest_seqno: bool,
    has_key_smallest_seqno: bool,
    separate_key_value_in_data_block: bool,

    db_id: Vec<u8>,
    db_session_id: Vec<u8>,
    db_host_id: Vec<u8>,
    column_family_name: Vec<u8>,
    filter_policy_name: Vec<u8>,
    comparator_name: Vec<u8>,
    merge_operator_name: Vec<u8>,
    prefix_extractor_name: Vec<u8>,
    property_collectors_names: Vec<u8>,
    compression_name: Vec<u8>,
    compression_options: Vec<u8>,
    seqno_to_time_mapping: Vec<u8>,

    user_collected_count: usize,
    /// `user_collected_properties()` walked once.
    user_collected: Vec<(Vec<u8>, Vec<u8>)>,
    /// The same walk again, to prove the iterator is repeatable.
    user_collected_again: Vec<(Vec<u8>, Vec<u8>)>,
    /// `user_collected_property_at` driven directly for every in-range position. Kept as
    /// `Option` so a null from the C side fails an assertion out here instead of unwinding
    /// out of a C++ callback, which would abort the test process.
    user_collected_by_index: Vec<Option<(Vec<u8>, Vec<u8>)>>,
    /// `user_collected_property_at(count)`, which must run off the end.
    user_collected_past_end_is_none: bool,

    readable_count: usize,
    readable: Vec<(Vec<u8>, Vec<u8>)>,
    readable_again: Vec<(Vec<u8>, Vec<u8>)>,
    readable_by_index: Vec<Option<(Vec<u8>, Vec<u8>)>>,
    readable_past_end_is_none: bool,
}

/// Unwraps the `_at` results collected inside a callback, failing here rather than there.
fn require_all(entries: &[Option<(Vec<u8>, Vec<u8>)>], what: &str) -> Vec<(Vec<u8>, Vec<u8>)> {
    entries
        .iter()
        .enumerate()
        .map(|(pos, entry)| {
            entry
                .clone()
                .unwrap_or_else(|| panic!("{what} returned None at in-range position {pos}"))
        })
        .collect()
}

/// Copies every getter on `props` into owned values.
///
/// This is the only place the borrowed slices are touched. Everything the tests assert on is a
/// `Vec<u8>` produced here, so nothing reads C++ memory after the callback returns.
fn snapshot(props: &TableProperties<'_>) -> PropsSnapshot {
    let user_collected_count = props.user_collected_properties_count();
    let readable_count = props.readable_properties_count();

    let own = |pair: (&[u8], &[u8])| (pair.0.to_vec(), pair.1.to_vec());

    PropsSnapshot {
        orig_file_number: props.orig_file_number(),
        data_size: props.data_size(),
        uncompressed_data_size: props.uncompressed_data_size(),
        index_size: props.index_size(),
        index_partitions: props.index_partitions(),
        top_level_index_size: props.top_level_index_size(),
        filter_size: props.filter_size(),
        raw_key_size: props.raw_key_size(),
        raw_value_size: props.raw_value_size(),
        num_data_blocks: props.num_data_blocks(),
        num_data_blocks_compression_rejected: props.num_data_blocks_compression_rejected(),
        num_data_blocks_compression_bypassed: props.num_data_blocks_compression_bypassed(),
        num_uniform_blocks: props.num_uniform_blocks(),
        num_entries: props.num_entries(),
        num_filter_entries: props.num_filter_entries(),
        num_deletions: props.num_deletions(),
        num_merge_operands: props.num_merge_operands(),
        num_range_deletions: props.num_range_deletions(),
        format_version: props.format_version(),
        fixed_key_len: props.fixed_key_len(),
        column_family_id: props.column_family_id(),
        creation_time: props.creation_time(),
        oldest_key_time: props.oldest_key_time(),
        newest_key_time: props.newest_key_time(),
        file_creation_time: props.file_creation_time(),
        slow_compression_estimated_data_size: props.slow_compression_estimated_data_size(),
        fast_compression_estimated_data_size: props.fast_compression_estimated_data_size(),
        tail_start_offset: props.tail_start_offset(),
        key_largest_seqno: props.key_largest_seqno(),
        key_smallest_seqno: props.key_smallest_seqno(),
        data_block_restart_interval: props.data_block_restart_interval(),
        index_block_restart_interval: props.index_block_restart_interval(),

        index_key_is_user_key: props.index_key_is_user_key(),
        index_value_is_delta_encoded: props.index_value_is_delta_encoded(),
        udi_is_primary_index: props.udi_is_primary_index(),
        user_defined_timestamps_persisted: props.user_defined_timestamps_persisted(),
        has_key_largest_seqno: props.has_key_largest_seqno(),
        has_key_smallest_seqno: props.has_key_smallest_seqno(),
        separate_key_value_in_data_block: props.separate_key_value_in_data_block(),

        db_id: props.db_id().to_vec(),
        db_session_id: props.db_session_id().to_vec(),
        db_host_id: props.db_host_id().to_vec(),
        column_family_name: props.column_family_name().to_vec(),
        filter_policy_name: props.filter_policy_name().to_vec(),
        comparator_name: props.comparator_name().to_vec(),
        merge_operator_name: props.merge_operator_name().to_vec(),
        prefix_extractor_name: props.prefix_extractor_name().to_vec(),
        property_collectors_names: props.property_collectors_names().to_vec(),
        compression_name: props.compression_name().to_vec(),
        compression_options: props.compression_options().to_vec(),
        seqno_to_time_mapping: props.seqno_to_time_mapping().to_vec(),

        user_collected_count,
        user_collected: props.user_collected_properties().map(own).collect(),
        user_collected_again: props.user_collected_properties().map(own).collect(),
        user_collected_by_index: (0..user_collected_count)
            .map(|pos| props.user_collected_property_at(pos).map(own))
            .collect(),
        user_collected_past_end_is_none: props
            .user_collected_property_at(user_collected_count)
            .is_none(),

        readable_count,
        readable: props.readable_properties().map(own).collect(),
        readable_again: props.readable_properties().map(own).collect(),
        readable_by_index: (0..readable_count)
            .map(|pos| props.readable_property_at(pos).map(own))
            .collect(),
        readable_past_end_is_none: props.readable_property_at(readable_count).is_none(),
    }
}

/// What a flush callback saw, plus the couple of [`FlushJobInfo`] fields the properties can be
/// cross-checked against.
#[derive(Clone, Debug)]
struct FlushCapture {
    file_number: u64,
    props: PropsSnapshot,
}

/// What a compaction callback saw.
#[derive(Clone, Debug)]
struct CompactionCapture {
    input_files: Vec<Vec<u8>>,
    output_files: Vec<Vec<u8>>,
    table_properties_count: usize,
    /// File names from `table_properties()`, walked once and then again.
    iter_names: Vec<Vec<u8>>,
    iter_names_again: Vec<Vec<u8>>,
    /// `num_entries` read through the first walk, proving the borrowed properties are usable.
    iter_num_entries: Vec<u64>,
    /// `table_property_at` driven directly for every in-range position, kept as `Option` for
    /// the same reason as [`PropsSnapshot::user_collected_by_index`].
    by_index_names: Vec<Option<Vec<u8>>>,
    past_end_is_none: bool,
    /// `table_properties_for_file` looked up with each input path.
    input_lookup_entries: Vec<Option<u64>>,
    /// `table_properties_for_file` looked up with each output path.
    output_lookup_entries: Vec<Option<u64>>,
    /// `table_properties_for_file` with names that cannot be keys of the map.
    bogus_lookups_are_none: Vec<bool>,
    /// Properties of the first input file, copied out.
    first_input_props: Option<PropsSnapshot>,
}

#[derive(Clone, Default)]
struct Capture {
    flushes: Arc<Mutex<Vec<FlushCapture>>>,
    compactions: Arc<Mutex<Vec<CompactionCapture>>>,
    ingestions: Arc<Mutex<Vec<PropsSnapshot>>>,
}

impl Capture {
    fn flushes(&self) -> Vec<FlushCapture> {
        self.flushes.lock().unwrap().clone()
    }

    fn compactions(&self) -> Vec<CompactionCapture> {
        self.compactions.lock().unwrap().clone()
    }

    fn ingestions(&self) -> Vec<PropsSnapshot> {
        self.ingestions.lock().unwrap().clone()
    }
}

impl EventListener for Capture {
    fn on_flush_completed(&self, info: &FlushJobInfo) {
        let props = info.table_properties();
        let capture = FlushCapture {
            file_number: info.file_number(),
            props: snapshot(&props),
        };
        self.flushes.lock().unwrap().push(capture);
    }

    fn on_compaction_completed(&self, info: &CompactionJobInfo) {
        let input_files: Vec<Vec<u8>> = info.input_files().map(|f| f.to_vec()).collect();
        let output_files: Vec<Vec<u8>> = info.output_files().map(|f| f.to_vec()).collect();
        let count = info.table_properties_count();

        // A real input path with its last byte lopped off, so the lookup misses only if it is
        // doing an exact match rather than something looser. Built without indexing, because a
        // panic in here would unwind into C++ and abort instead of failing a test.
        let mut bogus: Vec<Vec<u8>> = vec![Vec::new(), b"/definitely/not/a/file.sst".to_vec()];
        if let Some((_, truncated)) = input_files.first().and_then(|name| name.split_last()) {
            bogus.push(truncated.to_vec());
        }

        let capture = CompactionCapture {
            input_lookup_entries: input_files
                .iter()
                .map(|name| {
                    info.table_properties_for_file(name)
                        .map(|props| props.num_entries())
                })
                .collect(),
            output_lookup_entries: output_files
                .iter()
                .map(|name| {
                    info.table_properties_for_file(name)
                        .map(|props| props.num_entries())
                })
                .collect(),
            bogus_lookups_are_none: bogus
                .iter()
                .map(|name| info.table_properties_for_file(name).is_none())
                .collect(),
            iter_names: info
                .table_properties()
                .map(|(name, _)| name.to_vec())
                .collect(),
            iter_names_again: info
                .table_properties()
                .map(|(name, _)| name.to_vec())
                .collect(),
            iter_num_entries: info
                .table_properties()
                .map(|(_, props)| props.num_entries())
                .collect(),
            by_index_names: (0..count)
                .map(|pos| info.table_property_at(pos).map(|(name, _)| name.to_vec()))
                .collect(),
            past_end_is_none: info.table_property_at(count).is_none(),
            first_input_props: input_files
                .first()
                .and_then(|name| info.table_properties_for_file(name))
                .map(|props| snapshot(&props)),
            table_properties_count: count,
            input_files,
            output_files,
        };
        self.compactions.lock().unwrap().push(capture);
    }

    fn on_external_file_ingested(&self, info: &IngestionInfo) {
        let props = info.table_properties();
        self.ingestions.lock().unwrap().push(snapshot(&props));
    }
}

/// Options that keep the LSM shape predictable: no background compaction can fire between the
/// writes and the assertions, so a test that expects exactly one flushed file gets one.
fn base_options(capture: &Capture) -> Options {
    let mut opts = Options::default();
    opts.create_if_missing(true);
    opts.set_disable_auto_compactions(true);
    opts.add_event_listener(capture.clone());
    opts
}

fn flush_opts() -> FlushOptions {
    let mut fopts = FlushOptions::default();
    fopts.set_wait(true);
    fopts
}

/// Writes `KEY_COUNT` distinct keys and flushes them into a single SST.
fn write_and_flush(db: &DB) {
    for i in 0..KEY_COUNT {
        db.put(key(i), value(i)).unwrap();
    }
    db.flush_opt(&flush_opts()).unwrap();
}

/// Opens a DB, writes one SST worth of data, and returns what the flush callback saw.
fn capture_one_flush(prefix: &str) -> FlushCapture {
    let path = DBPath::new(prefix);
    let capture = Capture::default();
    {
        let db = DB::open(&base_options(&capture), &path).unwrap();
        write_and_flush(&db);
    }
    let mut flushes = capture.flushes();
    assert_eq!(flushes.len(), 1, "exactly one flush was asked for");
    flushes.pop().unwrap()
}

#[test]
fn flush_table_properties_count_what_was_written() {
    let flush = capture_one_flush("_rust_rocksdb_table_properties_counts");
    let p = &flush.props;

    // One flush of KEY_COUNT distinct puts writes exactly that many entries. RocksDB checks
    // the same equality itself in flush_job.cc before handing the info to the listener.
    assert_eq!(p.num_entries, KEY_COUNT);
    assert_eq!(p.num_deletions, 0, "no deletes were written");
    assert_eq!(p.num_merge_operands, 0, "no merges were written");
    assert_eq!(p.num_range_deletions, 0, "no range deletes were written");

    assert!(p.data_size > 0, "data blocks were written");
    assert!(p.num_data_blocks > 0, "data blocks were written");
    assert!(p.index_size > 0, "an index block is always written");
    assert!(
        p.tail_start_offset > 0,
        "the tail starts after the data blocks"
    );
    // Summed over the data blocks before compression. Values sit in the block verbatim, so
    // they are a floor; keys are not, because delta encoding elides the prefix each key shares
    // with the one before it, which is most of these keys. Not compared against `data_size`
    // either, since that is post compression and carries a trailer per block.
    assert!(
        p.uncompressed_data_size > p.raw_value_size,
        "uncompressed_data_size {} should exceed the {} bytes of values it stores verbatim",
        p.uncompressed_data_size,
        p.raw_value_size
    );

    // The builder counts internal keys, which are the user key plus an 8 byte sequence and
    // type footer. No user defined timestamps here, so nothing is subtracted back off.
    const INTERNAL_KEY_FOOTER_LEN: u64 = 8;
    assert_eq!(
        p.raw_key_size,
        KEY_COUNT * (KEY_LEN + INTERNAL_KEY_FOOTER_LEN)
    );
    assert_eq!(p.raw_value_size, KEY_COUNT * VALUE_LEN);

    // Two disjoint subsets of the data blocks: rejected means compression was tried and did
    // not pay, bypassed means it was never tried. Which way a block falls depends on whether
    // this build has a compression library, so only the bound is asserted.
    assert!(
        p.num_data_blocks_compression_rejected + p.num_data_blocks_compression_bypassed
            <= p.num_data_blocks
    );
    // Index blocks are only marked uniform when uniform_cv_threshold is set to a non-negative
    // value, and it defaults to -1.
    assert_eq!(p.num_uniform_blocks, 0);

    assert_eq!(
        p.column_family_id, 0,
        "the default column family always has id 0"
    );
    assert_eq!(
        p.fixed_key_len, 0,
        "the block based builder never records a fixed key length"
    );
    assert_eq!(
        p.orig_file_number, flush.file_number,
        "the properties name the same file the flush job info does"
    );

    // All three are seconds since the epoch, read from the system clock, so the tests below
    // are the relationships between them rather than the values, which keeps them independent
    // of what the clock says and of it stepping mid-run.
    assert!(p.creation_time > 0, "oldest ancestor time is known");
    assert!(p.file_creation_time > 0, "file creation time is known");
    assert!(p.oldest_key_time > 0, "oldest key time is known");
    // The flush job reads the clock once and uses that reading for both.
    assert_eq!(
        p.newest_key_time, p.file_creation_time,
        "a flush stamps the newest key and the file with the same clock reading"
    );
    // `creation_time` is the oldest ancestor time, which a flush computes as
    // min(now, memtable oldest key time).
    assert_eq!(
        p.creation_time,
        p.file_creation_time.min(p.oldest_key_time),
        "creation_time is the older of the file and its oldest key"
    );

    assert!(
        p.key_smallest_seqno > 0,
        "RocksDB sequence numbers start at 1"
    );
    assert!(p.key_smallest_seqno <= p.key_largest_seqno);
    assert_ne!(p.key_smallest_seqno, u64::MAX, "a real sequence number");
    assert_ne!(p.key_largest_seqno, u64::MAX, "a real sequence number");

    // Nothing here writes a partitioned index.
    assert_eq!(p.index_partitions, 0);
    assert_eq!(p.top_level_index_size, 0);
    // sample_for_compression is off by default, so neither estimate is taken.
    assert_eq!(p.slow_compression_estimated_data_size, 0);
    assert_eq!(p.fast_compression_estimated_data_size, 0);
}

#[test]
fn flush_table_properties_without_a_filter_policy_report_no_filter() {
    let flush = capture_one_flush("_rust_rocksdb_table_properties_no_filter");
    let p = &flush.props;

    // Default `BlockBasedOptions` has no filter policy, so there is no filter block at all.
    assert_eq!(p.filter_size, 0);
    assert_eq!(p.num_filter_entries, 0);
    assert!(
        p.filter_policy_name.is_empty(),
        "filter_policy_name is empty when no policy is configured, got {:?}",
        String::from_utf8_lossy(&p.filter_policy_name)
    );
}

#[test]
fn flush_table_properties_string_getters_survive_the_callback() {
    // Every byte asserted on here was copied inside `on_flush_completed`. The `TableProperties`
    // that produced it, and the `FlushJobInfo` it borrowed from, are long gone by now.
    let flush = capture_one_flush("_rust_rocksdb_table_properties_strings");
    let p = &flush.props;

    assert_eq!(p.column_family_name, b"default");
    assert_eq!(p.comparator_name, b"leveldb.BytewiseComparator");
    // RocksDB writes the literal string "nullptr" rather than leaving these empty.
    assert_eq!(p.merge_operator_name, b"nullptr");
    assert_eq!(p.prefix_extractor_name, b"nullptr");
    // The list is empty but still bracketed.
    assert_eq!(p.property_collectors_names, b"[]");

    assert!(!p.db_id.is_empty(), "a DB always has an identity");
    assert!(
        !p.db_session_id.is_empty(),
        "a session id is generated on every open"
    );
    // db_host_id starts as the "__hostname__" placeholder and is resolved when the file is
    // written. It can legitimately end up empty if the hostname cannot be read, but the
    // placeholder must never survive into the file.
    assert!(
        !contains(&p.db_host_id, b"__hostname__"),
        "db_host_id placeholder was not resolved: {:?}",
        String::from_utf8_lossy(&p.db_host_id)
    );

    assert!(!p.compression_name.is_empty());
    // `compression_name` is documented as a built in name below format version 7 and
    // "<compatibility_name>;<hex coded compression types>;<future use>" from 7 on. Keying the
    // shape off the file's own `format_version` keeps this honest across upgrades instead of
    // pinning whichever form today's default produces.
    let semicolons = p.compression_name.iter().filter(|b| **b == b';').count();
    if p.format_version >= 7 {
        assert_eq!(
            semicolons,
            2,
            "format version {} should use the three field compression name, got {:?}",
            p.format_version,
            String::from_utf8_lossy(&p.compression_name)
        );
        let hex = p.compression_name.split(|b| *b == b';').nth(1).unwrap();
        assert_eq!(
            hex.len() % 2,
            0,
            "the compression type field is two hex digits per type, got {:?}",
            String::from_utf8_lossy(hex)
        );
        assert!(
            hex.iter()
                .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(b)),
            "the compression type field is upper case hex, got {:?}",
            String::from_utf8_lossy(hex)
        );
    } else {
        assert_eq!(
            semicolons,
            0,
            "format version {} should use a plain built in compression name, got {:?}",
            p.format_version,
            String::from_utf8_lossy(&p.compression_name)
        );
    }

    // RocksDB always appends the configured compression type as a pseudo option, so this is
    // never empty even with the default compression options.
    assert!(
        contains(&p.compression_options, b"_type="),
        "compression_options should record the configured type, got {:?}",
        String::from_utf8_lossy(&p.compression_options)
    );

    // Not asserted on beyond reading it: `seqno_to_time_mapping` is only populated when
    // preclude_last_level_data_seconds is configured, which this DB does not do.
    assert!(p.seqno_to_time_mapping.is_empty());
}

#[test]
fn flush_table_properties_boolean_flags() {
    let flush = capture_one_flush("_rust_rocksdb_table_properties_flags");
    let p = &flush.props;

    // A user defined index is never configured here, so the standard index stays primary.
    assert!(!p.udi_is_primary_index);
    // Only recorded as false for a column family with user defined timestamps that does not
    // persist them. This DB has no timestamps.
    assert!(p.user_defined_timestamps_persisted);
    // Off by default in BlockBasedOptions.
    assert!(!p.separate_key_value_in_data_block);
    // The file is not empty, so both sequence numbers are real.
    assert!(p.has_key_smallest_seqno);
    assert!(p.has_key_largest_seqno);

    // Index values are delta encoded from format version 4 on, as long as block alignment is
    // off. Gating on the file's own format version rather than hard coding today's default.
    if p.format_version >= 4 {
        assert!(p.index_value_is_delta_encoded);
    }

    // `index_key_is_user_key` is the inverse of whether any index separator needed the
    // sequence number appended, which follows from the key distribution rather than from any
    // setting. There is no configuration independent value to pin it to here, so it is only
    // checked for stability in `table_properties_agree_across_two_reads_of_the_same_file`.
}

#[test]
fn flush_table_properties_reflect_configured_block_options() {
    // Round-trips three block based settings through the SST and back out of the properties, so
    // a getter reading the wrong field shows up as a mismatch rather than as a plausible number.
    let path = DBPath::new("_rust_rocksdb_table_properties_block_opts");
    let capture = Capture::default();
    {
        let mut opts = base_options(&capture);
        let mut block_opts = BlockBasedOptions::default();
        block_opts.set_block_restart_interval(8);
        block_opts.set_index_block_restart_interval(4);
        block_opts.set_bloom_filter(10.0, false);
        opts.set_block_based_table_factory(&block_opts);

        let db = DB::open(&opts, &path).unwrap();
        write_and_flush(&db);
    }

    let flushes = capture.flushes();
    assert_eq!(flushes.len(), 1);
    let p = &flushes[0].props;

    assert_eq!(p.data_block_restart_interval, 8);
    assert_eq!(p.index_block_restart_interval, 4);

    // `filter_policy_name` is the policy's `Name()`, and the full bloom policy the C API
    // builds calls itself "bloomfilter".
    assert_eq!(p.filter_policy_name, b"bloomfilter");
    assert!(p.filter_size > 0, "a filter block was written");
    // Whole key filtering is on and every key is distinct, so the builder is handed exactly
    // one key per entry and its count is exact rather than approximate.
    assert_eq!(p.num_filter_entries, KEY_COUNT);
    assert_eq!(p.num_entries, KEY_COUNT);
}

#[test]
fn flush_table_properties_property_maps_are_repeatable_and_ordered() {
    let flush = capture_one_flush("_rust_rocksdb_table_properties_maps");
    let p = &flush.props;

    // Both walks are documented as O(n^2) because the C API restarts from the beginning of the
    // map for every position. That is why they are only walked over the handful of entries a
    // default file carries, and why this test checks the walks agree rather than timing them.
    assert_eq!(
        p.user_collected.len(),
        p.user_collected_count,
        "the iterator yields exactly `user_collected_properties_count` entries"
    );
    assert_eq!(
        p.user_collected, p.user_collected_again,
        "walking the user collected properties twice gives the same entries"
    );
    assert_eq!(
        p.user_collected,
        require_all(&p.user_collected_by_index, "user_collected_property_at"),
        "the iterator agrees with `user_collected_property_at`"
    );
    assert!(p.user_collected_past_end_is_none);

    // A plain block based file carries exactly the four entries its built in collector writes,
    // in the key order a std::map gives them. Names and values are RocksDB constants:
    // `BlockBasedTablePropertyNames`, and `kPropTrue`/`kPropFalse` which are "1" and "0". The
    // index type is not a string at all, it is a little endian fixed 32 of the `IndexType`
    // enum, and kBinarySearch is 0.
    let expected: Vec<(Vec<u8>, Vec<u8>)> = vec![
        (
            // Written whenever `decouple_partitioned_filters` is on, which is the default as
            // of RocksDB 11.8.1, and unlike the other three it is omitted rather than set to
            // "0" when off.
            b"rocksdb.block.based.table.decoupled.partitioned.filters".to_vec(),
            b"1".to_vec(),
        ),
        (
            b"rocksdb.block.based.table.index.type".to_vec(),
            vec![0, 0, 0, 0],
        ),
        (
            // No prefix extractor is configured, so prefix filtering is off.
            b"rocksdb.block.based.table.prefix.filtering".to_vec(),
            b"0".to_vec(),
        ),
        (
            // whole_key_filtering defaults to true, and is recorded even with no filter policy.
            b"rocksdb.block.based.table.whole.key.filtering".to_vec(),
            b"1".to_vec(),
        ),
    ];
    assert_eq!(p.user_collected, expected);

    // The empty case. Nothing in a plain DB returns anything from
    // `TablePropertiesCollector::GetReadableProperties`, so the readable map is empty. The
    // iterator, the count and the out of range read all have to agree about that.
    assert_eq!(p.readable_count, 0);
    assert!(p.readable.is_empty());
    assert_eq!(p.readable, p.readable_again);
    assert!(p.readable_by_index.is_empty());
    assert!(p.readable_past_end_is_none);
}

#[test]
fn compaction_table_properties_are_keyed_by_input_and_output_file_names() {
    let path = DBPath::new("_rust_rocksdb_table_properties_compaction");
    let capture = Capture::default();
    {
        let db = DB::open(&base_options(&capture), &path).unwrap();

        // Two flushes of the same key range give two L0 files that overlap, so the manual
        // compaction below has to read and merge them rather than trivially moving them.
        for i in 0..KEY_COUNT {
            db.put(key(i), value(i)).unwrap();
        }
        db.flush_opt(&flush_opts()).unwrap();
        for i in 0..KEY_COUNT {
            db.put(key(i), value(i + KEY_COUNT)).unwrap();
        }
        db.flush_opt(&flush_opts()).unwrap();

        assert_eq!(capture.flushes().len(), 2, "two files at L0");

        db.compact_range(None::<&[u8]>, None::<&[u8]>);
    }

    let compactions = capture.compactions();
    assert_eq!(compactions.len(), 1, "exactly one manual compaction");
    let c = &compactions[0];

    assert_eq!(c.input_files.len(), 2, "both L0 files were compacted");
    assert!(!c.output_files.is_empty());

    // The map holds an entry per input file and per output file.
    assert_eq!(
        c.table_properties_count,
        c.input_files.len() + c.output_files.len()
    );

    // Looking a known input or output path up by name must find it.
    for (name, entries) in c.input_files.iter().zip(&c.input_lookup_entries) {
        assert_eq!(
            *entries,
            Some(KEY_COUNT),
            "no properties for input file {:?}",
            String::from_utf8_lossy(name)
        );
    }
    for (name, entries) in c.output_files.iter().zip(&c.output_lookup_entries) {
        assert!(
            entries.is_some(),
            "no properties for output file {:?}",
            String::from_utf8_lossy(name)
        );
    }
    // Both inputs held the same KEY_COUNT keys, so the merged output holds exactly that many.
    assert_eq!(
        c.output_lookup_entries.iter().flatten().sum::<u64>(),
        KEY_COUNT
    );

    // A name that is not a key comes back empty rather than panicking or matching loosely.
    assert_eq!(
        c.bogus_lookups_are_none,
        vec![true, true, true],
        "empty, absent and truncated file names must all miss"
    );

    // The iterator covers the whole map, is repeatable, and agrees with `table_property_at`.
    assert_eq!(c.iter_names.len(), c.table_properties_count);
    assert_eq!(c.iter_names, c.iter_names_again);
    let by_index: Vec<Vec<u8>> = c
        .by_index_names
        .iter()
        .enumerate()
        .map(|(pos, name)| {
            name.clone()
                .unwrap_or_else(|| panic!("table_property_at returned None at position {pos}"))
        })
        .collect();
    assert_eq!(c.iter_names, by_index);
    assert!(c.past_end_is_none);
    assert_eq!(c.iter_num_entries.len(), c.table_properties_count);
    assert!(
        c.iter_num_entries.iter().all(|n| *n == KEY_COUNT),
        "every input and output file in this compaction holds KEY_COUNT entries, got {:?}",
        c.iter_num_entries
    );

    // Every input and output path is a key of the map, and nothing else is.
    //
    // Sorted before comparing on purpose. Unlike the maps on `TableProperties`, which are
    // std::map, this one is a `TablePropertiesCollection`, which is a std::unordered_map, so
    // the order the C API walks it in is not the key order.
    let mut expected: Vec<Vec<u8>> = c
        .input_files
        .iter()
        .chain(&c.output_files)
        .cloned()
        .collect();
    expected.sort();
    let mut got = c.iter_names.clone();
    got.sort();
    assert_eq!(got, expected);

    // The properties reached through the compaction are the same shape as the ones reached
    // through a flush, which is the point of `table_properties_for_file` returning the real
    // thing rather than a stub.
    let input_props = c.first_input_props.as_ref().unwrap();
    assert_eq!(input_props.num_entries, KEY_COUNT);
    assert_eq!(input_props.column_family_name, b"default");
    assert_eq!(input_props.comparator_name, b"leveldb.BytewiseComparator");
    assert_eq!(input_props.raw_value_size, KEY_COUNT * VALUE_LEN);
    assert!(input_props.data_size > 0);
}

#[test]
fn ingested_file_table_properties_describe_the_ingested_file() {
    let path = DBPath::new("_rust_rocksdb_table_properties_ingest");
    let sst_dir = tempfile::Builder::new()
        .prefix("_rust_rocksdb_table_properties_ingest_sst")
        .tempdir()
        .unwrap();
    let sst_path = sst_dir.path().join("ingest.sst");

    let ingested_keys: u64 = 32;
    {
        let opts = Options::default();
        let mut writer = SstFileWriter::create(&opts);
        writer.open(&sst_path).unwrap();
        for i in 0..ingested_keys {
            writer.put(key(i), value(i)).unwrap();
        }
        writer.finish().unwrap();
    }

    let capture = Capture::default();
    {
        let db = DB::open(&base_options(&capture), &path).unwrap();
        db.ingest_external_file(vec![&sst_path]).unwrap();
        // The ingested keys are readable, so the file really did land in the DB.
        assert_eq!(db.get(key(0)).unwrap().unwrap(), value(0));
    }

    let ingestions = capture.ingestions();
    assert_eq!(ingestions.len(), 1, "one file was ingested");
    let p = &ingestions[0];

    assert_eq!(p.num_entries, ingested_keys);
    assert_eq!(p.raw_value_size, ingested_keys * VALUE_LEN);
    assert_eq!(p.comparator_name, b"leveldb.BytewiseComparator");
    assert!(p.data_size > 0);
    assert!(!p.compression_name.is_empty());
    // Read back out of the file's property block, so the block based collector's entries are
    // there just as they are for a flush.
    assert!(
        p.user_collected
            .iter()
            .any(|(k, _)| k == b"rocksdb.block.based.table.index.type"),
        "expected the block based table properties in the ingested file"
    );
    assert_eq!(
        p.user_collected,
        require_all(&p.user_collected_by_index, "user_collected_property_at")
    );
}

#[test]
fn table_properties_agree_across_two_reads_of_the_same_file() {
    // Two flushes of identical content should produce identical properties everywhere the
    // values are not per file. This catches a getter that returns whatever happens to be at a
    // fixed offset rather than reading the named field.
    let path = DBPath::new("_rust_rocksdb_table_properties_stable");
    let capture = Capture::default();
    {
        let db = DB::open(&base_options(&capture), &path).unwrap();
        write_and_flush(&db);
        write_and_flush(&db);
    }

    let flushes = capture.flushes();
    assert_eq!(flushes.len(), 2);
    let (first, second) = (&flushes[0].props, &flushes[1].props);

    assert_eq!(first.num_entries, second.num_entries);
    assert_eq!(first.raw_key_size, second.raw_key_size);
    assert_eq!(first.raw_value_size, second.raw_value_size);
    assert_eq!(first.num_data_blocks, second.num_data_blocks);
    assert_eq!(first.column_family_name, second.column_family_name);
    assert_eq!(first.comparator_name, second.comparator_name);
    assert_eq!(first.compression_name, second.compression_name);
    assert_eq!(first.compression_options, second.compression_options);
    assert_eq!(first.user_collected, second.user_collected);
    assert_eq!(first.format_version, second.format_version);
    assert_eq!(
        first.data_block_restart_interval,
        second.data_block_restart_interval
    );
    assert_eq!(
        first.index_block_restart_interval,
        second.index_block_restart_interval
    );
    // Same keys and same value lengths in both files, so the index separators resolve the
    // same way and this flag has to land on the same side twice.
    assert_eq!(first.index_key_is_user_key, second.index_key_is_user_key);
    assert_eq!(
        first.index_value_is_delta_encoded,
        second.index_value_is_delta_encoded
    );
    assert_eq!(
        first.db_id, second.db_id,
        "the DB identity does not change between flushes"
    );
    assert_eq!(
        first.db_session_id, second.db_session_id,
        "the session id does not change within one open"
    );

    // The two files are still distinct.
    assert_ne!(first.orig_file_number, second.orig_file_number);
    assert!(first.key_largest_seqno < second.key_smallest_seqno);
}

/// Whether `haystack` contains `needle` as a contiguous run of bytes.
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

const PROP_COUNTS_BINARY: &[u8] = b"test.entry_counts.bin";
const PROP_CF_ID: &[u8] = b"test.cf_id";
const PROP_BINARY_WITH_NUL: &[u8] = b"test.binary\0key";
const PROP_READABLE_SUMMARY: &[u8] = b"test.summary";

#[derive(Default)]
struct EntryCountsCollector {
    cf_id: u32,
    puts: u64,
    deletes: u64,
    single_deletes: u64,
    merges: u64,
    range_deletions: u64,
    other: u64,
    max_seq: u64,
    last_file_size: u64,
}

impl EntryCountsCollector {
    fn encode_counts(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(40);
        out.extend_from_slice(&self.puts.to_le_bytes());
        out.extend_from_slice(&self.deletes.to_le_bytes());
        out.extend_from_slice(&self.single_deletes.to_le_bytes());
        out.extend_from_slice(&self.merges.to_le_bytes());
        out.extend_from_slice(&self.range_deletions.to_le_bytes());
        out
    }

    fn decode_counts(bytes: &[u8]) -> (u64, u64, u64, u64, u64) {
        assert_eq!(bytes.len(), 40);
        let read_u64 =
            |offset: usize| u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap());
        (
            read_u64(0),
            read_u64(8),
            read_u64(16),
            read_u64(24),
            read_u64(32),
        )
    }
}

impl TablePropertiesCollector for EntryCountsCollector {
    fn add_user_key(
        &mut self,
        _key: &[u8],
        _value: &[u8],
        entry_type: TablePropertiesEntryType,
        seq: u64,
        file_size: u64,
    ) -> Result<(), String> {
        match entry_type {
            TablePropertiesEntryType::Put => self.puts += 1,
            TablePropertiesEntryType::Delete => self.deletes += 1,
            TablePropertiesEntryType::SingleDelete => self.single_deletes += 1,
            TablePropertiesEntryType::Merge => self.merges += 1,
            TablePropertiesEntryType::RangeDeletion => self.range_deletions += 1,
            _ => self.other += 1,
        }
        self.max_seq = self.max_seq.max(seq);
        self.last_file_size = file_size;
        Ok(())
    }

    fn finish(&mut self, properties: &mut BTreeMap<Vec<u8>, Vec<u8>>) -> Result<(), String> {
        properties.insert(PROP_COUNTS_BINARY.to_vec(), self.encode_counts());
        properties.insert(PROP_CF_ID.to_vec(), self.cf_id.to_le_bytes().to_vec());
        // Exercise arbitrary binary data containing embedded NUL bytes.
        properties.insert(PROP_BINARY_WITH_NUL.to_vec(), b"val\0with\0nuls".to_vec());
        Ok(())
    }

    fn readable_properties(&self) -> BTreeMap<Vec<u8>, Vec<u8>> {
        BTreeMap::from([(
            PROP_READABLE_SUMMARY.to_vec(),
            format!(
                "puts={},dels={},sdels={},merges={},rdels={}",
                self.puts, self.deletes, self.single_deletes, self.merges, self.range_deletions
            )
            .into_bytes(),
        )])
    }

    fn name(&self) -> &CStr {
        c"EntryCountsCollector"
    }
}

struct EntryCountsFactory {
    created: Arc<AtomicUsize>,
    dropped: Arc<AtomicUsize>,
    skip_cf_id: Option<u32>,
}

impl EntryCountsFactory {
    fn new(created: Arc<AtomicUsize>, dropped: Arc<AtomicUsize>) -> Self {
        Self {
            created,
            dropped,
            skip_cf_id: None,
        }
    }
}

impl Drop for EntryCountsFactory {
    fn drop(&mut self) {
        self.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

impl TablePropertiesCollectorFactory for EntryCountsFactory {
    type Collector = EntryCountsCollector;

    fn create(&self, context: TablePropertiesCollectorContext) -> Option<Self::Collector> {
        if self.skip_cf_id == Some(context.column_family_id()) {
            return None;
        }
        self.created.fetch_add(1, Ordering::SeqCst);
        Some(EntryCountsCollector {
            cf_id: context.column_family_id(),
            ..Default::default()
        })
    }

    fn name(&self) -> &CStr {
        c"EntryCountsFactory"
    }
}

fn find_user_prop<'a>(props: &'a TableProperties<'a>, key: &[u8]) -> Option<&'a [u8]> {
    props
        .user_collected_properties()
        .find_map(|(k, v)| (k == key).then_some(v))
}

fn concat_merge(
    _new_key: &[u8],
    existing_val: Option<&[u8]>,
    operands: &MergeOperands,
) -> Option<Vec<u8>> {
    let mut result = existing_val.map_or_else(Vec::new, <[u8]>::to_vec);
    for op in operands {
        result.extend_from_slice(op);
    }
    Some(result)
}

#[test]
fn custom_collector_counts_all_entry_types_and_queries_all_tables() {
    let path = DBPath::new("_rust_rocksdb_tpc_entry_types");
    let capture = Capture::default();
    let created = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicUsize::new(0));

    let mut opts = base_options(&capture);
    opts.set_merge_operator_associative("concat_merge", concat_merge);
    opts.add_table_properties_collector_factory(EntryCountsFactory::new(
        Arc::clone(&created),
        Arc::clone(&dropped),
    ));

    let db = DB::open(&opts, &path).unwrap();

    // Empty DB has no SST tables yet.
    let empty_props = db.get_properties_of_all_tables().unwrap();
    assert!(empty_props.is_empty());
    assert_eq!(empty_props.len(), 0);
    assert!(empty_props.get(0).is_none());
    assert_eq!(empty_props.iter().count(), 0);

    // Write entries covering Put, Delete, SingleDelete, Merge, and RangeDeletion.
    let mut batch = WriteBatch::default();
    batch.put(b"a_put1", b"v1");
    batch.put(b"a_put2", b"v2");
    batch.put(b"a_put3", b"v3");
    batch.delete(b"b_del1");
    batch.delete(b"b_del2");
    batch.single_delete(b"c_sdel1");
    batch.merge(b"d_merge1", b"m1");
    batch.merge(b"d_merge2", b"m2");
    batch.delete_range(b"e_a", b"e_z");
    db.write(&batch).unwrap();
    db.flush_opt(&flush_opts()).unwrap();

    assert_eq!(created.load(Ordering::SeqCst), 1);

    // Verify readable_properties on the flush event listener callback.
    let flushes = capture.flushes();
    assert_eq!(flushes.len(), 1);
    assert_eq!(
        flushes[0].props.property_collectors_names,
        b"[EntryCountsFactory]"
    );
    assert_eq!(
        flushes[0].props.readable,
        vec![(
            PROP_READABLE_SUMMARY.to_vec(),
            b"puts=3,dels=2,sdels=1,merges=2,rdels=1".to_vec()
        )]
    );

    // Verify get_properties_of_all_tables returns the SST and custom binary properties.
    let all = db.get_properties_of_all_tables().unwrap();
    assert!(!all.is_empty());
    assert_eq!(all.len(), 1);
    assert!(all.get(1).is_none());

    let (name, props) = all.get(0).unwrap();
    assert!(!name.is_empty());
    let counts_bytes = find_user_prop(&props, PROP_COUNTS_BINARY).unwrap();
    assert_eq!(
        EntryCountsCollector::decode_counts(counts_bytes),
        (3, 2, 1, 2, 1)
    );
    let cf_id_bytes = find_user_prop(&props, PROP_CF_ID).unwrap();
    assert_eq!(u32::from_le_bytes(cf_id_bytes.try_into().unwrap()), 0);
    assert_eq!(
        find_user_prop(&props, PROP_BINARY_WITH_NUL),
        Some(b"val\0with\0nuls".as_slice())
    );

    // Verify IntoIterator and DoubleEndedIterator agree with get().
    let iter_names: Vec<Vec<u8>> = (&all).into_iter().map(|(n, _)| n.to_vec()).collect();
    let rev_names: Vec<Vec<u8>> = all.iter().rev().map(|(n, _)| n.to_vec()).collect();
    assert_eq!(iter_names, vec![name.to_vec()]);
    assert_eq!(rev_names, iter_names);

    drop(all);
    drop(db);
    drop(opts);
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
}

#[test]
fn get_properties_of_all_tables_cf_and_skip_by_cf_id() {
    let path = DBPath::new("_rust_rocksdb_tpc_cf");
    let created = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicUsize::new(0));

    let mut db_opts = Options::default();
    db_opts.create_if_missing(true);
    db_opts.create_missing_column_families(true);
    db_opts.set_disable_auto_compactions(true);

    let mut cf_a_opts = Options::default();
    cf_a_opts.set_disable_auto_compactions(true);
    cf_a_opts.add_table_properties_collector_factory(EntryCountsFactory::new(
        Arc::clone(&created),
        Arc::clone(&dropped),
    ));

    // CF "cf_skip" declines collection on its own CF id (which will be 2).
    let mut cf_skip_opts = Options::default();
    cf_skip_opts.set_disable_auto_compactions(true);
    let mut skip_factory = EntryCountsFactory::new(Arc::clone(&created), Arc::clone(&dropped));
    skip_factory.skip_cf_id = Some(2);
    cf_skip_opts.add_table_properties_collector_factory(skip_factory);

    let cfs = vec![
        ColumnFamilyDescriptor::new("default", Options::default()),
        ColumnFamilyDescriptor::new("cf_a", cf_a_opts),
        ColumnFamilyDescriptor::new("cf_skip", cf_skip_opts),
    ];

    let db = DB::open_cf_descriptors(&db_opts, &path, cfs).unwrap();
    let cf_a = db.cf_handle("cf_a").unwrap();
    let cf_skip = db.cf_handle("cf_skip").unwrap();

    for i in 0..5 {
        db.put_cf(&cf_a, format!("ak{i}"), format!("av{i}"))
            .unwrap();
    }
    db.flush_cf(&cf_a).unwrap();

    for i in 0..3 {
        db.put_cf(&cf_skip, format!("sk{i}"), format!("sv{i}"))
            .unwrap();
    }
    db.flush_cf(&cf_skip).unwrap();

    // Default CF has no SSTs.
    assert!(db.get_properties_of_all_tables().unwrap().is_empty());

    // cf_a has 1 SST with 5 puts and CF id 1.
    let props_a = db.get_properties_of_all_tables_cf(&cf_a).unwrap();
    assert_eq!(props_a.len(), 1);
    let (_, p_a) = props_a.get(0).unwrap();
    assert_eq!(
        EntryCountsCollector::decode_counts(find_user_prop(&p_a, PROP_COUNTS_BINARY).unwrap()),
        (5, 0, 0, 0, 0)
    );
    assert_eq!(
        u32::from_le_bytes(
            find_user_prop(&p_a, PROP_CF_ID)
                .unwrap()
                .try_into()
                .unwrap()
        ),
        1
    );

    // cf_skip declined collection via returning None, so custom properties are absent.
    let props_skip = db.get_properties_of_all_tables_cf(&cf_skip).unwrap();
    assert_eq!(props_skip.len(), 1);
    let (_, p_skip) = props_skip.get(0).unwrap();
    assert!(find_user_prop(&p_skip, PROP_COUNTS_BINARY).is_none());
}

#[test]
fn get_properties_of_tables_in_range_and_cf_filter_by_key_range() {
    let path = DBPath::new("_rust_rocksdb_tpc_in_range");
    let created = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicUsize::new(0));

    let mut db_opts = Options::default();
    db_opts.create_if_missing(true);
    db_opts.create_missing_column_families(true);
    db_opts.set_disable_auto_compactions(true);
    db_opts.add_table_properties_collector_factory(EntryCountsFactory::new(
        Arc::clone(&created),
        Arc::clone(&dropped),
    ));

    let mut cf_opts = Options::default();
    cf_opts.set_disable_auto_compactions(true);
    cf_opts.add_table_properties_collector_factory(EntryCountsFactory::new(
        Arc::clone(&created),
        Arc::clone(&dropped),
    ));

    let cfs = vec![
        ColumnFamilyDescriptor::new("default", db_opts.clone()),
        ColumnFamilyDescriptor::new("other", cf_opts),
    ];

    let db = DB::open_cf_descriptors(&db_opts, &path, cfs).unwrap();
    let other_cf = db.cf_handle("other").unwrap();

    // Create 3 disjoint SST files in default CF: [a0..a9], [m0..m9], [z0..z9].
    for i in 0..10 {
        db.put(format!("a{i}"), b"v").unwrap();
    }
    db.flush_opt(&flush_opts()).unwrap();

    for i in 0..10 {
        db.put(format!("m{i}"), b"v").unwrap();
    }
    db.flush_opt(&flush_opts()).unwrap();

    for i in 0..10 {
        db.put(format!("z{i}"), b"v").unwrap();
    }
    db.flush_opt(&flush_opts()).unwrap();

    // Create 2 disjoint SST files in "other" CF: [b0..b4], [y0..y4].
    for i in 0..5 {
        db.put_cf(&other_cf, format!("b{i}"), b"v").unwrap();
    }
    db.flush_cf(&other_cf).unwrap();

    for i in 0..5 {
        db.put_cf(&other_cf, format!("y{i}"), b"v").unwrap();
    }
    db.flush_cf(&other_cf).unwrap();

    // Empty ranges slice returns empty collection.
    assert!(
        db.get_properties_of_tables_in_range(&[])
            .unwrap()
            .is_empty()
    );

    // Non-overlapping range returns 0 tables.
    let none = db
        .get_properties_of_tables_in_range(&[Range::new(b"f0", b"g9")])
        .unwrap();
    assert_eq!(none.len(), 0);

    // Single range overlapping only [m0..m9] returns 1 table.
    let mid = db
        .get_properties_of_tables_in_range(&[Range::new(b"m2", b"m5")])
        .unwrap();
    assert_eq!(mid.len(), 1);
    let (_, mid_props) = mid.get(0).unwrap();
    assert_eq!(mid_props.num_entries(), 10);
    assert_eq!(
        EntryCountsCollector::decode_counts(
            find_user_prop(&mid_props, PROP_COUNTS_BINARY).unwrap()
        ),
        (10, 0, 0, 0, 0)
    );

    // Multi-range query matching [a0..a9] and [z0..z9] returns 2 tables.
    let ends = db
        .get_properties_of_tables_in_range(&[Range::new(b"a0", b"a1"), Range::new(b"z8", b"z9")])
        .unwrap();
    assert_eq!(ends.len(), 2);

    // CF-scoped range query matches only [y0..y4] in "other" CF.
    let cf_range = db
        .get_properties_of_tables_in_range_cf(&other_cf, &[Range::new(b"y0", b"y9")])
        .unwrap();
    assert_eq!(cf_range.len(), 1);
    let (_, cf_props) = cf_range.get(0).unwrap();
    assert_eq!(
        EntryCountsCollector::decode_counts(find_user_prop(&cf_props, PROP_COUNTS_BINARY).unwrap()),
        (5, 0, 0, 0, 0)
    );
}

#[test]
fn options_clone_and_drop_keeps_collector_factory_alive_without_double_free() {
    let path = DBPath::new("_rust_rocksdb_tpc_options_clone");
    let created = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicUsize::new(0));

    let cloned_opts = {
        let mut orig_opts = Options::default();
        orig_opts.create_if_missing(true);
        orig_opts.set_disable_auto_compactions(true);
        orig_opts.add_table_properties_collector_factory(EntryCountsFactory::new(
            Arc::clone(&created),
            Arc::clone(&dropped),
        ));
        let cloned = orig_opts.clone();
        // Dropping original Options must not destroy the shared factory.
        drop(orig_opts);
        assert_eq!(dropped.load(Ordering::SeqCst), 0);
        cloned
    };

    let db = DB::open(&cloned_opts, &path).unwrap();
    // Dropping the cloned Options after opening DB must also keep the factory alive.
    drop(cloned_opts);
    assert_eq!(dropped.load(Ordering::SeqCst), 0);

    for i in 0..4 {
        db.put(format!("k{i}"), b"v").unwrap();
    }
    db.flush_opt(&flush_opts()).unwrap();

    assert_eq!(created.load(Ordering::SeqCst), 1);
    let all = db.get_properties_of_all_tables().unwrap();
    assert_eq!(all.len(), 1);
    let (_, props) = all.get(0).unwrap();
    assert_eq!(
        EntryCountsCollector::decode_counts(find_user_prop(&props, PROP_COUNTS_BINARY).unwrap()),
        (4, 0, 0, 0, 0)
    );

    drop(all);
    drop(db);
    // Once the DB closes, the last shared_ptr reference drops and the factory destructor runs once.
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
}

struct FailingCollector {
    fail_add: bool,
    fail_finish: bool,
    readable_called: Arc<AtomicBool>,
}

impl TablePropertiesCollector for FailingCollector {
    fn add_user_key(
        &mut self,
        _key: &[u8],
        _value: &[u8],
        _entry_type: TablePropertiesEntryType,
        _seq: u64,
        _file_size: u64,
    ) -> Result<(), String> {
        if self.fail_add {
            Err("simulated add_user_key error".into())
        } else {
            Ok(())
        }
    }

    fn finish(&mut self, properties: &mut BTreeMap<Vec<u8>, Vec<u8>>) -> Result<(), String> {
        properties.insert(
            b"test.failing.prop".to_vec(),
            b"should_not_persist".to_vec(),
        );
        if self.fail_finish {
            Err("simulated finish error".into())
        } else {
            Ok(())
        }
    }

    fn readable_properties(&self) -> BTreeMap<Vec<u8>, Vec<u8>> {
        self.readable_called.store(true, Ordering::SeqCst);
        BTreeMap::from([(b"test.failing.readable".to_vec(), b"yes".to_vec())])
    }

    fn name(&self) -> &CStr {
        c"FailingCollector"
    }
}

struct FailingCollectorFactory {
    fail_add: bool,
    fail_finish: bool,
    readable_called: Arc<AtomicBool>,
}

impl TablePropertiesCollectorFactory for FailingCollectorFactory {
    type Collector = FailingCollector;

    fn create(&self, _context: TablePropertiesCollectorContext) -> Option<Self::Collector> {
        Some(FailingCollector {
            fail_add: self.fail_add,
            fail_finish: self.fail_finish,
            readable_called: Arc::clone(&self.readable_called),
        })
    }

    fn name(&self) -> &CStr {
        c"FailingCollectorFactory"
    }
}

#[test]
fn collector_errors_and_multi_sst_compaction() {
    let path = DBPath::new("_rust_rocksdb_tpc_errors_and_compaction");
    let created = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicUsize::new(0));
    let readable_called = Arc::new(AtomicBool::new(false));

    let mut opts = Options::default();
    opts.create_if_missing(true);
    opts.set_disable_auto_compactions(true);
    // Register both a failing collector and a healthy collector together.
    opts.add_table_properties_collector_factory(FailingCollectorFactory {
        fail_add: true,
        fail_finish: true,
        readable_called: Arc::clone(&readable_called),
    });
    opts.add_table_properties_collector_factory(EntryCountsFactory::new(
        Arc::clone(&created),
        Arc::clone(&dropped),
    ));

    let db = DB::open(&opts, &path).unwrap();

    // Flush 1: 3 puts.
    for i in 0..3 {
        db.put(format!("k{i}"), b"v1").unwrap();
    }
    db.flush_opt(&flush_opts()).unwrap();

    // Flush 2: overwrite k0, delete k1, add k3.
    db.put(b"k0", b"v2").unwrap();
    db.delete(b"k1").unwrap();
    db.put(b"k3", b"v2").unwrap();
    db.flush_opt(&flush_opts()).unwrap();

    let pre_compact = db.get_properties_of_all_tables().unwrap();
    assert_eq!(pre_compact.len(), 2);
    // Failing collector returned Err from finish(): its property must NOT be written,
    // and RocksDB must not invoke its readable_properties().
    assert!(!readable_called.load(Ordering::SeqCst));
    for (_, props) in &pre_compact {
        assert!(find_user_prop(&props, b"test.failing.prop").is_none());
        assert!(find_user_prop(&props, PROP_COUNTS_BINARY).is_some());
    }
    drop(pre_compact);

    // Compact all SSTs down to a single bottommost SST (k0, k2, k3 survive; k1 tombstone drops).
    db.compact_range(None::<&[u8]>, None::<&[u8]>);

    let post_compact = db.get_properties_of_all_tables().unwrap();
    assert_eq!(post_compact.len(), 1);
    let (_, compacted_props) = post_compact.get(0).unwrap();
    assert!(find_user_prop(&compacted_props, b"test.failing.prop").is_none());
    assert_eq!(
        EntryCountsCollector::decode_counts(
            find_user_prop(&compacted_props, PROP_COUNTS_BINARY).unwrap()
        ),
        (3, 0, 0, 0, 0)
    );
    // 2 flushes + 1 compaction output SST = 3 collectors created.
    assert_eq!(created.load(Ordering::SeqCst), 3);
}
