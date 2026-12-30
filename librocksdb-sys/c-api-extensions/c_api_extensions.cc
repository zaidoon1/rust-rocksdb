// Local additions to the RocksDB C API. See c_api_extensions.h for the
// rationale and the list of extensions; this file just defines the
// declarations from that header.
//
// Each extension is the smallest practical delta over the existing C API:
// either an option setter/getter pair or a thin wrapper over an upstream C++
// callback surface that has not reached rocksdb/c.h yet.

// The entry points catch what RocksDB throws and report it as an error,
// and the guards that free C API objects rely on destructors running while an
// exception unwinds. Without an /EH option MSVC still compiles try and catch,
// but runs none of those destructors (warning C4530).
#if defined(_MSC_VER) && !defined(_CPPUNWIND)
#error "c_api_extensions.cc needs C++ exception unwinding: compile it with /EHs"
#endif

#include "c_api_extensions.h"

#include <cassert>
#include <cstdlib>
#include <cstring>
#include <limits>
#include <memory>
#include <new>
#include <stdexcept>
#include <string>
#include <unordered_map>
#include <utility>
#include <vector>

#include "rocksdb/db.h"
#include "rocksdb/iterator.h"
#include "rocksdb/listener.h"
#include "rocksdb/options.h"
#include "rocksdb/slice.h"
#include "rocksdb/table_properties.h"
#include "rocksdb/version.h"
#include "rocksdb/write_batch.h"
#ifndef RUST_ROCKSDB_SYSTEM_BACKEND
#include "rocksdb/utilities/transaction_db.h"
#endif

using ROCKSDB_NAMESPACE::BackgroundErrorRecoveryInfo;
using ROCKSDB_NAMESPACE::CompactionJobInfo;
using ROCKSDB_NAMESPACE::ColumnFamilyHandle;
using ROCKSDB_NAMESPACE::DB;
using ROCKSDB_NAMESPACE::EventListener;
using ROCKSDB_NAMESPACE::ExternalFileIngestionInfo;
using ROCKSDB_NAMESPACE::FlushJobInfo;
using ROCKSDB_NAMESPACE::Iterator;
using ROCKSDB_NAMESPACE::Options;
using ROCKSDB_NAMESPACE::PinnableSlice;
using ROCKSDB_NAMESPACE::ReadOptions;
using ROCKSDB_NAMESPACE::Slice;
using ROCKSDB_NAMESPACE::Snapshot;
using ROCKSDB_NAMESPACE::SliceParts;
using ROCKSDB_NAMESPACE::Status;
using ROCKSDB_NAMESPACE::SubcompactionJobInfo;
using ROCKSDB_NAMESPACE::TableProperties;
using ROCKSDB_NAMESPACE::TablePropertiesCollector;
using ROCKSDB_NAMESPACE::TablePropertiesCollectorFactory;
#ifndef RUST_ROCKSDB_SYSTEM_BACKEND
using ROCKSDB_NAMESPACE::TransactionDB;
#endif
using ROCKSDB_NAMESPACE::UserCollectedProperties;
using ROCKSDB_NAMESPACE::WriteStallInfo;
using ROCKSDB_NAMESPACE::WriteBatch;
using ROCKSDB_NAMESPACE::MemTableInfo;

struct rust_rocksdb_status_t {
  Status* rep;
};

struct rust_rocksdb_background_error_recovery_info_t {
  const BackgroundErrorRecoveryInfo* rep;
};

// Copy a message into a `malloc` block, which is what the Rust side releases
// it with (`rocksdb_free` is plain `free`).
//
// Falls back to a short fixed string if the copy does not fit. Rust reads a
// null `errptr` as success, so losing the allocation must not be allowed to
// turn a failed operation into a silent one. A truncated reason is recoverable;
// a missing error is not.
static char* RustDupMessage(const char* message, size_t len) {
  char* copy = static_cast<char*>(std::malloc(len + 1));
  if (copy != nullptr) {
    std::memcpy(copy, message, len);
    copy[len] = '\0';
    return copy;
  }

  static const char kFallback[] = "out of memory while formatting error";
  copy = static_cast<char*>(std::malloc(sizeof(kFallback)));
  if (copy != nullptr) {
    std::memcpy(copy, kFallback, sizeof(kFallback));
  }
  return copy;
}

static bool RustSaveError(char** errptr, const Status& s) {
  assert(errptr != nullptr);
  if (s.ok()) {
    return false;
  }

  const std::string message = s.ToString();
  char* copy = RustDupMessage(message.data(), message.size());

  if (*errptr != nullptr) {
    std::free(*errptr);
  }
  *errptr = copy;
  return true;
}

static void RustSaveMessage(char** errptr, const char* message) {
  assert(errptr != nullptr);
  char* copy =
      message == nullptr ? nullptr : RustDupMessage(message, std::strlen(message));
  if (*errptr != nullptr) {
    std::free(*errptr);
  }
  *errptr = copy;
}

extern "C" void rust_rocksdb_status_get_error(rust_rocksdb_status_t* status,
                                               char** errptr) {
  RustSaveError(errptr, *(status->rep));
}

extern "C" unsigned char rust_rocksdb_status_get_severity(
    rust_rocksdb_status_t* status) {
  return static_cast<unsigned char>(status->rep->severity());
}

extern "C" void rust_rocksdb_status_reset(rust_rocksdb_status_t* status) {
  *(status->rep) = Status::OK();
}

extern "C" void rust_rocksdb_status_set_aborted(rust_rocksdb_status_t* status,
                                                const char* msg,
                                                size_t msg_len) {
  if (status == nullptr || status->rep == nullptr) {
    return;
  }
  try {
    *(status->rep) = Status::Aborted(
        (msg != nullptr && msg_len > 0) ? Slice(msg, msg_len) : Slice());
  } catch (...) {
    *(status->rep) = Status::Aborted("error setting status");
  }
}

extern "C" void rust_rocksdb_background_error_recovery_info_old_bg_error(
    const rust_rocksdb_background_error_recovery_info_t* info, char** errptr) {
  RustSaveError(errptr, info->rep->old_bg_error);
}

extern "C" unsigned char
rust_rocksdb_background_error_recovery_info_old_bg_error_severity(
    const rust_rocksdb_background_error_recovery_info_t* info) {
  return static_cast<unsigned char>(info->rep->old_bg_error.severity());
}

extern "C" void rust_rocksdb_background_error_recovery_info_new_bg_error(
    const rust_rocksdb_background_error_recovery_info_t* info, char** errptr) {
  RustSaveError(errptr, info->rep->new_bg_error);
}

extern "C" unsigned char
rust_rocksdb_background_error_recovery_info_new_bg_error_severity(
    const rust_rocksdb_background_error_recovery_info_t* info) {
  return static_cast<unsigned char>(info->rep->new_bg_error.severity());
}

struct rust_rocksdb_eventlistener_t : public EventListener {
  void* state{};
  void (*destructor)(void*){};
  rust_rocksdb_on_flush_begin_cb on_flush_begin{};
  rust_rocksdb_on_flush_completed_cb on_flush_completed{};
  rust_rocksdb_on_compaction_begin_cb on_compaction_begin{};
  rust_rocksdb_on_compaction_completed_cb on_compaction_completed{};
  rust_rocksdb_on_subcompaction_begin_cb on_subcompaction_begin{};
  rust_rocksdb_on_subcompaction_completed_cb on_subcompaction_completed{};
  rust_rocksdb_on_external_file_ingested_cb on_external_file_ingested{};
  rust_rocksdb_on_background_error_cb on_background_error{};
  rust_rocksdb_on_error_recovery_begin_cb on_error_recovery_begin{};
  rust_rocksdb_on_error_recovery_end_cb on_error_recovery_end{};
  rust_rocksdb_on_stall_conditions_changed_cb on_stall_conditions_changed{};
  rust_rocksdb_on_memtable_sealed_cb on_memtable_sealed{};

  rust_rocksdb_eventlistener_t() = default;

  rust_rocksdb_eventlistener_t(const rust_rocksdb_eventlistener_t&) = delete;
  rust_rocksdb_eventlistener_t& operator=(
      const rust_rocksdb_eventlistener_t&) = delete;
  rust_rocksdb_eventlistener_t(rust_rocksdb_eventlistener_t&&) = delete;
  rust_rocksdb_eventlistener_t& operator=(rust_rocksdb_eventlistener_t&&) =
      delete;

  void OnFlushBegin(DB* /*db*/, const FlushJobInfo& info) override {
    if (on_flush_begin != nullptr) {
      on_flush_begin(state,
                     reinterpret_cast<const rocksdb_flushjobinfo_t*>(&info));
    }
  }

