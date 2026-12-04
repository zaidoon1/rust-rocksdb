mod util;

use rust_rocksdb::{
    ColumnFamilyDescriptor, DB, DBWithThreadMode, FlushOptions, MultiThreaded, Options,
    event_listener::*,
};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::*;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use util::DBPath;

#[derive(Default, Clone)]
struct EventCounter {
    flush: Arc<AtomicUsize>,
    compaction: Arc<AtomicUsize>,
    ingestion: Arc<AtomicUsize>,
    input_records: Arc<AtomicUsize>,
    output_records: Arc<AtomicUsize>,
    input_bytes: Arc<AtomicUsize>,
    output_bytes: Arc<AtomicUsize>,
    manual_compaction: Arc<AtomicUsize>,
    manual_flush: Arc<AtomicUsize>,
}

impl EventListener for EventCounter {
    fn on_memtable_sealed(&self, info: &MemTableInfo) {
        assert!(!info.cf_name().unwrap().is_empty());
    }

    fn on_flush_begin(&self, info: &FlushJobInfo) {
        assert!(!info.cf_name().unwrap().is_empty());
        // https://github.com/facebook/rocksdb/issues/11568#issuecomment-1614995815
        assert_eq!(info.smallest_seqno(), 72057594037927935); // default value
        assert_eq!(info.largest_seqno(), 0); // default value
    }

