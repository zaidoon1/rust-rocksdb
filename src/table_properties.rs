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

//! Read-only SST table properties, custom collectors, and DB table property queries.
//!
//! [`TableProperties`] is the wrapper over RocksDB's `TableProperties`: the sizes, counts,
//! and names recorded when the file was written, plus anything a [`TablePropertiesCollector`]
//! added on top.
//!
//! You obtain a [`TableProperties`] either borrowed from an event listener callback (flush,
//! compaction, or external file ingestion) or from a [`TablePropertiesCollection`] returned
//! by [`DBCommon::get_properties_of_all_tables`](crate::DBCommon::get_properties_of_all_tables)
//! and [`DBCommon::get_properties_of_tables_in_range`](crate::DBCommon::get_properties_of_tables_in_range).
//! The `'a` lifetime ties the wrapper and every byte slice it hands back to that owner, so
//! nothing here outlives the callback or collection it came from.
//!
//! To attach custom properties when SST files are built, implement
//! [`TablePropertiesCollector`] and [`TablePropertiesCollectorFactory`] and register the
//! factory with
//! [`Options::add_table_properties_collector_factory`](crate::Options::add_table_properties_collector_factory).
//!
//! String-like getters return raw bytes rather than `str`. RocksDB does not guarantee UTF-8
//! for user collected properties, and the built in names are only ASCII by convention. The
//! slices point straight into the C++ strings, so reading them copies and allocates nothing.

use std::collections::BTreeMap;
use std::ffi::CStr;
use std::iter::FusedIterator;
use std::marker::PhantomData;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process;
use std::ptr::{self, NonNull};

use libc::{c_char, c_uchar, c_void};

use crate::ffi;
use crate::ffi_util::bytes_from_raw;

/// Shared signature of the `rocksdb_table_properties_*` string getters.
type StringGetter =
    unsafe extern "C" fn(*const ffi::rocksdb_table_properties_t, *mut usize) -> *const c_char;

/// Shared signature of the property map key and value accessors.
type MapEntryGetter = unsafe extern "C" fn(
    *const ffi::rocksdb_table_properties_t,
    usize,
    *mut usize,
) -> *const c_char;

/// Properties of one SST file, borrowed from the event that produced it.
pub struct TableProperties<'a> {
    inner: *const ffi::rocksdb_table_properties_t,
    _marker: PhantomData<&'a ()>,
}