  void OnFlushCompleted(DB* /*db*/, const FlushJobInfo& info) override {
    if (on_flush_completed != nullptr) {
      on_flush_completed(
          state, reinterpret_cast<const rocksdb_flushjobinfo_t*>(&info));
    }
  }

  void OnCompactionBegin(DB* /*db*/, const CompactionJobInfo& info) override {
    if (on_compaction_begin != nullptr) {
      on_compaction_begin(
          state, reinterpret_cast<const rocksdb_compactionjobinfo_t*>(&info));
    }
  }

  void OnCompactionCompleted(DB* /*db*/, const CompactionJobInfo& info)
      override {
    if (on_compaction_completed != nullptr) {
      on_compaction_completed(
          state, reinterpret_cast<const rocksdb_compactionjobinfo_t*>(&info));
    }
  }

  void OnSubcompactionBegin(const SubcompactionJobInfo& info) override {
    if (on_subcompaction_begin != nullptr) {
      on_subcompaction_begin(
          state,
          reinterpret_cast<const rocksdb_subcompactionjobinfo_t*>(&info));
    }
  }

  void OnSubcompactionCompleted(const SubcompactionJobInfo& info) override {
    if (on_subcompaction_completed != nullptr) {
      on_subcompaction_completed(
          state,
          reinterpret_cast<const rocksdb_subcompactionjobinfo_t*>(&info));
    }
  }

  void OnExternalFileIngested(DB* /*db*/,
                              const ExternalFileIngestionInfo& info) override {
    if (on_external_file_ingested != nullptr) {
      on_external_file_ingested(
          state,
          reinterpret_cast<const rocksdb_externalfileingestioninfo_t*>(&info));
    }
  }

  void OnBackgroundError(ROCKSDB_NAMESPACE::BackgroundErrorReason reason,
                         Status* status) override {
    if (on_background_error != nullptr) {
      rust_rocksdb_status_t s = {status};
      on_background_error(state, static_cast<uint32_t>(reason), &s);
    }
  }

  void OnErrorRecoveryBegin(ROCKSDB_NAMESPACE::BackgroundErrorReason reason,
                            Status bg_error,
                            bool* auto_recovery) override {
    if (on_error_recovery_begin != nullptr) {
      rust_rocksdb_status_t s = {&bg_error};
      unsigned char auto_recovery_value =
          auto_recovery != nullptr && *auto_recovery;
      on_error_recovery_begin(state, static_cast<uint32_t>(reason), &s,
                              &auto_recovery_value);
      if (auto_recovery != nullptr) {
        *auto_recovery = auto_recovery_value != 0;
      }
    }
    bg_error.PermitUncheckedError();
  }

  void OnErrorRecoveryEnd(const BackgroundErrorRecoveryInfo& info) override {
    if (on_error_recovery_end != nullptr) {
      rust_rocksdb_background_error_recovery_info_t c_info = {&info};
      on_error_recovery_end(state, &c_info);
    }
    info.old_bg_error.PermitUncheckedError();
    info.new_bg_error.PermitUncheckedError();
  }

  void OnStallConditionsChanged(const WriteStallInfo& info) override {
    if (on_stall_conditions_changed != nullptr) {
      on_stall_conditions_changed(
          state, reinterpret_cast<const rocksdb_writestallinfo_t*>(&info));
    }
  }

  void OnMemTableSealed(const MemTableInfo& info) override {
    if (on_memtable_sealed != nullptr) {
      on_memtable_sealed(
          state, reinterpret_cast<const rocksdb_memtableinfo_t*>(&info));
    }
  }

  ~rust_rocksdb_eventlistener_t() override {
    if (destructor != nullptr) {
      destructor(state);
    }
  }
};

extern "C" rust_rocksdb_eventlistener_t* rust_rocksdb_eventlistener_create(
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
    rust_rocksdb_on_memtable_sealed_cb on_memtable_sealed) {
  rust_rocksdb_eventlistener_t* listener = new rust_rocksdb_eventlistener_t;
  listener->state = state;
  listener->destructor = destructor;
  listener->on_flush_begin = on_flush_begin;
  listener->on_flush_completed = on_flush_completed;
  listener->on_compaction_begin = on_compaction_begin;
  listener->on_compaction_completed = on_compaction_completed;
  listener->on_subcompaction_begin = on_subcompaction_begin;
  listener->on_subcompaction_completed = on_subcompaction_completed;
  listener->on_external_file_ingested = on_external_file_ingested;
  listener->on_background_error = on_background_error;
  listener->on_error_recovery_begin = on_error_recovery_begin;
  listener->on_error_recovery_end = on_error_recovery_end;
  listener->on_stall_conditions_changed = on_stall_conditions_changed;
  listener->on_memtable_sealed = on_memtable_sealed;
  return listener;
}

extern "C" void rust_rocksdb_eventlistener_destroy(
    rust_rocksdb_eventlistener_t* listener) {
  delete listener;
}

extern "C" void rust_rocksdb_options_add_eventlistener(
    rocksdb_options_t* opt, rust_rocksdb_eventlistener_t* listener) {
  reinterpret_cast<Options*>(opt)->listeners.emplace_back(
      std::shared_ptr<EventListener>(listener));
}

// The opaque-handle types the C API hands out are defined at file scope in
// `rocksdb/db/c.cc` as POD wrappers around a single C++ class:
//
//   struct rocksdb_t { DB* rep; };
//   struct rocksdb_transactiondb_t { TransactionDB* rep; };
//   struct rocksdb_readoptions_t { ReadOptions rep; /* trailing Slices */ };
//   struct rocksdb_options_t { Options rep; };
//   struct rocksdb_writebatch_t { WriteBatch rep; };
//
// In every case the `rep` field is the FIRST member, so a pointer to the
// opaque C type also points at the start of its embedded C++ `rep` field.
// We exploit that here with a direct `reinterpret_cast` instead of
// replicating the struct definitions — replication would either drift
// silently if upstream ever adds a field before `rep` (the very change that
// would also break this cast), or trip C++'s one-definition rule against
// c.h's `typedef struct rocksdb_readoptions_t rocksdb_readoptions_t;`.
//
// If upstream ever adds a field BEFORE `rep` in any of these wrappers,
// every path through one of these casts writes to one offset while
// rocksdb's internal code reads from another, so the value never makes it
// across. `tests/test_db_maintenance.rs`, `tests/test_event_listener.rs`,
// `tests/test_multiget_pinned.rs`, `tests/test_batched_pinned_multiget.rs`
// (which also covers the `rocksdb_transactiondb_t` cast),
// `transaction_snapshot_sequence_number_without_set_snapshot` in
// `tests/test_transaction_db.rs` for the `rocksdb_snapshot_t` cast, and
// `test_raw_iterator_prepare_value` in `tests/test_raw_iterator.rs` for the
// `rocksdb_iterator_t` cast each exercise one of these casts, so a layout
// regression is detectable.

// -----------------------------------------------------------------------------
// Options::open_files_async
// -----------------------------------------------------------------------------

#if ROCKSDB_MAJOR > 11 || (ROCKSDB_MAJOR == 11 && ROCKSDB_MINOR >= 1)
#define RUST_ROCKSDB_HAS_OPEN_FILES_ASYNC 1
#else
#define RUST_ROCKSDB_HAS_OPEN_FILES_ASYNC 0
#endif

extern "C" unsigned char rust_rocksdb_options_open_files_async_supported() {
  return RUST_ROCKSDB_HAS_OPEN_FILES_ASYNC;
}

extern "C" unsigned char rust_rocksdb_options_set_open_files_async(
    rocksdb_options_t* opt, unsigned char enabled) {
#if RUST_ROCKSDB_HAS_OPEN_FILES_ASYNC
  rocksdb_options_set_open_files_async(opt, enabled);
  return 1;
#else
  (void)opt;
  (void)enabled;
  return 0;
#endif
}

extern "C" unsigned char rust_rocksdb_options_get_open_files_async(
    rocksdb_options_t* opt) {
#if RUST_ROCKSDB_HAS_OPEN_FILES_ASYNC
  return rocksdb_options_get_open_files_async(opt);
#else
  (void)opt;
  return 0;
#endif
}

// -----------------------------------------------------------------------------
// Batched pinned MultiGet
//
// One read, two ways to hand back its values:
//   * a batch (`rust_rocksdb_pinnable_batch_t`) owns every value, and Rust
//     borrows them from it;
//   * per-key results (`rust_rocksdb_pinned_result_t`) give each found value
//     its own owner (`rust_rocksdb_pinned_value_t`).
//
// Vendored builds call `DB::MultiGet` directly. Until a call returns, every
// value is owned by a vector or by the caller's zeroed output array, so an
// exception frees it. `WritePreparedTxnDB::IsInSnapshot` and
// `CommitEntry64b` (write_prepared_txn_db.h) throw `std::runtime_error`, and
// any step can throw `std::bad_alloc`. Upstream's
// `*_batched_multi_get_cf_slice` functions in c.cc keep the values in `new[]`
// arrays and do not catch. If MultiGet throws there, those arrays leak, and so
// do the block-cache pins their values hold. Those functions also report a
// failed `strdup` of an error message as NotFound.
//
// System builds see only the C API, so they call those functions and keep
// both limitations.
// -----------------------------------------------------------------------------