    fn on_flush_completed(&self, info: &FlushJobInfo) {
        assert!(!info.cf_name().unwrap().is_empty());
        self.flush.fetch_add(1, Ordering::SeqCst);
        assert_ne!(info.largest_seqno(), 0);
        assert!(info.smallest_seqno() <= info.largest_seqno());

        assert!(info.job_id() > 0);
        assert_ne!(info.thread_id(), 0);
        assert_eq!(info.cf_id(), 0, "default column family");
        assert_ne!(info.file_number(), 0);
        // This test never enables blob files.
        assert_eq!(info.oldest_blob_file_number(), 0);
        assert_eq!(info.blob_file_addition_infos_count(), 0);

        if info.flush_reason() == DBFlushReason::KManualFlush {
            self.manual_flush.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn on_compaction_completed(&self, info: &CompactionJobInfo) {
        info.status().unwrap();
        assert!(!info.cf_name().unwrap().is_empty());
        let input_file_count = info.input_file_count();
        assert_ne!(input_file_count, 0);
        assert_eq!(info.num_input_files_at_output_level(), 0);

        let output_file_count = info.output_file_count();
        assert_ne!(output_file_count, 0);

        assert_ne!(info.elapsed_micros(), 0);
        assert_eq!(info.num_corrupt_keys(), 0);
        assert!(info.output_level() >= 0);

        assert!(info.job_id() > 0);
        assert_ne!(info.thread_id(), 0);
        assert_eq!(info.cf_id(), 0, "default column family");
        assert!(!info.aborted(), "status() already succeeded");
        // input_files_count walks the file list, num_input_files comes from the
        // compaction stats; they describe the same set.
        assert_eq!(info.num_input_files(), input_file_count);
        // Listener callbacks get a fully populated job info, unlike `compact_files`.
        assert!(info.num_l0_files().expect("set for listener callbacks") >= 0);
        assert_eq!(info.input_file_infos_count(), input_file_count);
        assert_eq!(info.output_file_infos_count(), output_file_count);
        assert!(info.table_properties_count() > 0);
        // This test never enables blob files.
        assert_eq!(info.blob_file_addition_infos_count(), 0);
        assert_eq!(info.blob_file_garbage_infos_count(), 0);

        self.compaction.fetch_add(1, Ordering::SeqCst);
        self.input_records
            .fetch_add(info.input_records() as usize, Ordering::SeqCst);
        self.output_records
            .fetch_add(info.output_records() as usize, Ordering::SeqCst);
        self.input_bytes
            .fetch_add(info.total_input_bytes() as usize, Ordering::SeqCst);
        self.output_bytes
            .fetch_add(info.total_output_bytes() as usize, Ordering::SeqCst);

        if info.compaction_reason() == DBCompactionReason::KManualCompaction {
            self.manual_compaction.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn on_external_file_ingested(&self, info: &IngestionInfo) {
        assert!(!info.cf_name().unwrap().is_empty());
        // Ingesting into a non-empty DB assigns the file a real sequence number.
        assert_ne!(info.global_seqno(), 0);
        self.ingestion.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Default, Clone)]
struct StallEventCounter {
    flush: Arc<AtomicUsize>,
    stall_conditions_changed_num: Arc<AtomicUsize>,
    triggered_writes_slowdown: Arc<AtomicUsize>,
    triggered_writes_stop: Arc<AtomicUsize>,
    stall_change_from_normal_to_other: Arc<AtomicUsize>,
}

impl EventListener for StallEventCounter {
    fn on_flush_completed(&self, info: &FlushJobInfo) {
        assert!(!info.cf_name().unwrap().is_empty());
        self.flush.fetch_add(1, Ordering::SeqCst);
        self.triggered_writes_slowdown
            .fetch_add(info.triggered_writes_slowdown() as usize, Ordering::SeqCst);
        self.triggered_writes_stop
            .fetch_add(info.triggered_writes_stop() as usize, Ordering::SeqCst);
    }

    fn on_stall_conditions_changed(&self, info: &WriteStallInfo) {
        assert!(info.cf_name() == Some("test_cf".as_bytes().to_vec()));
        self.stall_conditions_changed_num
            .fetch_add(1, Ordering::SeqCst);
        if info.prev() == DBWriteStallCondition::KNormal
            && info.cur() != DBWriteStallCondition::KNormal
        {
            self.stall_change_from_normal_to_other
                .fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[derive(Default, Clone)]
struct BackgroundErrorCounter {
    background_error: Arc<AtomicUsize>,
}

impl EventListener for BackgroundErrorCounter {
    fn on_background_error(&self, _: DBBackgroundErrorReason, _: MutableStatus) {
        self.background_error.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn test_event_listener_stall_conditions_changed() {
    let path = DBPath::new("_rust_rocksdb_event_listener_stall_conditions");

    let mut opts = Options::default();
    let counter = StallEventCounter::default();
    opts.add_event_listener(counter.clone());
    opts.create_if_missing(true);
    let mut cf_opts = Options::default();
    cf_opts.set_level_zero_slowdown_writes_trigger(1);
    cf_opts.set_level_zero_stop_writes_trigger(1);
    cf_opts.set_level_zero_file_num_compaction_trigger(1);

    #[cfg(feature = "multi-threaded-cf")]
    let db = DB::open(&opts, &path).unwrap();
    #[cfg(not(feature = "multi-threaded-cf"))]
    let mut db = DB::open(&opts, &path).unwrap();
    db.create_cf("test_cf", &cf_opts).unwrap();

    let test_cf = db.cf_handle("test_cf").unwrap();
    for i in 1..5 {
        db.put_cf(
            &test_cf,
            format!("{i:04}").as_bytes(),
            format!("{i:04}").as_bytes(),
        )
        .unwrap();
        let mut fopts = FlushOptions::default();
        fopts.set_wait(true);
        db.flush_cf_opt(&test_cf, &fopts).unwrap();
    }

    let flush_cnt = counter.flush.load(Ordering::SeqCst);
    assert_ne!(flush_cnt, 0);
    let stall_conditions_changed_num = counter.stall_conditions_changed_num.load(Ordering::SeqCst);
    let triggered_writes_slowdown = counter.triggered_writes_slowdown.load(Ordering::SeqCst);
    let triggered_writes_stop = counter.triggered_writes_stop.load(Ordering::SeqCst);
    let stall_change_from_normal_to_other = counter
        .stall_change_from_normal_to_other
        .load(Ordering::SeqCst);
    assert_ne!(stall_conditions_changed_num, 0);
    assert_ne!(triggered_writes_slowdown, 0);
    assert_ne!(triggered_writes_stop, 0);
    assert_ne!(stall_change_from_normal_to_other, 0);
}

#[test]
fn test_event_listener_basic() {
    let path = DBPath::new("_rust_rocksdb_event_listener_flush");

    let mut opts = Options::default();
    let counter = EventCounter::default();
    opts.add_event_listener(counter.clone());
    opts.create_if_missing(true);
    let db = DB::open(&opts, &path).unwrap();
    for i in 1..8000 {
        db.put(format!("{i:04}").as_bytes(), format!("{i:04}").as_bytes())
            .unwrap();
    }
    let mut fopts = FlushOptions::default();
    fopts.set_wait(true);
    // Without this, `flush_opt` may return before `on_flush_completed` has run.
    fopts.set_listener_wait(true);
    db.flush_opt(&fopts).unwrap();
    assert_ne!(counter.flush.load(Ordering::SeqCst), 0);
    assert_eq!(counter.manual_flush.load(Ordering::SeqCst), 1);

    for i in 1..8000 {
        db.put(format!("{i:04}").as_bytes(), format!("{i:04}").as_bytes())
            .unwrap();
    }
    db.flush_opt(&fopts).unwrap();
    let flush_cnt = counter.flush.load(Ordering::SeqCst);
    assert_ne!(flush_cnt, 0);
    assert_eq!(counter.compaction.load(Ordering::SeqCst), 0);
    db.compact_range(None::<&[u8]>, None::<&[u8]>);
    assert_eq!(counter.flush.load(Ordering::SeqCst), flush_cnt);
    assert_eq!(counter.manual_flush.load(Ordering::SeqCst), 2);
    assert_ne!(counter.compaction.load(Ordering::SeqCst), 0);
    drop(db);
    assert!(
        counter.input_records.load(Ordering::SeqCst)
            > counter.output_records.load(Ordering::SeqCst)
    );
    assert!(
        counter.input_bytes.load(Ordering::SeqCst) > counter.output_bytes.load(Ordering::SeqCst)
    );
    assert_eq!(counter.manual_compaction.load(Ordering::SeqCst), 1);
}

#[test]
fn test_event_listener_background_error() {
    let path = DBPath::new("_rust_rocksdb_event_listener_background_error");

    let mut opts = Options::default();
    let counter = BackgroundErrorCounter::default();
    opts.add_event_listener(counter.clone());
    opts.create_if_missing(true);
    let db = DB::open(&opts, &path).unwrap();

    let mut fopts = FlushOptions::default();
    fopts.set_wait(true);
    for i in 1..10 {
        db.put(format!("{i:04}").as_bytes(), b"value").unwrap();
        db.flush_opt(&fopts).unwrap();
    }
    assert_eq!(counter.background_error.load(Ordering::SeqCst), 0);
}

#[test]
fn test_background_error_reason_async_file_open() {
    assert_eq!(
        DBBackgroundErrorReason::from(7),
        DBBackgroundErrorReason::KAsyncFileOpen
    );
}

#[derive(Clone)]
struct BackgroundErrorCleaner {
    count: Arc<AtomicUsize>,
    severity: Arc<AtomicUsize>,
    recovery_begin: Arc<AtomicUsize>,
    recovery_end: Arc<AtomicUsize>,
}

impl Default for BackgroundErrorCleaner {
    fn default() -> Self {
        Self {
            count: Arc::new(AtomicUsize::new(0)),
            severity: Arc::new(AtomicUsize::new(StatusSeverity::KUnknown as usize)),
            recovery_begin: Arc::new(AtomicUsize::new(0)),
            recovery_end: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl EventListener for BackgroundErrorCleaner {
    fn on_background_error(&self, _: DBBackgroundErrorReason, s: MutableStatus) {
        assert!(s.result().is_err());
        self.severity.store(s.severity() as usize, Ordering::SeqCst);
        s.reset();
        assert_eq!(s.severity(), StatusSeverity::KNoError);
        self.count.fetch_add(1, Ordering::SeqCst);
    }

    fn on_error_recovery_begin(
        &self,
        _: DBBackgroundErrorReason,
        status: &BackgroundErrorStatus,
        auto_recovery: &mut bool,
    ) {
        assert!(status.result().is_err());
        assert_ne!(status.severity(), StatusSeverity::KNoError);
        *auto_recovery = true;
        self.recovery_begin.fetch_add(1, Ordering::SeqCst);
    }

    fn on_error_recovery_end(&self, info: &BackgroundErrorRecoveryInfo) {
        assert!(info.old_bg_error().result().is_err());
        assert_ne!(info.old_bg_error().severity(), StatusSeverity::KNoError);
        self.recovery_end.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn test_event_listener_status_reset() {
    let path = DBPath::new("_rust_rocksdb_event_listener_background_error");

    let mut opts = Options::default();
    let cleaner = BackgroundErrorCleaner::default();
    let counter = cleaner.count.clone();
    let severity = cleaner.severity.clone();
    opts.add_event_listener(cleaner.clone());
    opts.create_if_missing(true);
    let db = DB::open(&opts, &path).unwrap();

    for i in 1..5 {
        db.put(format!("{i:04}").as_bytes(), b"value").unwrap();
    }
    let mut fopts = FlushOptions::default();
    fopts.set_wait(true);
    db.flush_opt(&fopts).unwrap();

    corrupt_sst_file(&db, &path);

    for i in 1..5 {
        db.put(format!("{i:04}").as_bytes(), b"value").unwrap();
    }

    db.compact_range(None::<&[u8]>, None::<&[u8]>);

    db.flush_opt(&fopts).unwrap();
    assert_eq!(counter.load(Ordering::SeqCst), 1);
    assert!(
        StatusSeverity::from(severity.load(Ordering::SeqCst) as u8) >= StatusSeverity::KHardError
    );
}

fn corrupt_sst_file<P: AsRef<Path>>(db: &DB, path: P) {
    let files = db.live_files().unwrap();
    let mut file_name = files.first().unwrap().name.clone();
    file_name.remove(0);

    let sst_path = path.as_ref().to_path_buf().join(file_name);

    let mut file = std::fs::File::create(sst_path).unwrap();
    file.write_all(b"sad").unwrap();
    file.sync_all().unwrap();
}

/// Records which column families' flushes have been reported, after holding
/// the default column family's report back for a while.
#[derive(Clone, Default)]
struct SlowDefaultFlushListener {
    default_entered: Arc<AtomicBool>,
    reported: Arc<Mutex<Vec<String>>>,
}

impl EventListener for SlowDefaultFlushListener {
    fn on_flush_completed(&self, info: &FlushJobInfo) {
        let cf = String::from_utf8_lossy(&info.cf_name().unwrap_or_default()).into_owned();
        if cf == "default" {
            self.default_entered.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(300));
        }
        self.reported.lock().unwrap().push(cf);
    }
}

#[test]
fn flush_with_listener_wait_returns_after_on_flush_completed() {
    // `Flush(wait=true)` alone can return as soon as the flush result is
    // committed (options.h). It then waits on a condition variable that any
    // background job signals, so a flush of another column family finishing
    // while the default one's listener runs wakes it early. With
    // `listener_wait`, it also waits for this flush's listener.
    let path = DBPath::new("_rust_rocksdb_flush_listener_wait");
    let listener = SlowDefaultFlushListener::default();
    let mut opts = Options::default();
    opts.create_if_missing(true);
    opts.create_missing_column_families(true);
    // Enough threads to run the second flush during the first one's listener.
    opts.set_max_background_jobs(8);
    opts.add_event_listener(listener.clone());
    let db = DBWithThreadMode::<MultiThreaded>::open_cf_descriptors(
        &opts,
        &path,
        [
            ColumnFamilyDescriptor::new("default", Options::default()),
            ColumnFamilyDescriptor::new("other", Options::default()),
        ],
    )
    .unwrap();
    let other = db.cf_handle("other").unwrap();
    db.put(b"k", b"v").unwrap();
    db.put_cf(&other, b"k", b"v").unwrap();

    let mut fopts = FlushOptions::default();
    fopts.set_listener_wait(true);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            // Bounded, so a listener that never runs fails the assertion
            // below instead of hanging the test.
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !listener.default_entered.load(Ordering::SeqCst)
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            db.flush_cf(&other).unwrap();
        });
        db.flush_opt(&fopts).unwrap();
        assert!(
            listener
                .reported
                .lock()
                .unwrap()
                .contains(&"default".to_owned()),
            "flush returned before its listener reported"
        );
    });
}