impl<'a> TableProperties<'a> {
    /// Wraps a table properties pointer owned by RocksDB.
    ///
    /// # Safety
    ///
    /// `inner` must point to a live `rocksdb_table_properties_t` that stays valid for all of
    /// `'a`. RocksDB owns the object, so the caller must never free it and must not pick an
    /// `'a` that outlives the flush, compaction, or ingestion info it was read from.
    pub(crate) unsafe fn from_ptr(
        inner: *const ffi::rocksdb_table_properties_t,
    ) -> TableProperties<'a> {
        TableProperties {
            inner,
            _marker: PhantomData,
        }
    }

    /// File number at creation time, or 0 when unknown. When known it identifies the SST file
    /// uniquely in combination with [`Self::db_session_id`].
    pub fn orig_file_number(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_orig_file_number(self.inner) }
    }

    /// Total size of all data blocks.
    pub fn data_size(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_data_size(self.inner) }
    }

    /// Total uncompressed size of all data blocks. Recorded since RocksDB 10.7.
    pub fn uncompressed_data_size(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_uncompressed_data_size(self.inner) }
    }

    /// Size of the index block.
    pub fn index_size(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_index_size(self.inner) }
    }

    /// Number of index partitions, set only when the two level index search is used.
    pub fn index_partitions(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_index_partitions(self.inner) }
    }

    /// Size of the top level index, set only when the two level index search is used.
    pub fn top_level_index_size(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_top_level_index_size(self.inner) }
    }

    /// Whether index keys are plain user keys. When false they also carry the 8 byte sequence
    /// number of the internal key format.
    pub fn index_key_is_user_key(&self) -> bool {
        unsafe { ffi::rocksdb_table_properties_index_key_is_user_key(self.inner) != 0 }
    }

    /// Whether index values are delta encoded.
    pub fn index_value_is_delta_encoded(&self) -> bool {
        unsafe { ffi::rocksdb_table_properties_index_value_is_delta_encoded(self.inner) != 0 }
    }

    /// Whether the UDI is the primary index for reads. The standard index is still fully
    /// populated alongside it, except in
    /// [`CustomOnly`](crate::BlockBasedIndexMode::CustomOnly) files, where it is a stub.
    pub fn udi_is_primary_index(&self) -> bool {
        unsafe { ffi::rocksdb_table_properties_udi_is_primary_index(self.inner) != 0 }
    }

    /// Whether the standard index is only a stub that satisfies the file format and cannot
    /// serve reads. True for files written in
    /// [`CustomOnly`](crate::BlockBasedIndexMode::CustomOnly) mode.
    pub fn standard_index_is_stub(&self) -> bool {
        unsafe { ffi::rocksdb_table_properties_standard_index_is_stub(self.inner) != 0 }
    }

    /// Size of the filter block.
    pub fn filter_size(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_filter_size(self.inner) }
    }

    /// Total key size before compression and block encoding.
    pub fn raw_key_size(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_raw_key_size(self.inner) }
    }

    /// Total value size before compression and block encoding.
    pub fn raw_value_size(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_raw_value_size(self.inner) }
    }

    /// Number of data blocks in this file.
    pub fn num_data_blocks(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_num_data_blocks(self.inner) }
    }

    /// Data blocks stored uncompressed because the compressed output blew past the ratio limit
    /// in `CompressionOptions::max_compressed_bytes_per_kb`.
    pub fn num_data_blocks_compression_rejected(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_num_data_blocks_compression_rejected(self.inner) }
    }

    /// Data blocks stored uncompressed because compression was never attempted, for example
    /// with `kNoCompression` or with no compressor available.
    pub fn num_data_blocks_compression_bypassed(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_num_data_blocks_compression_bypassed(self.inner) }
    }

    /// Number of uniform blocks in this file.
    pub fn num_uniform_blocks(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_num_uniform_blocks(self.inner) }
    }

    /// Number of entries in this file.
    pub fn num_entries(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_num_entries(self.inner) }
    }

    /// Number of unique entries, keys or prefixes, added to the filter.
    pub fn num_filter_entries(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_num_filter_entries(self.inner) }
    }

    /// Number of deletions in this file.
    pub fn num_deletions(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_num_deletions(self.inner) }
    }

    /// Number of merge operands in this file.
    pub fn num_merge_operands(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_num_merge_operands(self.inner) }
    }

    /// Number of range deletions in this file.
    pub fn num_range_deletions(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_num_range_deletions(self.inner) }
    }

    /// SST format version, reserved for backward compatibility.
    pub fn format_version(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_format_version(self.inner) }
    }

    /// Byte length shared by every key, or 0 when keys are variable length.
    pub fn fixed_key_len(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_fixed_key_len(self.inner) }
    }

    /// Id of the column family this file belongs to, matching [`Self::column_family_name`]. An
    /// unknown column family reads back as `i32::MAX`.
    pub fn column_family_id(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_column_family_id(self.inner) }
    }

    /// Oldest ancestor time, 0 when unknown. For a flush this is the oldest key time in the
    /// file, falling back to the flush time. For a compaction it is the oldest such time across
    /// all input files, falling back to when this output file was created.
    pub fn creation_time(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_creation_time(self.inner) }
    }

    /// Timestamp of the earliest key, 0 when unknown.
    pub fn oldest_key_time(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_oldest_key_time(self.inner) }
    }

    /// Timestamp of the newest key, 0 when unknown.
    pub fn newest_key_time(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_newest_key_time(self.inner) }
    }

    /// Time the SST file was actually created, 0 when unknown.
    pub fn file_creation_time(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_file_creation_time(self.inner) }
    }

    /// Estimated size of the data blocks under a relatively slower compression algorithm, 0
    /// when unknown. Comes from `ColumnFamilyOptions::sample_for_compression`.
    pub fn slow_compression_estimated_data_size(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_slow_compression_estimated_data_size(self.inner) }
    }

    /// Estimated size of the data blocks under a relatively faster compression algorithm, 0
    /// when unknown. Comes from `ColumnFamilyOptions::sample_for_compression`.
    pub fn fast_compression_estimated_data_size(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_fast_compression_estimated_data_size(self.inner) }
    }

    /// Offset where the tail of the file begins, meaning every block after the data blocks.
    pub fn tail_start_offset(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_tail_start_offset(self.inner) }
    }

    /// Value of `AdvancedColumnFamilyOptions::persist_user_defined_timestamps` when the file
    /// was written. Defaults to true and is only recorded in the file when false.
    pub fn user_defined_timestamps_persisted(&self) -> bool {
        unsafe { ffi::rocksdb_table_properties_user_defined_timestamps_persisted(self.inner) != 0 }
    }

    /// Largest sequence number among the keys in this file. Only meaningful when
    /// [`Self::has_key_largest_seqno`] is true, otherwise it reads back as `u64::MAX`.
    pub fn key_largest_seqno(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_key_largest_seqno(self.inner) }
    }

    /// Smallest sequence number among the keys in this file. Only meaningful when
    /// [`Self::has_key_smallest_seqno`] is true, otherwise it reads back as `u64::MAX`.
    pub fn key_smallest_seqno(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_key_smallest_seqno(self.inner) }
    }

    /// Whether [`Self::key_largest_seqno`] holds a real sequence number. It should be true
    /// unless the file is empty.
    pub fn has_key_largest_seqno(&self) -> bool {
        unsafe { ffi::rocksdb_table_properties_has_key_largest_seqno(self.inner) != 0 }
    }

    /// Whether [`Self::key_smallest_seqno`] holds a real sequence number. It should be true
    /// unless the file is empty.
    pub fn has_key_smallest_seqno(&self) -> bool {
        unsafe { ffi::rocksdb_table_properties_has_key_smallest_seqno(self.inner) != 0 }
    }

    /// Restart interval used for data blocks when the file was written, 0 when unknown.
    pub fn data_block_restart_interval(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_data_block_restart_interval(self.inner) }
    }

    /// Restart interval used for index blocks when the file was written, 0 when unknown.
    pub fn index_block_restart_interval(&self) -> u64 {
        unsafe { ffi::rocksdb_table_properties_index_block_restart_interval(self.inner) }
    }

    /// Whether data blocks store keys and values separately. The block footer is the real
    /// source of truth, this property exists for debugging and validation.
    pub fn separate_key_value_in_data_block(&self) -> bool {
        unsafe { ffi::rocksdb_table_properties_separate_key_value_in_data_block(self.inner) != 0 }
    }

    /// DB identity, generated the first time the DB was created. Empty when unset.
    pub fn db_id(&self) -> &'a [u8] {
        self.string_field(ffi::rocksdb_table_properties_db_id)
    }

    /// DB session identity, regenerated every time the DB is opened. Empty when unset.
    pub fn db_session_id(&self) -> &'a [u8] {
        self.string_field(ffi::rocksdb_table_properties_db_session_id)
    }

    /// Location of the machine hosting the DB, the hostname by default. It can change whenever
    /// the DB is reopened.
    pub fn db_host_id(&self) -> &'a [u8] {
        self.string_field(ffi::rocksdb_table_properties_db_host_id)
    }

    /// Name of the column family this file belongs to. Empty when the column family is unknown.
    pub fn column_family_name(&self) -> &'a [u8] {
        self.string_field(ffi::rocksdb_table_properties_column_family_name)
    }

    /// Name of the filter policy used for this file. Empty when no filter policy was used.
    pub fn filter_policy_name(&self) -> &'a [u8] {
        self.string_field(ffi::rocksdb_table_properties_filter_policy_name)
    }

    /// Name of the comparator used for this file.
    pub fn comparator_name(&self) -> &'a [u8] {
        self.string_field(ffi::rocksdb_table_properties_comparator_name)
    }

    /// Name of the merge operator used for this file. Reads back as `nullptr` when no merge
    /// operator was used.
    pub fn merge_operator_name(&self) -> &'a [u8] {
        self.string_field(ffi::rocksdb_table_properties_merge_operator_name)
    }

    /// Name of the prefix extractor used for this file. Reads back as `nullptr` when no prefix
    /// extractor was used.
    pub fn prefix_extractor_name(&self) -> &'a [u8] {
        self.string_field(ffi::rocksdb_table_properties_prefix_extractor_name)
    }

    /// Comma separated names of the property collector factories used for this file.
    pub fn property_collectors_names(&self) -> &'a [u8] {
        self.string_field(ffi::rocksdb_table_properties_property_collectors_names)
    }

    /// Identifies the compression algorithm or schema used for this file. Below format version
    /// 7 it is a built in compression type name, from version 7 on it is
    /// `<compatibility_name>;<hex coded compression types>;<future use>`.
    pub fn compression_name(&self) -> &'a [u8] {
        self.string_field(ffi::rocksdb_table_properties_compression_name)
    }

    /// Compression options used to compress this file.
    pub fn compression_options(&self) -> &'a [u8] {
        self.string_field(ffi::rocksdb_table_properties_compression_options)
    }

    /// Delta encoded sequence number to time mapping.
    pub fn seqno_to_time_mapping(&self) -> &'a [u8] {
        self.string_field(ffi::rocksdb_table_properties_seqno_to_time_mapping)
    }

    /// Number of user collected properties recorded for this file.
    pub fn user_collected_properties_count(&self) -> usize {
        unsafe { ffi::rocksdb_table_properties_user_collected_properties_count(self.inner) }
    }

    /// The user collected property at `pos` in key order, or `None` once `pos` runs past the
    /// end.
    ///
    /// Costs O(pos): the C API walks the underlying `std::map` from the beginning on every
    /// call, so random access here is not cheap.
    pub fn user_collected_property_at(&self, pos: usize) -> Option<(&'a [u8], &'a [u8])> {
        self.map_entry_at(
            pos,
            ffi::rocksdb_table_properties_user_collected_properties_key_at,
            ffi::rocksdb_table_properties_user_collected_properties_value_at,
        )
    }

    /// Walks the user collected properties in key order, borrowing every key and value.
    ///
    /// Lazy and allocation free, but each step costs O(pos) because the C API walks the map
    /// from the beginning for every lookup. A full pass over n properties is therefore O(n^2),
    /// which is fine for the handful of entries most collectors emit and slow if you have
    /// thousands.
    pub fn user_collected_properties(&self) -> impl Iterator<Item = (&'a [u8], &'a [u8])> + '_ {
        (0..self.user_collected_properties_count())
            .map_while(move |pos| self.user_collected_property_at(pos))
    }

    /// Number of human readable properties recorded for this file. These are what collectors
    /// return from `GetReadableProperties` and exist for logging.
    pub fn readable_properties_count(&self) -> usize {
        unsafe { ffi::rocksdb_table_properties_readable_properties_count(self.inner) }
    }

    /// The readable property at `pos` in key order, or `None` once `pos` runs past the end.
    ///
    /// Costs O(pos): the C API walks the underlying `std::map` from the beginning on every
    /// call, so random access here is not cheap.
    pub fn readable_property_at(&self, pos: usize) -> Option<(&'a [u8], &'a [u8])> {
        self.map_entry_at(
            pos,
            ffi::rocksdb_table_properties_readable_properties_key_at,
            ffi::rocksdb_table_properties_readable_properties_value_at,
        )
    }

    /// Walks the human readable properties in key order, borrowing every key and value.
    ///
    /// Lazy and allocation free, but each step costs O(pos) because the C API walks the map
    /// from the beginning for every lookup. A full pass over n properties is therefore O(n^2),
    /// which is fine for the handful of entries most collectors emit and slow if you have
    /// thousands.
    pub fn readable_properties(&self) -> impl Iterator<Item = (&'a [u8], &'a [u8])> + '_ {
        (0..self.readable_properties_count()).map_while(move |pos| self.readable_property_at(pos))
    }

    /// Reads one of the borrowed string fields as raw bytes.
    fn string_field(&self, getter: StringGetter) -> &'a [u8] {
        let mut len: usize = 0;
        // SAFETY: `self.inner` is valid for `'a` and the getter writes the byte length through
        // `len`, returning an interior pointer into a string RocksDB owns.
        unsafe {
            let ptr = getter(self.inner, &raw mut len);
            bytes_from_raw(ptr, len)
        }
    }

    /// Reads one key and value pair out of a property map, or `None` when `pos` is out of range.
    ///
    /// The C API signals out of range with a null key pointer, and the value pointer of an
    /// entry that exists is never null even when the value is empty.
    fn map_entry_at(
        &self,
        pos: usize,
        key_at: MapEntryGetter,
        value_at: MapEntryGetter,
    ) -> Option<(&'a [u8], &'a [u8])> {
        let mut key_len: usize = 0;
        let mut value_len: usize = 0;
        // SAFETY: `self.inner` is valid for `'a`, both getters bounds check `pos` themselves,
        // and they write the byte lengths through the out params they are given.
        unsafe {
            let key_ptr = key_at(self.inner, pos, &raw mut key_len);
            if key_ptr.is_null() {
                return None;
            }
            let value_ptr = value_at(self.inner, pos, &raw mut value_len);
            Some((
                bytes_from_raw(key_ptr, key_len),
                bytes_from_raw(value_ptr, value_len),
            ))
        }
    }
}