struct rust_rocksdb_pinnable_batch_t {
#ifdef RUST_ROCKSDB_SYSTEM_BACKEND
  std::vector<rocksdb_pinnableslice_t*> system_values;
#else
  std::vector<PinnableSlice> values;
  std::vector<size_t> result_indexes;
#endif
  std::unordered_map<size_t, std::string> errors;

#ifdef RUST_ROCKSDB_SYSTEM_BACKEND
  ~rust_rocksdb_pinnable_batch_t() {
    for (auto* value : system_values) {
      if (value != nullptr) {
        rocksdb_pinnableslice_destroy(value);
      }
    }
  }
#endif
};

#ifndef RUST_ROCKSDB_SYSTEM_BACKEND
// A system build never defines this type: its pinned values are c.cc's
// `rocksdb_pinnableslice_t`, passed through as this opaque type.
struct rust_rocksdb_pinned_value_t {
  explicit rust_rocksdb_pinned_value_t(PinnableSlice&& value)
      : rep(std::move(value)) {}
  PinnableSlice rep;
};

static constexpr size_t kRustRocksDbBatchNotFound =
    std::numeric_limits<size_t>::max();
static constexpr size_t kRustRocksDbBatchError =
    std::numeric_limits<size_t>::max() - 1;
#endif

static DB* RustRocksDbRep(rocksdb_t* db) {
  return *reinterpret_cast<DB**>(db);
}

static ColumnFamilyHandle* RustRocksDbColumnFamilyRep(
    rocksdb_column_family_handle_t* column_family) {
  return *reinterpret_cast<ColumnFamilyHandle**>(column_family);
}

#ifndef RUST_ROCKSDB_SYSTEM_BACKEND
// `struct rocksdb_transactiondb_t { TransactionDB* rep; };` in c.cc.
static DB* RustRocksDbTransactionDbRep(rocksdb_transactiondb_t* txn_db) {
  return *reinterpret_cast<TransactionDB**>(txn_db);
}
#endif

// -----------------------------------------------------------------------------
// DB recovery
// -----------------------------------------------------------------------------

extern "C" void rust_rocksdb_resume(rocksdb_t* db, char** errptr) {
  try {
    RustSaveError(errptr, RustRocksDbRep(db)->Resume());
  } catch (const std::exception& error) {
    RustSaveMessage(errptr, error.what());
  } catch (...) {
    RustSaveMessage(errptr, "unknown C++ exception in DB::Resume");
  }
}

// Runs `body`, turning any C++ exception into `*errptr`. Returns false if one
// was thrown. `on_throw` runs first, before the message is allocated, so it
// can free memory the message may need.
template <typename Body, typename OnThrow>
static bool RustCatchInto(char** errptr, const char* unknown, Body body,
                          OnThrow on_throw) {
  try {
    body();
    return true;
  } catch (const std::exception& error) {
    on_throw();
    RustSaveMessage(errptr, error.what());
  } catch (...) {
    on_throw();
    RustSaveMessage(errptr, unknown);
  }
  return false;
}

template <typename Body>
static bool RustCatchInto(char** errptr, const char* unknown, Body body) {
  return RustCatchInto(errptr, unknown, body, [] {});
}

static constexpr char kRustUnknownMultiGetException[] =
    "unknown C++ exception in pinned MultiGet";

// rocksdb_transactiondb_batched_multi_get_cf{,_slice} are new in 11.14. A
// system build against older headers still compiles, and the TransactionDB
// reads return an error instead.
#if ROCKSDB_MAJOR > 11 || (ROCKSDB_MAJOR == 11 && ROCKSDB_MINOR >= 14)
#define RUST_ROCKSDB_HAS_TRANSACTIONDB_BATCHED_MULTI_GET 1
#else
#define RUST_ROCKSDB_HAS_TRANSACTIONDB_BATCHED_MULTI_GET 0
#endif

#ifdef RUST_ROCKSDB_SYSTEM_BACKEND
#if !RUST_ROCKSDB_HAS_TRANSACTIONDB_BATCHED_MULTI_GET
// "Not implemented: " is how Status::NotSupported prints, so Rust reports
// ErrorKind::NotSupported.
static constexpr char kRustNoTransactionDbBatchedMultiGet[] =
    "Not implemented: batched TransactionDB reads need RocksDB 11.14 or "
    "newer, and the system RocksDB is older";
#endif

using RustColumnFamilyHandlePtr =
    std::unique_ptr<rocksdb_column_family_handle_t,
                    decltype(&rocksdb_column_family_handle_destroy)>;

// The two arrays upstream's per-key C MultiGet fills, both starting out null.
// Whatever is still in them when this goes out of scope is released, which
// covers a throw partway through. Callers null each slot they take.
struct RustCMultiGetOutput {
  explicit RustCMultiGetOutput(size_t num_keys)
      : values(num_keys, nullptr), errors(num_keys, nullptr) {}
  RustCMultiGetOutput(const RustCMultiGetOutput&) = delete;
  RustCMultiGetOutput& operator=(const RustCMultiGetOutput&) = delete;
  ~RustCMultiGetOutput() {
    for (auto* value : values) {
      if (value != nullptr) {
        rocksdb_pinnableslice_destroy(value);
      }
    }
    for (auto* error : errors) {
      if (error != nullptr) {
        rocksdb_free(error);
      }
    }
  }

  std::vector<rocksdb_pinnableslice_t*> values;
  std::vector<char*> errors;
};

// Fills `batch` from one upstream per-key C MultiGet. `multi_get(values,
// errors)` fills both arrays.
template <typename MultiGet>
static void RustFillPinnableBatchFromC(rust_rocksdb_pinnable_batch_t* batch,
                                       size_t num_keys, MultiGet multi_get) {
  RustCMultiGetOutput output(num_keys);
  multi_get(output.values.data(), output.errors.data());
  for (size_t i = 0; i < num_keys; ++i) {
    if (output.errors[i] != nullptr) {
      batch->errors.emplace(i, output.errors[i]);
      rocksdb_free(output.errors[i]);
      output.errors[i] = nullptr;
    }
  }
  batch->system_values = std::move(output.values);
  output.values.clear();
}

// Moves one upstream per-key C MultiGet into `results`.
template <typename MultiGet>
static void RustPinnedResultsFromCMultiGet(size_t num_keys,
                                           rust_rocksdb_pinned_result_t* results,
                                           MultiGet multi_get) {
  RustCMultiGetOutput output(num_keys);
  multi_get(output.values.data(), output.errors.data());
  for (size_t i = 0; i < num_keys; ++i) {
    rocksdb_pinnableslice_t* value = output.values[i];
    if (value != nullptr) {
      results[i].data = rocksdb_pinnableslice_value(value, &results[i].size);
      results[i].value = reinterpret_cast<rust_rocksdb_pinned_value_t*>(value);
      output.values[i] = nullptr;
    }
    results[i].error = output.errors[i];
    output.errors[i] = nullptr;
  }
}

// Runs `multi_get(column_family)` with `column_family` resolved, borrowing the
// default column family's handle when it is null. The handle itself is
// immortal; only the wrapper is freed.
template <typename MultiGet>
static void RustWithCColumnFamily(rocksdb_t* db,
                                  rocksdb_column_family_handle_t* column_family,
                                  MultiGet multi_get) {
  RustColumnFamilyHandlePtr owned_default(
      nullptr, &rocksdb_column_family_handle_destroy);
  if (column_family == nullptr) {
    owned_default.reset(rocksdb_get_default_column_family_handle(db));
    column_family = owned_default.get();
  }
  multi_get(column_family);
}

#if RUST_ROCKSDB_HAS_TRANSACTIONDB_BATCHED_MULTI_GET
// `RustWithCColumnFamily` for a TransactionDB, whose C API has no default
// column family handle: borrow the base DB's. `owned_default` is declared
// second so it is freed first.
template <typename MultiGet>
static void RustWithCColumnFamily(rocksdb_transactiondb_t* txn_db,
                                  rocksdb_column_family_handle_t* column_family,
                                  MultiGet multi_get) {
  std::unique_ptr<rocksdb_t, decltype(&rocksdb_transactiondb_close_base_db)>
      base_db(nullptr, &rocksdb_transactiondb_close_base_db);
  RustColumnFamilyHandlePtr owned_default(
      nullptr, &rocksdb_column_family_handle_destroy);
  if (column_family == nullptr) {
    base_db.reset(rocksdb_transactiondb_get_base_db(txn_db));
    if (base_db == nullptr) {
      throw std::runtime_error("rocksdb_transactiondb_get_base_db returned no DB");
    }
    owned_default.reset(
        rocksdb_get_default_column_family_handle(base_db.get()));
    column_family = owned_default.get();
  }
  multi_get(column_family);
}
#endif

