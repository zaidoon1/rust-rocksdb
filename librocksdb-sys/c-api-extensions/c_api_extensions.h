/*
 * Local additions to the RocksDB C API.
 *
 * RocksDB's upstream C wrapper (`include/rocksdb/c.h`, `db/c.cc`) is
 * maintained reactively: new C++ options land in the C++ headers first, and
 * a matching C wrapper is added only when someone requests it. This crate
 * exposes the C++ feature surface through that C API, so any feature without
 * a C wrapper is unreachable from Rust.
 *
 * This header declares C wrappers for C++ options that don't have one yet
 * upstream. The matching definitions live in `c_api_extensions.cc`. Both
 * are compiled and linked alongside the vendored RocksDB sources (or
 * alongside a system-installed librocksdb, on the System backend); the
 * submodule is NEVER modified. Bindgen reads this header as its primary
 * input, so the new symbols flow into `rust-librocksdb-sys`'s generated
 * bindings.rs without any special-casing.
 *
 * Each declaration here mirrors an upstream PR against
 * facebook/rocksdb (see this file's comments and the project CHANGELOG).
 * When upstream lands the matching PR and we bump the submodule to a
 * release containing it, the local entry here can be deleted and the
 * binding falls through to the upstream symbol automatically.
 */

#ifndef RUST_LIBROCKSDB_SYS_C_API_EXTENSIONS_H_
#define RUST_LIBROCKSDB_SYS_C_API_EXTENSIONS_H_

/* Pull in every C-API type the extension functions reference. By including
 * c.h here (instead of forward-declaring), this header is a clean superset
 * of c.h: bindgen scanning this file generates declarations for everything
 * in the upstream C API plus our local additions, with no risk of missed
 * types. */
#include "rocksdb/c.h"