/// Kind of internal entry passed to [`TablePropertiesCollector::add_user_key`].
///
/// Maps onto `rocksdb::EntryType` in `rocksdb/types.h`.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
#[repr(u32)]
pub enum TablePropertiesEntryType {
    Put = 0,
    Delete = 1,
    SingleDelete = 2,
    Merge = 3,
    RangeDeletion = 4,
    BlobIndex = 5,
    DeleteWithTimestamp = 6,
    WideColumnEntity = 7,
    TimedPut = 8,
    Other = 9,
}

impl TablePropertiesEntryType {
    fn from_raw(raw: u32) -> Self {
        match raw {
            0 => Self::Put,
            1 => Self::Delete,
            2 => Self::SingleDelete,
            3 => Self::Merge,
            4 => Self::RangeDeletion,
            5 => Self::BlobIndex,
            6 => Self::DeleteWithTimestamp,
            7 => Self::WideColumnEntity,
            8 => Self::TimedPut,
            _ => Self::Other,
        }
    }
}

/// Context handed to [`TablePropertiesCollectorFactory::create`] when RocksDB
/// starts building an SST file.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct TablePropertiesCollectorContext {
    column_family_id: u32,
    level_at_creation: i32,
    num_levels: i32,
}

impl TablePropertiesCollectorContext {
    /// Sentinel value returned by [`Self::column_family_id`] when the column
    /// family is unknown (matches `TablePropertiesCollectorFactory::Context::kUnknownColumnFamily`).
    pub const UNKNOWN_COLUMN_FAMILY: u32 = i32::MAX as u32;