// Runs upstream's per-key C MultiGet once, handing `take` the call that fills
// its two arrays. `take` is `RustFillPinnableBatchFromC` or
// `RustPinnedResultsFromCMultiGet`, so both entry points share one dispatch.
template <typename Take>
static void RustCMultiGet(rocksdb_t* db, const rocksdb_readoptions_t* options,
                          rocksdb_column_family_handle_t* column_family,
                          size_t num_keys, const rocksdb_slice_t* keys,
                          unsigned char sorted_input, Take take) {
  RustWithCColumnFamily(db, column_family, [&](auto* cf) {
    take([&](rocksdb_pinnableslice_t** values, char** errors) {
      rocksdb_batched_multi_get_cf_slice(db, options, cf, num_keys, keys,
                                         values, errors, sorted_input != 0);
    });
  });
}

template <typename Take>
static void RustCMultiGet(rocksdb_transactiondb_t* txn_db,
                          const rocksdb_readoptions_t* options,
                          rocksdb_column_family_handle_t* column_family,
                          size_t num_keys, const rocksdb_slice_t* keys,
                          unsigned char sorted_input, Take take) {
#if RUST_ROCKSDB_HAS_TRANSACTIONDB_BATCHED_MULTI_GET
  RustWithCColumnFamily(txn_db, column_family, [&](auto* cf) {
    take([&](rocksdb_pinnableslice_t** values, char** errors) {
      rocksdb_transactiondb_batched_multi_get_cf_slice(
          txn_db, options, cf, num_keys, keys, values, errors,
          sorted_input != 0);
    });
  });
#else
  (void)txn_db;
  (void)options;
  (void)column_family;
  (void)num_keys;
  (void)keys;
  (void)sorted_input;
  (void)take;
  throw std::runtime_error(kRustNoTransactionDbBatchedMultiGet);
#endif
}
#else
// `n` default-constructed `T`s: on the stack for up to 32, RocksDB's own
// MultiGet batch (`MultiGetContext::MAX_BATCH_SIZE`), and on the heap past
// that. Saves the two allocations a pair of vectors costs every call.
template <typename T>
class RustInlineArray {
 public:
  explicit RustInlineArray(size_t n) : size_(n) {
    if (n > kInline) {
      heap_ = std::make_unique<T[]>(n);
      data_ = heap_.get();
      return;
    }
    // The bytes implicitly hold an array of `kInline` Ts from the start of
    // their lifetime ([intro.object]), and its elements come to life as the
    // loop below builds them. Arithmetic on `data_` steps through that array.
    // On a T* cast straight from the bytes, which points at an unsigned char,
    // it would be undefined ([expr.add]).
    data_ = *std::launder(reinterpret_cast<T (*)[kInline]>(inline_));
    size_t built = 0;
    try {
      for (; built < n; ++built) {
        new (data_ + built) T();
      }
    } catch (...) {
      // The destructor does not run for a constructor that throws.
      while (built > 0) {
        data_[--built].~T();
      }
      throw;
    }
  }
  RustInlineArray(const RustInlineArray&) = delete;
  RustInlineArray& operator=(const RustInlineArray&) = delete;
  ~RustInlineArray() {
    if (heap_ == nullptr) {
      for (size_t i = 0; i < size_; ++i) {
        data_[i].~T();
      }
    }
  }

  T* data() { return data_; }
  size_t size() const { return size_; }
  T& operator[](size_t i) { return data_[i]; }
  const T& operator[](size_t i) const { return data_[i]; }

 private:
  static constexpr size_t kInline = 32;

  size_t size_;
  T* data_;
  std::unique_ptr<T[]> heap_;
  alignas(T) unsigned char inline_[kInline * sizeof(T)];
};

// Runs one `DB::MultiGet` and passes its values and statuses to `take`.
template <typename Take>
static void RustMultiGet(DB* db, rocksdb_column_family_handle_t* column_family,
                         const rocksdb_readoptions_t* options, size_t num_keys,
                         const rocksdb_slice_t* keys,
                         unsigned char sorted_input, Take take) {
  ColumnFamilyHandle* column_family_rep =
      column_family == nullptr ? db->DefaultColumnFamily()
                               : RustRocksDbColumnFamilyRep(column_family);
  RustInlineArray<PinnableSlice> values(num_keys);
  RustInlineArray<Status> statuses(num_keys);
  db->MultiGet(*reinterpret_cast<const ReadOptions*>(options),
               column_family_rep, num_keys,
               reinterpret_cast<const Slice*>(keys), values.data(),
               statuses.data(), sorted_input != 0);
  take(values, statuses);
}

// Keeps every found value in the batch instead of one heap-allocated owner per
// key.
static void RustFillPinnableBatch(rust_rocksdb_pinnable_batch_t* batch,
                                  RustInlineArray<PinnableSlice>& values,
                                  const RustInlineArray<Status>& statuses) {
  size_t hit_count = 0;
  for (size_t i = 0; i < statuses.size(); ++i) {
    if (statuses[i].ok()) {
      ++hit_count;
    }
  }
  batch->values.reserve(hit_count);
  for (size_t i = 0; i < statuses.size(); ++i) {
    if (statuses[i].ok()) {
      batch->result_indexes[i] = batch->values.size();
      batch->values.emplace_back(std::move(values[i]));
    } else if (!statuses[i].IsNotFound()) {
      batch->result_indexes[i] = kRustRocksDbBatchError;
      batch->errors.emplace(i, statuses[i].ToString());
    }
  }
}

// Gives each found value its own owner in `results`, which starts zeroed.
static void RustFillPinnedResults(rust_rocksdb_pinned_result_t* results,
                                  RustInlineArray<PinnableSlice>& values,
                                  const RustInlineArray<Status>& statuses) {
  for (size_t i = 0; i < statuses.size(); ++i) {
    if (statuses[i].ok()) {
      auto* value = new rust_rocksdb_pinned_value_t(std::move(values[i]));
      results[i].value = value;
      results[i].data = value->rep.data();
      results[i].size = value->rep.size();
    } else if (!statuses[i].IsNotFound()) {
      const std::string message = statuses[i].ToString();
      results[i].error = RustDupMessage(message.data(), message.size());
      if (results[i].error == nullptr) {
        // A missing error would read as NotFound.
        throw std::bad_alloc();
      }
    }
  }
}
#endif

// Shared by both builds' batch entry points: an empty batch never reaches
// RocksDB.
template <typename Fill>
static rust_rocksdb_pinnable_batch_t* RustPinnableBatch(size_t num_keys,
                                                        char** errptr,
                                                        Fill fill) {
  rust_rocksdb_pinnable_batch_t* result = nullptr;
  RustCatchInto(errptr, kRustUnknownMultiGetException, [&] {
    auto batch = std::make_unique<rust_rocksdb_pinnable_batch_t>();
#ifndef RUST_ROCKSDB_SYSTEM_BACKEND
    batch->result_indexes.resize(num_keys, kRustRocksDbBatchNotFound);
#endif
    if (num_keys != 0) {
      fill(batch);
    }
    result = batch.release();
  });
  return result;
}

extern "C" rust_rocksdb_pinnable_batch_t*
rust_rocksdb_batched_multi_get_pinned(
    rocksdb_t* db, const rocksdb_readoptions_t* options,
    rocksdb_column_family_handle_t* column_family, size_t num_keys,
    const rocksdb_slice_t* keys, unsigned char sorted_input, char** errptr) {
  return RustPinnableBatch(num_keys, errptr, [&](auto& batch) {
#ifdef RUST_ROCKSDB_SYSTEM_BACKEND
    RustCMultiGet(db, options, column_family, num_keys, keys, sorted_input,
                  [&](auto multi_get) {
                    RustFillPinnableBatchFromC(batch.get(), num_keys,
                                               multi_get);
                  });
#else
    RustMultiGet(RustRocksDbRep(db), column_family, options, num_keys, keys,
                 sorted_input,
                 [&](auto& values, const auto& statuses) {
                   RustFillPinnableBatch(batch.get(), values, statuses);
                 });
#endif
  });
}