#ifdef __cplusplus
extern "C" {
#endif

/* Options::open_files_async compatibility wrapper. */
extern ROCKSDB_LIBRARY_API unsigned char
rust_rocksdb_options_open_files_async_supported(void);
extern ROCKSDB_LIBRARY_API unsigned char
rust_rocksdb_options_set_open_files_async(rocksdb_options_t*, unsigned char);
extern ROCKSDB_LIBRARY_API unsigned char
rust_rocksdb_options_get_open_files_async(rocksdb_options_t*);

/* -------------------------------------------------------------------------
 * DB recovery
 *
 * Upstream PR: https://github.com/facebook/rocksdb/pull/15272
 * ------------------------------------------------------------------------- */

extern ROCKSDB_LIBRARY_API void rust_rocksdb_resume(rocksdb_t*, char**);

/* -------------------------------------------------------------------------
 * Batched pinned MultiGet
 *
 * Every function here reads all `num_keys` keys with one MultiGet and catches
 * C++ exceptions into `*errptr`. Vendored builds own every value through the
 * call, so an exception leaks nothing; system builds call upstream's
 * `*_batched_multi_get_cf_slice`, which can leak if MultiGet throws. A null
 * `column_family` selects the default column family.
 *
 * The TransactionDB functions need RocksDB 11.14 in system builds. Against
 * older headers they compile and set `*errptr`.
 * ------------------------------------------------------------------------- */

/* One owner for all of a read's values, so Rust can borrow every result
   without a wrapper allocation per key. */
typedef struct rust_rocksdb_pinnable_batch_t rust_rocksdb_pinnable_batch_t;

enum {
  rust_rocksdb_pinnable_batch_not_found = 0,
  rust_rocksdb_pinnable_batch_found = 1,
  rust_rocksdb_pinnable_batch_error = 2,
  /* index outside the batch, or a batch whose internal state does not agree
     with itself. No out-params are written. */
  rust_rocksdb_pinnable_batch_out_of_range = 3,
};

extern ROCKSDB_LIBRARY_API rust_rocksdb_pinnable_batch_t*
rust_rocksdb_batched_multi_get_pinned(
    rocksdb_t* db, const rocksdb_readoptions_t* options,
    rocksdb_column_family_handle_t* column_family, size_t num_keys,
    const rocksdb_slice_t* keys, unsigned char sorted_input, char** errptr);
extern ROCKSDB_LIBRARY_API rust_rocksdb_pinnable_batch_t*
rust_rocksdb_transactiondb_batched_multi_get_pinned(
    rocksdb_transactiondb_t* txn_db, const rocksdb_readoptions_t* options,
    rocksdb_column_family_handle_t* column_family, size_t num_keys,
    const rocksdb_slice_t* keys, unsigned char sorted_input, char** errptr);
extern ROCKSDB_LIBRARY_API size_t rust_rocksdb_pinnable_batch_len(
    const rust_rocksdb_pinnable_batch_t* batch);
/* `value` and `error` are borrowed from `batch` and dangle once it is
   destroyed. Do not free them. */
extern ROCKSDB_LIBRARY_API unsigned char rust_rocksdb_pinnable_batch_get(
    const rust_rocksdb_pinnable_batch_t* batch, size_t index,
    const char** value, size_t* value_len, const char** error,
    size_t* error_len);
extern ROCKSDB_LIBRARY_API void rust_rocksdb_pinnable_batch_destroy(
    rust_rocksdb_pinnable_batch_t* batch);

/* One found value with its own owner. */
typedef struct rust_rocksdb_pinned_value_t rust_rocksdb_pinned_value_t;

/* One key's result. A found key has `value` (owned; release it with
   `rust_rocksdb_pinned_value_destroy`) and its bytes in `data`/`size`, which
   stay valid until `value` is released. A failed key has `error`, a
   NUL-terminated message owned by the caller and released with
   `rocksdb_free`. A key that is not found has neither. */
typedef struct rust_rocksdb_pinned_result_t {
  rust_rocksdb_pinned_value_t* value;
  const char* data;
  size_t size;
  char* error;
} rust_rocksdb_pinned_result_t;

/* Overwrites every one of `results[0..num_keys)`, whatever it held. Returns 1
   once every result is filled in. Returns 0 if the read failed as a whole:
   every result is then empty, and `*errptr` holds the reason unless memory
   ran out before it could be saved. */
extern ROCKSDB_LIBRARY_API unsigned char
rust_rocksdb_batched_multi_get_pinned_values(
    rocksdb_t* db, const rocksdb_readoptions_t* options,
    rocksdb_column_family_handle_t* column_family, size_t num_keys,
    const rocksdb_slice_t* keys, unsigned char sorted_input,
    rust_rocksdb_pinned_result_t* results, char** errptr);
extern ROCKSDB_LIBRARY_API unsigned char
rust_rocksdb_transactiondb_batched_multi_get_pinned_values(
    rocksdb_transactiondb_t* txn_db, const rocksdb_readoptions_t* options,
    rocksdb_column_family_handle_t* column_family, size_t num_keys,
    const rocksdb_slice_t* keys, unsigned char sorted_input,
    rust_rocksdb_pinned_result_t* results, char** errptr);
extern ROCKSDB_LIBRARY_API void rust_rocksdb_pinned_value_destroy(
    rust_rocksdb_pinned_value_t* value);

/* Superseded by `rust_rocksdb_batched_multi_get_pinned_values` and kept for
   callers of earlier releases. `column_family` must not be null. The caller
   owns and must release: each non-null `values[i]` with
   `rocksdb_pinnableslice_destroy`, each non-null per-key `errors[i]` with
   `rocksdb_free`, and `*errptr` with `rocksdb_free`. */
extern ROCKSDB_LIBRARY_API void rust_rocksdb_batched_multi_get_cf_slice_safe(
    rocksdb_t* db, const rocksdb_readoptions_t* options,
    rocksdb_column_family_handle_t* column_family, size_t num_keys,
    const rocksdb_slice_t* keys, rocksdb_pinnableslice_t** values,
    char** errors, unsigned char sorted_input, char** errptr);
/* On success the caller owns every `iterators[i]` and must release it with
   `rocksdb_iter_destroy`. On failure no iterator is returned and `*errptr` is
   set. `options` must outlive the returned iterators: RocksDB keeps raw
   pointers to its iterate bounds and timestamps. */
extern ROCKSDB_LIBRARY_API void rust_rocksdb_create_iterators_safe(
    rocksdb_t* db, rocksdb_readoptions_t* options,
    rocksdb_column_family_handle_t** column_families,
    rocksdb_iterator_t** iterators, size_t size, char** errptr);

/* -------------------------------------------------------------------------
 * Slice-based vectored WriteBatch operations
 *
 * The upstream putv/mergev/deletev wrappers rebuild Slice arrays from
 * separate pointer and length arrays. These variants accept ABI-compatible
 * rocksdb_slice_t arrays directly.
 * ------------------------------------------------------------------------- */
extern ROCKSDB_LIBRARY_API void rust_rocksdb_writebatch_put_slices(
    rocksdb_writebatch_t*, int, const rocksdb_slice_t*, int,
    const rocksdb_slice_t*, char**);
extern ROCKSDB_LIBRARY_API void rust_rocksdb_writebatch_put_slices_cf(
    rocksdb_writebatch_t*, rocksdb_column_family_handle_t*, int,
    const rocksdb_slice_t*, int, const rocksdb_slice_t*, char**);
extern ROCKSDB_LIBRARY_API void rust_rocksdb_writebatch_merge_slices(
    rocksdb_writebatch_t*, int, const rocksdb_slice_t*, int,
    const rocksdb_slice_t*, char**);
extern ROCKSDB_LIBRARY_API void rust_rocksdb_writebatch_merge_slices_cf(
    rocksdb_writebatch_t*, rocksdb_column_family_handle_t*, int,
    const rocksdb_slice_t*, int, const rocksdb_slice_t*, char**);
extern ROCKSDB_LIBRARY_API void rust_rocksdb_writebatch_delete_slices(
    rocksdb_writebatch_t*, int, const rocksdb_slice_t*, char**);
extern ROCKSDB_LIBRARY_API void rust_rocksdb_writebatch_delete_slices_cf(
    rocksdb_writebatch_t*, rocksdb_column_family_handle_t*, int,
    const rocksdb_slice_t*, char**);
extern ROCKSDB_LIBRARY_API void rust_rocksdb_writebatch_delete_range_slices(
    rocksdb_writebatch_t*, int, const rocksdb_slice_t*, int,
    const rocksdb_slice_t*, char**);
extern ROCKSDB_LIBRARY_API void rust_rocksdb_writebatch_delete_range_slices_cf(
    rocksdb_writebatch_t*, rocksdb_column_family_handle_t*, int,
    const rocksdb_slice_t*, int, const rocksdb_slice_t*, char**);

/* -------------------------------------------------------------------------
 * EventListener background error status severity and recovery callbacks
 *
 * RocksDB's C++ EventListener exposes Status::Severity on background errors
 * and has callbacks for the automatic error recovery lifecycle. The upstream
 * C listener wrapper available to this crate only forwards OnBackgroundError,
 * so the Rust listener uses this local additive wrapper instead of changing
 * the upstream rocksdb_eventlistener_create ABI.
 * ------------------------------------------------------------------------- */
typedef struct rust_rocksdb_status_t rust_rocksdb_status_t;
typedef struct rust_rocksdb_eventlistener_t rust_rocksdb_eventlistener_t;
typedef struct rust_rocksdb_background_error_recovery_info_t
    rust_rocksdb_background_error_recovery_info_t;

extern ROCKSDB_LIBRARY_API void rust_rocksdb_status_get_error(
    rust_rocksdb_status_t*, char**);
extern ROCKSDB_LIBRARY_API unsigned char rust_rocksdb_status_get_severity(
    rust_rocksdb_status_t*);
extern ROCKSDB_LIBRARY_API void rust_rocksdb_status_reset(
    rust_rocksdb_status_t*);
extern ROCKSDB_LIBRARY_API void rust_rocksdb_status_set_aborted(
    rust_rocksdb_status_t* status, const char* msg, size_t msg_len);
extern ROCKSDB_LIBRARY_API void rust_rocksdb_background_error_recovery_info_old_bg_error(
    const rust_rocksdb_background_error_recovery_info_t*, char**);
extern ROCKSDB_LIBRARY_API unsigned char
rust_rocksdb_background_error_recovery_info_old_bg_error_severity(
    const rust_rocksdb_background_error_recovery_info_t*);
extern ROCKSDB_LIBRARY_API void rust_rocksdb_background_error_recovery_info_new_bg_error(
    const rust_rocksdb_background_error_recovery_info_t*, char**);
extern ROCKSDB_LIBRARY_API unsigned char
rust_rocksdb_background_error_recovery_info_new_bg_error_severity(
    const rust_rocksdb_background_error_recovery_info_t*);

typedef void (*rust_rocksdb_on_flush_begin_cb)(
    void*, const rocksdb_flushjobinfo_t*);
typedef void (*rust_rocksdb_on_flush_completed_cb)(
    void*, const rocksdb_flushjobinfo_t*);
typedef void (*rust_rocksdb_on_compaction_begin_cb)(
    void*, const rocksdb_compactionjobinfo_t*);
typedef void (*rust_rocksdb_on_compaction_completed_cb)(
    void*, const rocksdb_compactionjobinfo_t*);
typedef void (*rust_rocksdb_on_subcompaction_begin_cb)(
    void*, const rocksdb_subcompactionjobinfo_t*);
typedef void (*rust_rocksdb_on_subcompaction_completed_cb)(
    void*, const rocksdb_subcompactionjobinfo_t*);
typedef void (*rust_rocksdb_on_external_file_ingested_cb)(
    void*, const rocksdb_externalfileingestioninfo_t*);
typedef void (*rust_rocksdb_on_background_error_cb)(
    void*, uint32_t, rust_rocksdb_status_t*);
typedef void (*rust_rocksdb_on_error_recovery_begin_cb)(
    void*, uint32_t, rust_rocksdb_status_t*, unsigned char*);
typedef void (*rust_rocksdb_on_error_recovery_end_cb)(
    void*, const rust_rocksdb_background_error_recovery_info_t*);
typedef void (*rust_rocksdb_on_stall_conditions_changed_cb)(
    void*, const rocksdb_writestallinfo_t*);
typedef void (*rust_rocksdb_on_memtable_sealed_cb)(
    void*, const rocksdb_memtableinfo_t*);

extern ROCKSDB_LIBRARY_API rust_rocksdb_eventlistener_t*
rust_rocksdb_eventlistener_create(
    void* state, void (*destructor)(void*),
    rust_rocksdb_on_flush_begin_cb on_flush_begin,
    rust_rocksdb_on_flush_completed_cb on_flush_completed,
    rust_rocksdb_on_compaction_begin_cb on_compaction_begin,
    rust_rocksdb_on_compaction_completed_cb on_compaction_completed,
    rust_rocksdb_on_subcompaction_begin_cb on_subcompaction_begin,
    rust_rocksdb_on_subcompaction_completed_cb on_subcompaction_completed,
    rust_rocksdb_on_external_file_ingested_cb on_external_file_ingested,
    rust_rocksdb_on_background_error_cb on_background_error,
    rust_rocksdb_on_error_recovery_begin_cb on_error_recovery_begin,
    rust_rocksdb_on_error_recovery_end_cb on_error_recovery_end,
    rust_rocksdb_on_stall_conditions_changed_cb on_stall_conditions_changed,
    rust_rocksdb_on_memtable_sealed_cb on_memtable_sealed);
extern ROCKSDB_LIBRARY_API void rust_rocksdb_eventlistener_destroy(
    rust_rocksdb_eventlistener_t*);
extern ROCKSDB_LIBRARY_API void rust_rocksdb_options_add_eventlistener(
    rocksdb_options_t*, rust_rocksdb_eventlistener_t*);

/* -------------------------------------------------------------------------
 * Null-safe Snapshot::GetSequenceNumber
 *
 * `rocksdb_transaction_get_snapshot` always mallocs a `rocksdb_snapshot_t`
 * wrapper, but its `rep` is `Transaction::GetSnapshot()`, which is nullptr
 * unless the transaction was started with `set_snapshot(true)`. Upstream's
 * `rocksdb_snapshot_get_sequence_number` dereferences `rep`
 * unconditionally, so calling it on such a snapshot is a null dereference
 * reachable from safe Rust. `rep` is not visible from Rust because
 * `rocksdb_snapshot_t` is opaque, hence this accessor.
 *
 * Returns 1 and writes the sequence number through `seqno` when the
 * snapshot is present; returns 0 and leaves `seqno` untouched otherwise.
 * ------------------------------------------------------------------------- */
extern ROCKSDB_LIBRARY_API unsigned char
rust_rocksdb_snapshot_try_get_sequence_number(const rocksdb_snapshot_t*,
                                             uint64_t* seqno);

/* -------------------------------------------------------------------------
 * Iterator::PrepareValue
 *
 * Upstream PR: https://github.com/meta/rocksdb/pull/15872
 *
 * With `rocksdb_readoptions_set_allow_unprepared_value(opts, 1)`, an iterator
 * may defer loading the value (e.g. from a blob file) until it is requested.
 * Call this on a valid iterator before reading its value. Returns 1 if the
 * value is ready (a no-op when already prepared), or 0 on failure, in which
 * case the iterator becomes invalid and the cause is available through
 * `rocksdb_iter_get_error`.
 * ------------------------------------------------------------------------- */
extern ROCKSDB_LIBRARY_API unsigned char rust_rocksdb_iter_prepare_value(
    rocksdb_iterator_t*);

/* -------------------------------------------------------------------------
 * TablePropertiesCollectorFactory and DB table properties queries
 *
 * RocksDB's C API exposes `rocksdb_table_properties_t` getters and
 * `rocksdb_options_add_table_properties_collector_factory`, but provides no
 * constructor for custom `TablePropertiesCollectorFactory` implementations and
 * no C wrappers for `DB::GetPropertiesOfAllTables` or
 * `DB::GetPropertiesOfTablesInRange`.
 * ------------------------------------------------------------------------- */
typedef struct rust_rocksdb_table_properties_collector_factory_t
    rust_rocksdb_table_properties_collector_factory_t;
typedef struct rust_rocksdb_table_properties_sink_t
    rust_rocksdb_table_properties_sink_t;
typedef struct rust_rocksdb_table_properties_collection_t
    rust_rocksdb_table_properties_collection_t;

typedef struct rust_rocksdb_table_properties_collector_context_t {
  uint32_t column_family_id;
  int level_at_creation;
  int num_levels;
} rust_rocksdb_table_properties_collector_context_t;

extern ROCKSDB_LIBRARY_API void rust_rocksdb_table_properties_sink_add(
    rust_rocksdb_table_properties_sink_t* sink, const char* key,
    size_t key_len, const char* value, size_t value_len);

typedef void* (*rust_rocksdb_tpc_factory_create_collector_cb)(
    void* state,
    const rust_rocksdb_table_properties_collector_context_t* context);
typedef const char* (*rust_rocksdb_tpc_factory_name_cb)(void* state);
typedef void (*rust_rocksdb_tpc_add_user_key_cb)(
    void* state, const char* key, size_t key_len, const char* value,
    size_t value_len, uint32_t entry_type, uint64_t seq, uint64_t file_size,
    rust_rocksdb_status_t* status);
typedef void (*rust_rocksdb_tpc_finish_cb)(
    void* state, rust_rocksdb_table_properties_sink_t* sink,
    rust_rocksdb_status_t* status);
typedef void (*rust_rocksdb_tpc_readable_properties_cb)(
    void* state, rust_rocksdb_table_properties_sink_t* sink);
typedef unsigned char (*rust_rocksdb_tpc_need_compact_cb)(void* state);
typedef const char* (*rust_rocksdb_tpc_name_cb)(void* state);

/* Returns NULL on allocation failure without invoking `destructor`. */
extern ROCKSDB_LIBRARY_API rust_rocksdb_table_properties_collector_factory_t*
rust_rocksdb_table_properties_collector_factory_create(
    void* state, void (*destructor)(void*),
    rust_rocksdb_tpc_factory_create_collector_cb create_collector,
    rust_rocksdb_tpc_factory_name_cb name,
    void (*collector_destructor)(void*),
    rust_rocksdb_tpc_add_user_key_cb collector_add_user_key,
    rust_rocksdb_tpc_finish_cb collector_finish,
    rust_rocksdb_tpc_readable_properties_cb collector_readable_properties,
    rust_rocksdb_tpc_need_compact_cb collector_need_compact,
    rust_rocksdb_tpc_name_cb collector_name);

extern ROCKSDB_LIBRARY_API void
rust_rocksdb_table_properties_collector_factory_destroy(
    rust_rocksdb_table_properties_collector_factory_t* factory);

/* Appends a shared reference to `factory` into `opt`. The caller still owns
   `factory` and must release it with
   `rust_rocksdb_table_properties_collector_factory_destroy`. */
extern ROCKSDB_LIBRARY_API void
rust_rocksdb_options_add_table_properties_collector_factory(
    rocksdb_options_t* opt,
    rust_rocksdb_table_properties_collector_factory_t* factory);

/* A null `column_family` selects the default column family. */
extern ROCKSDB_LIBRARY_API rust_rocksdb_table_properties_collection_t*
rust_rocksdb_get_properties_of_all_tables(
    rocksdb_t* db, rocksdb_column_family_handle_t* column_family,
    char** errptr);

/* A null `column_family` selects the default column family. */
extern ROCKSDB_LIBRARY_API rust_rocksdb_table_properties_collection_t*
rust_rocksdb_get_properties_of_tables_in_range(
    rocksdb_t* db, rocksdb_column_family_handle_t* column_family,
    size_t num_ranges, const char* const* start_keys,
    const size_t* start_key_lens, const char* const* limit_keys,
    const size_t* limit_key_lens, char** errptr);

extern ROCKSDB_LIBRARY_API size_t
rust_rocksdb_table_properties_collection_len(
    const rust_rocksdb_table_properties_collection_t* collection);

/* Returned pointer borrows from `collection` and stays valid until
   `rust_rocksdb_table_properties_collection_destroy`. */
extern ROCKSDB_LIBRARY_API const char*
rust_rocksdb_table_properties_collection_name_at(
    const rust_rocksdb_table_properties_collection_t* collection, size_t index,
    size_t* name_len);

/* Returned pointer borrows from `collection` and stays valid until
   `rust_rocksdb_table_properties_collection_destroy`. */
extern ROCKSDB_LIBRARY_API const rocksdb_table_properties_t*
rust_rocksdb_table_properties_collection_properties_at(
    const rust_rocksdb_table_properties_collection_t* collection, size_t index);

extern ROCKSDB_LIBRARY_API void
rust_rocksdb_table_properties_collection_destroy(
    rust_rocksdb_table_properties_collection_t* collection);

#ifdef __cplusplus
}
#endif

#endif /* RUST_LIBROCKSDB_SYS_C_API_EXTENSIONS_H_ */