    /// ID of the column family the SST file is being created for, or
    /// [`Self::UNKNOWN_COLUMN_FAMILY`] when unknown.
    pub fn column_family_id(&self) -> u32 {
        self.column_family_id
    }

    /// LSM level at which the SST file is being created, or `None` when unknown.
    pub fn level_at_creation(&self) -> Option<i32> {
        (self.level_at_creation >= 0).then_some(self.level_at_creation)
    }

    /// Total number of LSM levels configured for the column family, or `None`
    /// when unknown.
    pub fn num_levels(&self) -> Option<i32> {
        (self.num_levels >= 0).then_some(self.num_levels)
    }

    fn from_raw(raw: &ffi::rust_rocksdb_table_properties_collector_context_t) -> Self {
        Self {
            column_family_id: raw.column_family_id,
            level_at_creation: raw.level_at_creation,
            num_levels: raw.num_levels,
        }
    }
}

/// Collects user-defined properties while RocksDB builds a single SST file.
///
/// RocksDB creates one collector per table via
/// [`TablePropertiesCollectorFactory::create`] and invokes its methods
/// sequentially, so implementations do not need to be `Sync`. They must be
/// `Send` because an SST builder (such as [`SstFileWriter`](crate::SstFileWriter))
/// can move between threads.
///
/// Panics inside any callback abort the process rather than unwinding across
/// FFI into C++.
pub trait TablePropertiesCollector: Send {
    /// Called for each user key/value entry inserted into the table.
    ///
    /// Returning `Err` reports a non-OK `Status` back to RocksDB (which logs
    /// the error and continues building the table, per RocksDB's
    /// `TablePropertiesCollector` contract).
    fn add_user_key(
        &mut self,
        key: &[u8],
        value: &[u8],
        entry_type: TablePropertiesEntryType,
        seq: u64,
        file_size: u64,
    ) -> Result<(), String>;