extern "C" rust_rocksdb_pinnable_batch_t*
rust_rocksdb_transactiondb_batched_multi_get_pinned(
    rocksdb_transactiondb_t* txn_db, const rocksdb_readoptions_t* options,
    rocksdb_column_family_handle_t* column_family, size_t num_keys,
    const rocksdb_slice_t* keys, unsigned char sorted_input, char** errptr) {
  return RustPinnableBatch(num_keys, errptr, [&](auto& batch) {
#ifdef RUST_ROCKSDB_SYSTEM_BACKEND
    RustCMultiGet(txn_db, options, column_family, num_keys, keys, sorted_input,
                  [&](auto multi_get) {
                    RustFillPinnableBatchFromC(batch.get(), num_keys,
                                               multi_get);
                  });
#else
    // `MultiGet` is virtual, so this reaches the policy's own override,
    // including WritePrepared's visibility rules.
    RustMultiGet(RustRocksDbTransactionDbRep(txn_db), column_family, options,
                 num_keys, keys, sorted_input,
                 [&](auto& values, const auto& statuses) {
                   RustFillPinnableBatch(batch.get(), values, statuses);
                 });
#endif
  });
}

extern "C" size_t rust_rocksdb_pinnable_batch_len(
    const rust_rocksdb_pinnable_batch_t* batch) {
#ifdef RUST_ROCKSDB_SYSTEM_BACKEND
  return batch->system_values.size();
#else
  return batch->result_indexes.size();
#endif
}

extern "C" unsigned char rust_rocksdb_pinnable_batch_get(
    const rust_rocksdb_pinnable_batch_t* batch, size_t index,
    const char** value, size_t* value_len, const char** error,
    size_t* error_len) {
  *value = nullptr;
  *value_len = 0;
  *error = nullptr;
  *error_len = 0;

  // Bounds are checked here rather than asserted. The vendored build defines
  // NDEBUG, so an assert would compile away and leave an unchecked
  // `std::vector::operator[]` feeding a pointer and length straight into
  // `slice::from_raw_parts` on the Rust side.
#ifdef RUST_ROCKSDB_SYSTEM_BACKEND
  if (index >= batch->system_values.size()) {
    return rust_rocksdb_pinnable_batch_out_of_range;
  }
  const auto error_iter = batch->errors.find(index);
  if (error_iter != batch->errors.end()) {
    *error = error_iter->second.data();
    *error_len = error_iter->second.size();
    return rust_rocksdb_pinnable_batch_error;
  }
  if (batch->system_values[index] == nullptr) {
    return rust_rocksdb_pinnable_batch_not_found;
  }
  *value =
      rocksdb_pinnableslice_value(batch->system_values[index], value_len);
  return rust_rocksdb_pinnable_batch_found;
#else
  if (index >= batch->result_indexes.size()) {
    return rust_rocksdb_pinnable_batch_out_of_range;
  }
  const size_t result_index = batch->result_indexes[index];
  if (result_index == kRustRocksDbBatchNotFound) {
    return rust_rocksdb_pinnable_batch_not_found;
  }
  if (result_index == kRustRocksDbBatchError) {
    const auto error_iter = batch->errors.find(index);
    if (error_iter == batch->errors.end()) {
      return rust_rocksdb_pinnable_batch_out_of_range;
    }
    *error = error_iter->second.data();
    *error_len = error_iter->second.size();
    return rust_rocksdb_pinnable_batch_error;
  }
  if (result_index >= batch->values.size()) {
    return rust_rocksdb_pinnable_batch_out_of_range;
  }

  *value = batch->values[result_index].data();
  *value_len = batch->values[result_index].size();
  return rust_rocksdb_pinnable_batch_found;
#endif
}

extern "C" void rust_rocksdb_pinnable_batch_destroy(
    rust_rocksdb_pinnable_batch_t* batch) {
  delete batch;
}

extern "C" void rust_rocksdb_pinned_value_destroy(
    rust_rocksdb_pinned_value_t* value) {
#ifdef RUST_ROCKSDB_SYSTEM_BACKEND
  rocksdb_pinnableslice_destroy(
      reinterpret_cast<rocksdb_pinnableslice_t*>(value));
#else
  delete value;
#endif
}

static void RustReleasePinnedResults(size_t num_keys,
                                     rust_rocksdb_pinned_result_t* results) {
  for (size_t i = 0; i < num_keys; ++i) {
    if (results[i].value != nullptr) {
      rust_rocksdb_pinned_value_destroy(results[i].value);
    }
    if (results[i].error != nullptr) {
      rocksdb_free(results[i].error);
    }
    results[i] = rust_rocksdb_pinned_result_t{};
  }
}

// Shared by both per-key entry points. `results` is zeroed first, and on an
// exception everything already moved into it is released, so the caller sees
// either every result or only the failure. The release comes before the
// message is allocated, which may be the allocation that threw; if the
// message cannot be allocated either, the return value still reports the
// failure.
template <typename Fill>
static unsigned char RustPinnedResults(size_t num_keys,
                                       rust_rocksdb_pinned_result_t* results,
                                       char** errptr, Fill fill) {
  for (size_t i = 0; i < num_keys; ++i) {
    results[i] = rust_rocksdb_pinned_result_t{};
  }
  if (num_keys == 0) {
    return 1;
  }
  return RustCatchInto(errptr, kRustUnknownMultiGetException, fill,
                       [&] { RustReleasePinnedResults(num_keys, results); });
}

extern "C" unsigned char rust_rocksdb_batched_multi_get_pinned_values(
    rocksdb_t* db, const rocksdb_readoptions_t* options,
    rocksdb_column_family_handle_t* column_family, size_t num_keys,
    const rocksdb_slice_t* keys, unsigned char sorted_input,
    rust_rocksdb_pinned_result_t* results, char** errptr) {
  return RustPinnedResults(num_keys, results, errptr, [&] {
#ifdef RUST_ROCKSDB_SYSTEM_BACKEND
    RustCMultiGet(db, options, column_family, num_keys, keys, sorted_input,
                  [&](auto multi_get) {
                    RustPinnedResultsFromCMultiGet(num_keys, results,
                                                   multi_get);
                  });
#else
    RustMultiGet(RustRocksDbRep(db), column_family, options, num_keys, keys,
                 sorted_input,
                 [&](auto& values, const auto& statuses) {
                   RustFillPinnedResults(results, values, statuses);
                 });
#endif
  });
}

extern "C" unsigned char rust_rocksdb_transactiondb_batched_multi_get_pinned_values(
    rocksdb_transactiondb_t* txn_db, const rocksdb_readoptions_t* options,
    rocksdb_column_family_handle_t* column_family, size_t num_keys,
    const rocksdb_slice_t* keys, unsigned char sorted_input,
    rust_rocksdb_pinned_result_t* results, char** errptr) {
  return RustPinnedResults(num_keys, results, errptr, [&] {
#ifdef RUST_ROCKSDB_SYSTEM_BACKEND
    RustCMultiGet(txn_db, options, column_family, num_keys, keys, sorted_input,
                  [&](auto multi_get) {
                    RustPinnedResultsFromCMultiGet(num_keys, results,
                                                   multi_get);
                  });
#else
    RustMultiGet(RustRocksDbTransactionDbRep(txn_db), column_family, options,
                 num_keys, keys, sorted_input,
                 [&](auto& values, const auto& statuses) {
                   RustFillPinnedResults(results, values, statuses);
                 });
#endif
  });
}

// Kept for callers of earlier releases; rust-rocksdb itself now uses
// `rust_rocksdb_batched_multi_get_pinned_values`. Upstream's batched MultiGet
// C function allocates with `new[]` and `strdup` and does not catch. If it
// throws after filling some slots, release those so the caller sees only
// `*errptr`. What it still holds in its own arrays is lost.
extern "C" void rust_rocksdb_batched_multi_get_cf_slice_safe(
    rocksdb_t* db, const rocksdb_readoptions_t* options,
    rocksdb_column_family_handle_t* column_family, size_t num_keys,
    const rocksdb_slice_t* keys, rocksdb_pinnableslice_t** values, char** errors,
    unsigned char sorted_input, char** errptr) {
  for (size_t i = 0; i < num_keys; ++i) {
    values[i] = nullptr;
    errors[i] = nullptr;
  }
  const bool ok = RustCatchInto(errptr, kRustUnknownMultiGetException, [&] {
    rocksdb_batched_multi_get_cf_slice(db, options, column_family, num_keys,
                                       keys, values, errors,
                                       sorted_input != 0);
  });
  if (ok) {
    return;
  }
  for (size_t i = 0; i < num_keys; ++i) {
    if (values[i] != nullptr) {
      rocksdb_pinnableslice_destroy(values[i]);
      values[i] = nullptr;
    }
    if (errors[i] != nullptr) {
      rocksdb_free(errors[i]);
      errors[i] = nullptr;
    }
  }
}