    /// Called once after all entries have been added so the collector can emit
    /// its final user-collected properties.
    ///
    /// Properties inserted into `properties` are stored in the SST's property
    /// block and can later be read via
    /// [`TableProperties::user_collected_properties`]. Returning `Err` tells
    /// RocksDB not to write this collector's properties to the table.
    fn finish(&mut self, properties: &mut BTreeMap<Vec<u8>, Vec<u8>>) -> Result<(), String>;

    /// Returns human-readable properties for logging.
    ///
    /// RocksDB only calls this after [`Self::finish`] succeeds. Defaults to an
    /// empty map.
    fn readable_properties(&self) -> BTreeMap<Vec<u8>, Vec<u8>> {
        BTreeMap::new()
    }

    /// Returns whether RocksDB should mark the resulting SST file for further
    /// compaction.
    ///
    /// Defaults to `false`.
    fn need_compact(&self) -> bool {
        false
    }

    /// Returns a name identifying this collector.
    fn name(&self) -> &CStr;
}

/// Factory that creates [`TablePropertiesCollector`] instances for new SST
/// files.
///
/// Register a factory with
/// [`Options::add_table_properties_collector_factory`](crate::Options::add_table_properties_collector_factory).
/// RocksDB may invoke [`Self::create`] concurrently from multiple flush and
/// compaction threads, so implementations must be `Send + Sync`.
///
/// Panics inside any callback abort the process rather than unwinding across
/// FFI into C++.
///
/// A factory must be `Send`:
///
/// ```compile_fail,E0277
/// use std::collections::BTreeMap;
/// use std::ffi::CStr;
/// use std::sync::MutexGuard;
/// use rust_rocksdb::table_properties::{
///     TablePropertiesCollector, TablePropertiesCollectorContext,
///     TablePropertiesCollectorFactory, TablePropertiesEntryType,
/// };
///
/// struct DummyCollector;
/// impl TablePropertiesCollector for DummyCollector {
///     fn add_user_key(
///         &mut self,
///         _key: &[u8],
///         _value: &[u8],
///         _entry_type: TablePropertiesEntryType,
///         _seq: u64,
///         _file_size: u64,
///     ) -> Result<(), String> {
///         Ok(())
///     }
///     fn finish(&mut self, _props: &mut BTreeMap<Vec<u8>, Vec<u8>>) -> Result<(), String> {
///         Ok(())
///     }
///     fn name(&self) -> &CStr {
///         c"DummyCollector"
///     }
/// }
///
/// struct Factory(MutexGuard<'static, ()>);
/// impl TablePropertiesCollectorFactory for Factory {
///     type Collector = DummyCollector;
///     fn create(&self, _ctx: TablePropertiesCollectorContext) -> Option<Self::Collector> {
///         Some(DummyCollector)
///     }
///     fn name(&self) -> &CStr {
///         c"Factory"
///     }
/// }
/// ```
///
/// And `Sync`:
///
/// ```compile_fail,E0277
/// use std::cell::Cell;
/// use std::collections::BTreeMap;
/// use std::ffi::CStr;
/// use rust_rocksdb::table_properties::{
///     TablePropertiesCollector, TablePropertiesCollectorContext,
///     TablePropertiesCollectorFactory, TablePropertiesEntryType,
/// };
///
/// struct DummyCollector;
/// impl TablePropertiesCollector for DummyCollector {
///     fn add_user_key(
///         &mut self,
///         _key: &[u8],
///         _value: &[u8],
///         _entry_type: TablePropertiesEntryType,
///         _seq: u64,
///         _file_size: u64,
///     ) -> Result<(), String> {
///         Ok(())
///     }
///     fn finish(&mut self, _props: &mut BTreeMap<Vec<u8>, Vec<u8>>) -> Result<(), String> {
///         Ok(())
///     }
///     fn name(&self) -> &CStr {
///         c"DummyCollector"
///     }
/// }
///
/// struct Factory(Cell<u32>);
/// impl TablePropertiesCollectorFactory for Factory {
///     type Collector = DummyCollector;
///     fn create(&self, _ctx: TablePropertiesCollectorContext) -> Option<Self::Collector> {
///         Some(DummyCollector)
///     }
///     fn name(&self) -> &CStr {
///         c"Factory"
///     }
/// }
/// ```
pub trait TablePropertiesCollectorFactory: Send + Sync {
    type Collector: TablePropertiesCollector;

    /// Creates a collector for an SST file being built, or returns `None` to
    /// decline collecting properties for that file.
    ///
    /// RocksDB may call this concurrently from multiple threads.
    fn create(&self, context: TablePropertiesCollectorContext) -> Option<Self::Collector>;

    /// Returns a name identifying this factory.
    fn name(&self) -> &CStr;
}

unsafe extern "C" fn factory_destructor_callback<F: TablePropertiesCollectorFactory>(
    raw_self: *mut c_void,
) {
    if catch_unwind(AssertUnwindSafe(|| unsafe {
        drop(Box::from_raw(raw_self.cast::<F>()));
    }))
    .is_err()
    {
        process::abort();
    }
}

unsafe extern "C" fn factory_create_collector_callback<F: TablePropertiesCollectorFactory>(
    raw_self: *mut c_void,
    raw_context: *const ffi::rust_rocksdb_table_properties_collector_context_t,
) -> *mut c_void {
    let factory = unsafe { &*raw_self.cast_const().cast::<F>() };
    let context = if raw_context.is_null() {
        TablePropertiesCollectorContext {
            column_family_id: TablePropertiesCollectorContext::UNKNOWN_COLUMN_FAMILY,
            level_at_creation: -1,
            num_levels: -1,
        }
    } else {
        TablePropertiesCollectorContext::from_raw(unsafe { &*raw_context })
    };

    match catch_unwind(AssertUnwindSafe(|| factory.create(context))) {
        Ok(Some(collector)) => Box::into_raw(Box::new(collector)).cast::<c_void>(),
        Ok(None) => ptr::null_mut(),
        Err(_) => process::abort(),
    }
}

unsafe extern "C" fn factory_name_callback<F: TablePropertiesCollectorFactory>(
    raw_self: *mut c_void,
) -> *const c_char {
    let factory = unsafe { &*raw_self.cast_const().cast::<F>() };
    match catch_unwind(AssertUnwindSafe(|| factory.name().as_ptr())) {
        Ok(ptr) => ptr,
        Err(_) => process::abort(),
    }
}