extern "C" void rust_rocksdb_create_iterators_safe(
    rocksdb_t* db, rocksdb_readoptions_t* options,
    rocksdb_column_family_handle_t** column_families,
    rocksdb_iterator_t** iterators, size_t size, char** errptr) {
  for (size_t i = 0; i < size; ++i) {
    iterators[i] = nullptr;
  }
  try {
    rocksdb_create_iterators(db, options, column_families, iterators, size,
                             errptr);
  } catch (const std::exception& error) {
    for (size_t i = 0; i < size; ++i) {
      if (iterators[i] != nullptr) {
        rocksdb_iter_destroy(iterators[i]);
        iterators[i] = nullptr;
      }
    }
    RustSaveMessage(errptr, error.what());
  } catch (...) {
    for (size_t i = 0; i < size; ++i) {
      if (iterators[i] != nullptr) {
        rocksdb_iter_destroy(iterators[i]);
        iterators[i] = nullptr;
      }
    }
    RustSaveMessage(errptr, "unknown C++ exception while creating iterators");
  }
}

// -----------------------------------------------------------------------------
// Slice-based vectored WriteBatch operations
// -----------------------------------------------------------------------------

#ifndef RUST_ROCKSDB_SYSTEM_BACKEND
static WriteBatch* RustRocksDbWriteBatchRep(rocksdb_writebatch_t* batch) {
  return reinterpret_cast<WriteBatch*>(batch);
}

static SliceParts RustRocksDbSliceParts(int count,
                                       const rocksdb_slice_t* parts) {
  return SliceParts(reinterpret_cast<const Slice*>(parts), count);
}
#endif

template <typename Operation>
static void RustRocksDbWriteBatchCall(char** errptr, Operation operation) {
  try {
    RustSaveError(errptr, operation());
  } catch (const std::exception& error) {
    RustSaveMessage(errptr, error.what());
  } catch (...) {
    RustSaveMessage(errptr, "unknown C++ exception in vectored WriteBatch");
  }
}

#ifdef RUST_ROCKSDB_SYSTEM_BACKEND
struct RustRocksDbSliceArrays {
  std::vector<const char*> pointers;
  std::vector<size_t> lengths;

  RustRocksDbSliceArrays(int count, const rocksdb_slice_t* slices) {
    pointers.reserve(count);
    lengths.reserve(count);
    for (int i = 0; i < count; ++i) {
      pointers.push_back(slices[i].data);
      lengths.push_back(slices[i].size);
    }
  }
};

static void RustRocksDbCheckWriteBatchCount(rocksdb_writebatch_t* batch,
                                            int before, char** errptr) {
  if (rocksdb_writebatch_count(batch) != before + 1) {
    RustSaveMessage(errptr, "RocksDB rejected the vectored WriteBatch operation");
  }
}
#endif

extern "C" void rust_rocksdb_writebatch_put_slices(
    rocksdb_writebatch_t* batch, int key_count, const rocksdb_slice_t* keys,
    int value_count, const rocksdb_slice_t* values, char** errptr) {
  RustRocksDbWriteBatchCall(errptr, [&] {
#ifdef RUST_ROCKSDB_SYSTEM_BACKEND
    const int before = rocksdb_writebatch_count(batch);
    RustRocksDbSliceArrays key_parts(key_count, keys);
    RustRocksDbSliceArrays value_parts(value_count, values);
    rocksdb_writebatch_putv(batch, key_count, key_parts.pointers.data(),
                            key_parts.lengths.data(), value_count,
                            value_parts.pointers.data(),
                            value_parts.lengths.data());
    RustRocksDbCheckWriteBatchCount(batch, before, errptr);
    return Status::OK();
#else
    return RustRocksDbWriteBatchRep(batch)->Put(
        RustRocksDbSliceParts(key_count, keys),
        RustRocksDbSliceParts(value_count, values));
#endif
  });
}

extern "C" void rust_rocksdb_writebatch_put_slices_cf(
    rocksdb_writebatch_t* batch,
    rocksdb_column_family_handle_t* column_family, int key_count,
    const rocksdb_slice_t* keys, int value_count,
    const rocksdb_slice_t* values, char** errptr) {
  RustRocksDbWriteBatchCall(errptr, [&] {
#ifdef RUST_ROCKSDB_SYSTEM_BACKEND
    const int before = rocksdb_writebatch_count(batch);
    RustRocksDbSliceArrays key_parts(key_count, keys);
    RustRocksDbSliceArrays value_parts(value_count, values);
    rocksdb_writebatch_putv_cf(
        batch, column_family, key_count, key_parts.pointers.data(),
        key_parts.lengths.data(), value_count, value_parts.pointers.data(),
        value_parts.lengths.data());
    RustRocksDbCheckWriteBatchCount(batch, before, errptr);
    return Status::OK();
#else
    return RustRocksDbWriteBatchRep(batch)->Put(
        RustRocksDbColumnFamilyRep(column_family),
        RustRocksDbSliceParts(key_count, keys),
        RustRocksDbSliceParts(value_count, values));
#endif
  });
}

extern "C" void rust_rocksdb_writebatch_merge_slices(
    rocksdb_writebatch_t* batch, int key_count, const rocksdb_slice_t* keys,
    int value_count, const rocksdb_slice_t* values, char** errptr) {
  RustRocksDbWriteBatchCall(errptr, [&] {
#ifdef RUST_ROCKSDB_SYSTEM_BACKEND
    const int before = rocksdb_writebatch_count(batch);
    RustRocksDbSliceArrays key_parts(key_count, keys);
    RustRocksDbSliceArrays value_parts(value_count, values);
    rocksdb_writebatch_mergev(batch, key_count, key_parts.pointers.data(),
                              key_parts.lengths.data(), value_count,
                              value_parts.pointers.data(),
                              value_parts.lengths.data());
    RustRocksDbCheckWriteBatchCount(batch, before, errptr);
    return Status::OK();
#else
    return RustRocksDbWriteBatchRep(batch)->Merge(
        RustRocksDbSliceParts(key_count, keys),
        RustRocksDbSliceParts(value_count, values));
#endif
  });
}

extern "C" void rust_rocksdb_writebatch_merge_slices_cf(
    rocksdb_writebatch_t* batch,
    rocksdb_column_family_handle_t* column_family, int key_count,
    const rocksdb_slice_t* keys, int value_count,
    const rocksdb_slice_t* values, char** errptr) {
  RustRocksDbWriteBatchCall(errptr, [&] {
#ifdef RUST_ROCKSDB_SYSTEM_BACKEND
    const int before = rocksdb_writebatch_count(batch);
    RustRocksDbSliceArrays key_parts(key_count, keys);
    RustRocksDbSliceArrays value_parts(value_count, values);
    rocksdb_writebatch_mergev_cf(
        batch, column_family, key_count, key_parts.pointers.data(),
        key_parts.lengths.data(), value_count, value_parts.pointers.data(),
        value_parts.lengths.data());
    RustRocksDbCheckWriteBatchCount(batch, before, errptr);
    return Status::OK();
#else
    return RustRocksDbWriteBatchRep(batch)->Merge(
        RustRocksDbColumnFamilyRep(column_family),
        RustRocksDbSliceParts(key_count, keys),
        RustRocksDbSliceParts(value_count, values));
#endif
  });
}

extern "C" void rust_rocksdb_writebatch_delete_slices(
    rocksdb_writebatch_t* batch, int key_count, const rocksdb_slice_t* keys,
    char** errptr) {
  RustRocksDbWriteBatchCall(errptr, [&] {
#ifdef RUST_ROCKSDB_SYSTEM_BACKEND
    const int before = rocksdb_writebatch_count(batch);
    RustRocksDbSliceArrays key_parts(key_count, keys);
    rocksdb_writebatch_deletev(batch, key_count, key_parts.pointers.data(),
                               key_parts.lengths.data());
    RustRocksDbCheckWriteBatchCount(batch, before, errptr);
    return Status::OK();
#else
    return RustRocksDbWriteBatchRep(batch)->Delete(
        RustRocksDbSliceParts(key_count, keys));
#endif
  });
}

extern "C" void rust_rocksdb_writebatch_delete_slices_cf(
    rocksdb_writebatch_t* batch,
    rocksdb_column_family_handle_t* column_family, int key_count,
    const rocksdb_slice_t* keys, char** errptr) {
  RustRocksDbWriteBatchCall(errptr, [&] {
#ifdef RUST_ROCKSDB_SYSTEM_BACKEND
    const int before = rocksdb_writebatch_count(batch);
    RustRocksDbSliceArrays key_parts(key_count, keys);
    rocksdb_writebatch_deletev_cf(batch, column_family, key_count,
                                  key_parts.pointers.data(),
                                  key_parts.lengths.data());
    RustRocksDbCheckWriteBatchCount(batch, before, errptr);
    return Status::OK();
#else
    return RustRocksDbWriteBatchRep(batch)->Delete(
        RustRocksDbColumnFamilyRep(column_family),
        RustRocksDbSliceParts(key_count, keys));
#endif
  });
}