unsafe extern "C" fn collector_destructor_callback<C: TablePropertiesCollector>(
    raw_self: *mut c_void,
) {
    if catch_unwind(AssertUnwindSafe(|| unsafe {
        drop(Box::from_raw(raw_self.cast::<C>()));
    }))
    .is_err()
    {
        process::abort();
    }
}

unsafe extern "C" fn collector_add_user_key_callback<C: TablePropertiesCollector>(
    raw_self: *mut c_void,
    key: *const c_char,
    key_len: usize,
    value: *const c_char,
    value_len: usize,
    entry_type: u32,
    seq: u64,
    file_size: u64,
    status: *mut ffi::rust_rocksdb_status_t,
) {
    let collector = unsafe { &mut *raw_self.cast::<C>() };
    let key = unsafe { bytes_from_raw(key, key_len) };
    let value = unsafe { bytes_from_raw(value, value_len) };
    let entry_type = TablePropertiesEntryType::from_raw(entry_type);

    match catch_unwind(AssertUnwindSafe(|| {
        collector.add_user_key(key, value, entry_type, seq, file_size)
    })) {
        Ok(Ok(())) => {}
        Ok(Err(msg)) => unsafe {
            ffi::rust_rocksdb_status_set_aborted(status, msg.as_ptr().cast::<c_char>(), msg.len());
        },
        Err(_) => process::abort(),
    }
}

unsafe extern "C" fn collector_finish_callback<C: TablePropertiesCollector>(
    raw_self: *mut c_void,
    sink: *mut ffi::rust_rocksdb_table_properties_sink_t,
    status: *mut ffi::rust_rocksdb_status_t,
) {
    let collector = unsafe { &mut *raw_self.cast::<C>() };
    let mut properties = BTreeMap::new();

    match catch_unwind(AssertUnwindSafe(|| collector.finish(&mut properties))) {
        Ok(Ok(())) => {
            for (k, v) in properties {
                unsafe {
                    ffi::rust_rocksdb_table_properties_sink_add(
                        sink,
                        k.as_ptr().cast::<c_char>(),
                        k.len(),
                        v.as_ptr().cast::<c_char>(),
                        v.len(),
                    );
                }
            }
        }
        Ok(Err(msg)) => unsafe {
            ffi::rust_rocksdb_status_set_aborted(status, msg.as_ptr().cast::<c_char>(), msg.len());
        },
        Err(_) => process::abort(),
    }
}

unsafe extern "C" fn collector_readable_properties_callback<C: TablePropertiesCollector>(
    raw_self: *mut c_void,
    sink: *mut ffi::rust_rocksdb_table_properties_sink_t,
) {
    let collector = unsafe { &*raw_self.cast_const().cast::<C>() };

    match catch_unwind(AssertUnwindSafe(|| collector.readable_properties())) {
        Ok(properties) => {
            for (k, v) in properties {
                unsafe {
                    ffi::rust_rocksdb_table_properties_sink_add(
                        sink,
                        k.as_ptr().cast::<c_char>(),
                        k.len(),
                        v.as_ptr().cast::<c_char>(),
                        v.len(),
                    );
                }
            }
        }
        Err(_) => process::abort(),
    }
}

unsafe extern "C" fn collector_need_compact_callback<C: TablePropertiesCollector>(
    raw_self: *mut c_void,
) -> c_uchar {
    let collector = unsafe { &*raw_self.cast_const().cast::<C>() };
    match catch_unwind(AssertUnwindSafe(|| collector.need_compact())) {
        Ok(need) => c_uchar::from(need),
        Err(_) => process::abort(),
    }
}

unsafe extern "C" fn collector_name_callback<C: TablePropertiesCollector>(
    raw_self: *mut c_void,
) -> *const c_char {
    let collector = unsafe { &*raw_self.cast_const().cast::<C>() };
    match catch_unwind(AssertUnwindSafe(|| collector.name().as_ptr())) {
        Ok(ptr) => ptr,
        Err(_) => process::abort(),
    }
}

pub(crate) fn create_collector_factory<F>(
    factory: F,
) -> NonNull<ffi::rust_rocksdb_table_properties_collector_factory_t>
where
    F: TablePropertiesCollectorFactory + 'static,
{
    let raw_state = Box::into_raw(Box::new(factory)).cast::<c_void>();
    let raw_factory = unsafe {
        ffi::rust_rocksdb_table_properties_collector_factory_create(
            raw_state,
            Some(factory_destructor_callback::<F>),
            Some(factory_create_collector_callback::<F>),
            Some(factory_name_callback::<F>),
            Some(collector_destructor_callback::<F::Collector>),
            Some(collector_add_user_key_callback::<F::Collector>),
            Some(collector_finish_callback::<F::Collector>),
            Some(collector_readable_properties_callback::<F::Collector>),
            Some(collector_need_compact_callback::<F::Collector>),
            Some(collector_name_callback::<F::Collector>),
        )
    };
    if let Some(factory_ptr) = NonNull::new(raw_factory) {
        factory_ptr
    } else {
        // The C wrapper guarantees `destructor` is not called when allocation fails.
        unsafe {
            drop(Box::from_raw(raw_state.cast::<F>()));
        }
        panic!("failed to allocate RocksDB TablePropertiesCollectorFactory");
    }
}

/// Owned collection of SST table properties returned by
/// [`DBCommon::get_properties_of_all_tables`](crate::DBCommon::get_properties_of_all_tables)
/// and related methods.
///
/// Each entry pairs an SST file path (as raw bytes, matching RocksDB's
/// `TablePropertiesCollection` keys) with its [`TableProperties`], borrowed
/// from this collection. Entries are yielded in unspecified order.
pub struct TablePropertiesCollection {
    inner: NonNull<ffi::rust_rocksdb_table_properties_collection_t>,
}

impl TablePropertiesCollection {
    pub(crate) unsafe fn from_raw(
        inner: NonNull<ffi::rust_rocksdb_table_properties_collection_t>,
    ) -> Self {
        Self { inner }
    }

    /// Number of SST tables in this collection.
    pub fn len(&self) -> usize {
        unsafe { ffi::rust_rocksdb_table_properties_collection_len(self.inner.as_ptr()) }
    }

    /// Returns `true` if this collection contains no tables.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the file name and [`TableProperties`] at `index`, or `None` if
    /// `index >= self.len()`.
    pub fn get(&self, index: usize) -> Option<(&[u8], TableProperties<'_>)> {
        let mut name_len: usize = 0;
        unsafe {
            let name_ptr = ffi::rust_rocksdb_table_properties_collection_name_at(
                self.inner.as_ptr(),
                index,
                &raw mut name_len,
            );
            if name_ptr.is_null() {
                return None;
            }
            let props_ptr = ffi::rust_rocksdb_table_properties_collection_properties_at(
                self.inner.as_ptr(),
                index,
            );
            if props_ptr.is_null() {
                return None;
            }
            Some((
                bytes_from_raw(name_ptr, name_len),
                TableProperties::from_ptr(props_ptr),
            ))
        }
    }

    /// Iterates over `(file_name, TableProperties)` pairs in this collection.
    pub fn iter(&self) -> TablePropertiesCollectionIter<'_> {
        TablePropertiesCollectionIter {
            collection: self,
            range: 0..self.len(),
        }
    }
}

impl Drop for TablePropertiesCollection {
    fn drop(&mut self) {
        unsafe {
            ffi::rust_rocksdb_table_properties_collection_destroy(self.inner.as_ptr());
        }
    }
}

// `rust_rocksdb_table_properties_collection_t` holds a read-only
// `std::vector<std::pair<std::string, std::shared_ptr<const TableProperties>>>`.
// Reading entries is purely `const` and dropping the `shared_ptr`s uses atomic
// refcounts with no thread affinity.
unsafe impl Send for TablePropertiesCollection {}
unsafe impl Sync for TablePropertiesCollection {}

/// Iterator over the `(file_name, TableProperties)` entries of a
/// [`TablePropertiesCollection`].
pub struct TablePropertiesCollectionIter<'a> {
    collection: &'a TablePropertiesCollection,
    range: Range<usize>,
}

impl<'a> Iterator for TablePropertiesCollectionIter<'a> {
    type Item = (&'a [u8], TableProperties<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        let index = self.range.next()?;
        let item = self.collection.get(index);
        if item.is_none() {
            self.range = 0..0;
        }
        item
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.range.size_hint()
    }

    fn nth(&mut self, n: usize) -> Option<Self::Item> {
        let index = self.range.nth(n)?;
        let item = self.collection.get(index);
        if item.is_none() {
            self.range = 0..0;
        }
        item
    }
}

impl DoubleEndedIterator for TablePropertiesCollectionIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        let index = self.range.next_back()?;
        let item = self.collection.get(index);
        if item.is_none() {
            self.range = 0..0;
        }
        item
    }
}

impl ExactSizeIterator for TablePropertiesCollectionIter<'_> {}

impl FusedIterator for TablePropertiesCollectionIter<'_> {}

impl<'a> IntoIterator for &'a TablePropertiesCollection {
    type Item = (&'a [u8], TableProperties<'a>);
    type IntoIter = TablePropertiesCollectionIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