extern "C" void rust_rocksdb_writebatch_delete_range_slices(
    rocksdb_writebatch_t* batch, int begin_count,
    const rocksdb_slice_t* begin, int end_count, const rocksdb_slice_t* end,
    char** errptr) {
  RustRocksDbWriteBatchCall(errptr, [&] {
#ifdef RUST_ROCKSDB_SYSTEM_BACKEND
    if (begin_count != end_count) {
      RustSaveMessage(errptr,
                      "system RocksDB requires equal range-bound part counts");
      return Status::OK();
    }
    const int before = rocksdb_writebatch_count(batch);
    RustRocksDbSliceArrays begin_parts(begin_count, begin);
    RustRocksDbSliceArrays end_parts(end_count, end);
    rocksdb_writebatch_delete_rangev(
        batch, begin_count, begin_parts.pointers.data(),
        begin_parts.lengths.data(), end_parts.pointers.data(),
        end_parts.lengths.data());
    RustRocksDbCheckWriteBatchCount(batch, before, errptr);
    return Status::OK();
#else
    return RustRocksDbWriteBatchRep(batch)->DeleteRange(
        RustRocksDbSliceParts(begin_count, begin),
        RustRocksDbSliceParts(end_count, end));
#endif
  });
}

extern "C" void rust_rocksdb_writebatch_delete_range_slices_cf(
    rocksdb_writebatch_t* batch,
    rocksdb_column_family_handle_t* column_family, int begin_count,
    const rocksdb_slice_t* begin, int end_count, const rocksdb_slice_t* end,
    char** errptr) {
  RustRocksDbWriteBatchCall(errptr, [&] {
#ifdef RUST_ROCKSDB_SYSTEM_BACKEND
    if (begin_count != end_count) {
      RustSaveMessage(errptr,
                      "system RocksDB requires equal range-bound part counts");
      return Status::OK();
    }
    const int before = rocksdb_writebatch_count(batch);
    RustRocksDbSliceArrays begin_parts(begin_count, begin);
    RustRocksDbSliceArrays end_parts(end_count, end);
    rocksdb_writebatch_delete_rangev_cf(
        batch, column_family, begin_count, begin_parts.pointers.data(),
        begin_parts.lengths.data(), end_parts.pointers.data(),
        end_parts.lengths.data());
    RustRocksDbCheckWriteBatchCount(batch, before, errptr);
    return Status::OK();
#else
    return RustRocksDbWriteBatchRep(batch)->DeleteRange(
        RustRocksDbColumnFamilyRep(column_family),
        RustRocksDbSliceParts(begin_count, begin),
        RustRocksDbSliceParts(end_count, end));
#endif
  });
}

// -----------------------------------------------------------------------------
// Null-safe Snapshot::GetSequenceNumber
//
// `rocksdb_snapshot_t` is `struct { const Snapshot* rep; }` (db/c.cc), so a
// pointer to the opaque handle is also a pointer to its `rep` field. See the
// layout note above for why this file uses a reinterpret_cast rather than
// re-declaring the struct.
// -----------------------------------------------------------------------------

extern "C" unsigned char rust_rocksdb_snapshot_try_get_sequence_number(
    const rocksdb_snapshot_t* snapshot, uint64_t* seqno) {
  if (snapshot == nullptr) {
    return 0;
  }
  const Snapshot* rep = *reinterpret_cast<const Snapshot* const*>(snapshot);
  if (rep == nullptr) {
    // A transaction started without `set_snapshot(true)` yields a wrapper whose
    // `rep` is null; upstream's getter would dereference it.
    return 0;
  }
  *seqno = rep->GetSequenceNumber();
  return 1;
}

// -----------------------------------------------------------------------------
// Iterator::PrepareValue
//
// `rocksdb_iterator_t` is `struct { Iterator* rep; }` (db/c.cc), so a pointer
// to the opaque handle is also a pointer to its `rep` field. See the layout
// note above.
// -----------------------------------------------------------------------------

extern "C" unsigned char rust_rocksdb_iter_prepare_value(
    rocksdb_iterator_t* iter) {
  return (*reinterpret_cast<Iterator**>(iter))
                 ->PrepareValue()
             ? 1
             : 0;
}

// -----------------------------------------------------------------------------
// TablePropertiesCollectorFactory and DB table properties queries
//
// `rocksdb_table_properties_t` is `struct { TableProperties rep; }` (db/c.cc),
// so a `const TableProperties*` (including `shared_ptr<const TableProperties>::get()`)
// is layout-compatible with `const rocksdb_table_properties_t*`, matching
// `rocksdb_compactionjobinfo_table_properties_value_at` in `db/c.cc`.
// -----------------------------------------------------------------------------

struct rust_rocksdb_table_properties_sink_t {
  UserCollectedProperties* properties;
  Status status;
};

extern "C" void rust_rocksdb_table_properties_sink_add(
    rust_rocksdb_table_properties_sink_t* sink, const char* key, size_t key_len,
    const char* value, size_t value_len) {
  if (sink == nullptr || sink->properties == nullptr || !sink->status.ok()) {
    return;
  }
  try {
    std::string k = (key != nullptr && key_len > 0) ? std::string(key, key_len)
                                                    : std::string();
    std::string v = (value != nullptr && value_len > 0)
                        ? std::string(value, value_len)
                        : std::string();
    (*sink->properties)[std::move(k)] = std::move(v);
  } catch (const std::exception& error) {
    sink->status = Status::Aborted(error.what());
  } catch (...) {
    sink->status =
        Status::Aborted("unknown C++ exception adding table property");
  }
}

namespace {

class RustTablePropertiesCollector final : public TablePropertiesCollector {
 public:
  void* state{};
  void (*destructor)(void*){};
  rust_rocksdb_tpc_add_user_key_cb add_user_key_cb{};
  rust_rocksdb_tpc_finish_cb finish_cb{};
  rust_rocksdb_tpc_readable_properties_cb readable_properties_cb{};
  rust_rocksdb_tpc_need_compact_cb need_compact_cb{};
  rust_rocksdb_tpc_name_cb name_cb{};

  RustTablePropertiesCollector() = default;
  RustTablePropertiesCollector(const RustTablePropertiesCollector&) = delete;
  RustTablePropertiesCollector& operator=(const RustTablePropertiesCollector&) =
      delete;

  ~RustTablePropertiesCollector() override {
    if (destructor != nullptr) {
      destructor(state);
    }
  }

  Status AddUserKey(const Slice& key, const Slice& value,
                    ROCKSDB_NAMESPACE::EntryType type,
                    ROCKSDB_NAMESPACE::SequenceNumber seq,
                    uint64_t file_size) override {
    if (add_user_key_cb == nullptr) {
      return Status::OK();
    }
    Status status = Status::OK();
    rust_rocksdb_status_t c_status = {&status};
    add_user_key_cb(state, key.data(), key.size(), value.data(), value.size(),
                    static_cast<uint32_t>(type), seq, file_size, &c_status);
    return status;
  }

  Status Finish(UserCollectedProperties* properties) override {
    if (finish_cb == nullptr || properties == nullptr) {
      return Status::OK();
    }
    Status status = Status::OK();
    rust_rocksdb_status_t c_status = {&status};
    rust_rocksdb_table_properties_sink_t sink = {properties, Status::OK()};
    finish_cb(state, &sink, &c_status);
    if (!status.ok()) {
      sink.status.PermitUncheckedError();
      return status;
    }
    return sink.status;
  }

  UserCollectedProperties GetReadableProperties() const override {
    UserCollectedProperties properties;
    if (readable_properties_cb == nullptr) {
      return properties;
    }
    rust_rocksdb_table_properties_sink_t sink = {&properties, Status::OK()};
    readable_properties_cb(state, &sink);
    sink.status.PermitUncheckedError();
    return properties;
  }

  bool NeedCompact() const override {
    if (need_compact_cb == nullptr) {
      return false;
    }
    return need_compact_cb(state) != 0;
  }

  const char* Name() const override {
    if (name_cb == nullptr) {
      return "";
    }
    const char* name = name_cb(state);
    return name != nullptr ? name : "";
  }
};

class RustTablePropertiesCollectorFactory final
    : public TablePropertiesCollectorFactory {
 public:
  void* state{};
  void (*destructor)(void*){};
  rust_rocksdb_tpc_factory_create_collector_cb create_collector_cb{};
  rust_rocksdb_tpc_factory_name_cb name_cb{};
  void (*collector_destructor)(void*){};
  rust_rocksdb_tpc_add_user_key_cb collector_add_user_key_cb{};
  rust_rocksdb_tpc_finish_cb collector_finish_cb{};
  rust_rocksdb_tpc_readable_properties_cb collector_readable_properties_cb{};
  rust_rocksdb_tpc_need_compact_cb collector_need_compact_cb{};
  rust_rocksdb_tpc_name_cb collector_name_cb{};

  RustTablePropertiesCollectorFactory() = default;
  RustTablePropertiesCollectorFactory(
      const RustTablePropertiesCollectorFactory&) = delete;
  RustTablePropertiesCollectorFactory& operator=(
      const RustTablePropertiesCollectorFactory&) = delete;

  ~RustTablePropertiesCollectorFactory() override {
    if (destructor != nullptr) {
      destructor(state);
    }
  }

  TablePropertiesCollector* CreateTablePropertiesCollector(
      TablePropertiesCollectorFactory::Context context) override {
    if (create_collector_cb == nullptr) {
      return nullptr;
    }
    rust_rocksdb_table_properties_collector_context_t c_ctx{};
    c_ctx.column_family_id = context.column_family_id;
    c_ctx.level_at_creation = context.level_at_creation;
    c_ctx.num_levels = context.num_levels;

    void* collector_state = create_collector_cb(state, &c_ctx);
    if (collector_state == nullptr) {
      return nullptr;
    }
    RustTablePropertiesCollector* collector =
        new (std::nothrow) RustTablePropertiesCollector();
    if (collector == nullptr) {
      if (collector_destructor != nullptr) {
        collector_destructor(collector_state);
      }
      return nullptr;
    }
    collector->state = collector_state;
    collector->destructor = collector_destructor;
    collector->add_user_key_cb = collector_add_user_key_cb;
    collector->finish_cb = collector_finish_cb;
    collector->readable_properties_cb = collector_readable_properties_cb;
    collector->need_compact_cb = collector_need_compact_cb;
    collector->name_cb = collector_name_cb;
    return collector;
  }

  const char* Name() const override {
    if (name_cb == nullptr) {
      return "";
    }
    const char* name = name_cb(state);
    return name != nullptr ? name : "";
  }
};

}  // namespace

struct rust_rocksdb_table_properties_collector_factory_t {
  std::shared_ptr<TablePropertiesCollectorFactory> rep;
};

extern "C" rust_rocksdb_table_properties_collector_factory_t*
rust_rocksdb_table_properties_collector_factory_create(
    void* state, void (*destructor)(void*),
    rust_rocksdb_tpc_factory_create_collector_cb create_collector,
    rust_rocksdb_tpc_factory_name_cb name, void (*collector_destructor)(void*),
    rust_rocksdb_tpc_add_user_key_cb collector_add_user_key,
    rust_rocksdb_tpc_finish_cb collector_finish,
    rust_rocksdb_tpc_readable_properties_cb collector_readable_properties,
    rust_rocksdb_tpc_need_compact_cb collector_need_compact,
    rust_rocksdb_tpc_name_cb collector_name) {
  try {
    auto factory = std::make_shared<RustTablePropertiesCollectorFactory>();
    auto wrapper =
        std::make_unique<rust_rocksdb_table_properties_collector_factory_t>();
    factory->state = state;
    factory->destructor = destructor;
    factory->create_collector_cb = create_collector;
    factory->name_cb = name;
    factory->collector_destructor = collector_destructor;
    factory->collector_add_user_key_cb = collector_add_user_key;
    factory->collector_finish_cb = collector_finish;
    factory->collector_readable_properties_cb = collector_readable_properties;
    factory->collector_need_compact_cb = collector_need_compact;
    factory->collector_name_cb = collector_name;
    wrapper->rep = std::move(factory);
    return wrapper.release();
  } catch (...) {
    return nullptr;
  }
}

extern "C" void rust_rocksdb_table_properties_collector_factory_destroy(
    rust_rocksdb_table_properties_collector_factory_t* factory) {
  delete factory;
}

extern "C" void rust_rocksdb_options_add_table_properties_collector_factory(
    rocksdb_options_t* opt,
    rust_rocksdb_table_properties_collector_factory_t* factory) {
  if (opt == nullptr || factory == nullptr) {
    return;
  }
  try {
    reinterpret_cast<Options*>(opt)
        ->table_properties_collector_factories.push_back(factory->rep);
  } catch (...) {
    std::abort();
  }
}

struct rust_rocksdb_table_properties_collection_t {
  std::vector<std::pair<std::string, std::shared_ptr<const TableProperties>>>
      entries;
};

static rust_rocksdb_table_properties_collection_t*
RustWrapTablePropertiesCollection(
    ROCKSDB_NAMESPACE::TablePropertiesCollection&& raw) {
  auto result = std::make_unique<rust_rocksdb_table_properties_collection_t>();
  result->entries.reserve(raw.size());
  for (auto& entry : raw) {
    if (entry.second != nullptr) {
      result->entries.emplace_back(entry.first, std::move(entry.second));
    }
  }
  return result.release();
}

extern "C" rust_rocksdb_table_properties_collection_t*
rust_rocksdb_get_properties_of_all_tables(
    rocksdb_t* db, rocksdb_column_family_handle_t* column_family,
    char** errptr) {
  rust_rocksdb_table_properties_collection_t* result = nullptr;
  RustCatchInto(
      errptr, "unknown C++ exception in DB::GetPropertiesOfAllTables", [&] {
        DB* db_rep = RustRocksDbRep(db);
        ColumnFamilyHandle* cf_rep =
            column_family == nullptr
                ? db_rep->DefaultColumnFamily()
                : RustRocksDbColumnFamilyRep(column_family);
        ROCKSDB_NAMESPACE::TablePropertiesCollection props;
        const Status s = db_rep->GetPropertiesOfAllTables(cf_rep, &props);
        if (!RustSaveError(errptr, s)) {
          result = RustWrapTablePropertiesCollection(std::move(props));
        }
      });
  return result;
}

extern "C" rust_rocksdb_table_properties_collection_t*
rust_rocksdb_get_properties_of_tables_in_range(
    rocksdb_t* db, rocksdb_column_family_handle_t* column_family,
    size_t num_ranges, const char* const* start_keys,
    const size_t* start_key_lens, const char* const* limit_keys,
    const size_t* limit_key_lens, char** errptr) {
  rust_rocksdb_table_properties_collection_t* result = nullptr;
  RustCatchInto(
      errptr, "unknown C++ exception in DB::GetPropertiesOfTablesInRange", [&] {
        if (num_ranges == 0) {
          result = new rust_rocksdb_table_properties_collection_t();
          return;
        }
        DB* db_rep = RustRocksDbRep(db);
        ColumnFamilyHandle* cf_rep =
            column_family == nullptr
                ? db_rep->DefaultColumnFamily()
                : RustRocksDbColumnFamilyRep(column_family);
        std::vector<ROCKSDB_NAMESPACE::Range> ranges;
        ranges.reserve(num_ranges);
        for (size_t i = 0; i < num_ranges; ++i) {
          Slice start = start_key_lens[i] == 0
                            ? Slice()
                            : Slice(start_keys[i], start_key_lens[i]);
          Slice limit = limit_key_lens[i] == 0
                            ? Slice()
                            : Slice(limit_keys[i], limit_key_lens[i]);
          ranges.emplace_back(start, limit);
        }
        ROCKSDB_NAMESPACE::TablePropertiesCollection props;
        const Status s = db_rep->GetPropertiesOfTablesInRange(
            cf_rep, ranges.data(), ranges.size(), &props);
        if (!RustSaveError(errptr, s)) {
          result = RustWrapTablePropertiesCollection(std::move(props));
        }
      });
  return result;
}

extern "C" size_t rust_rocksdb_table_properties_collection_len(
    const rust_rocksdb_table_properties_collection_t* collection) {
  if (collection == nullptr) {
    return 0;
  }
  return collection->entries.size();
}

extern "C" const char* rust_rocksdb_table_properties_collection_name_at(
    const rust_rocksdb_table_properties_collection_t* collection, size_t index,
    size_t* name_len) {
  if (name_len != nullptr) {
    *name_len = 0;
  }
  if (collection == nullptr || index >= collection->entries.size()) {
    return nullptr;
  }
  const std::string& name = collection->entries[index].first;
  if (name_len != nullptr) {
    *name_len = name.size();
  }
  return name.data();
}

extern "C" const rocksdb_table_properties_t*
rust_rocksdb_table_properties_collection_properties_at(
    const rust_rocksdb_table_properties_collection_t* collection, size_t index) {
  if (collection == nullptr || index >= collection->entries.size()) {
    return nullptr;
  }
  return reinterpret_cast<const rocksdb_table_properties_t*>(
      collection->entries[index].second.get());
}

extern "C" void rust_rocksdb_table_properties_collection_destroy(
    rust_rocksdb_table_properties_collection_t* collection) {
  delete collection;
}
