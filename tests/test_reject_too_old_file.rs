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

//! `reject_too_old_file` on ingestion and import, added in RocksDB 11.14.
//!
//! Under leveled compaction a file is too old once its age exceeds
//! `periodic_compaction_seconds`. RocksDB counts the age in whole seconds from
//! the `file_creation_time` stamped when the file was finished
//! (`CheckExternalFileNotTooOld` in `external_sst_file_ingestion_job.cc`), so
//! after sleeping a little over two seconds a file is at least two seconds
//! old, more than the one-second limit used here.

mod util;

use std::path::Path;
use std::time::Duration;

use rust_rocksdb::checkpoint::Checkpoint;
use rust_rocksdb::{
    DB, DBWithThreadMode, ErrorKind, ImportColumnFamilyOptions, IngestExternalFileOptions,
    MultiThreaded, Options, SstFileWriter,
};

/// Multi-threaded, so creating column families takes `&self` whichever thread
/// mode the `multi-threaded-cf` feature picks for `DB`.
type MtDB = DBWithThreadMode<MultiThreaded>;
use util::DBPath;

const MAX_AGE_SECS: u64 = 1;
const OLDER_THAN_MAX_AGE: Duration = Duration::from_millis(2100);

fn write_sst(path: &Path, key: &[u8], value: &[u8]) {
    let opts = Options::default();
    let mut writer = SstFileWriter::create(&opts);
    writer.open(path).unwrap();
    writer.put(key, value).unwrap();
    writer.finish().unwrap();
}

fn options_with_max_age() -> Options {
    let mut opts = Options::default();
    opts.create_if_missing(true);
    opts.set_periodic_compaction_seconds(MAX_AGE_SECS);
    opts
}

fn rejecting_ingestion() -> IngestExternalFileOptions {
    let mut opts = IngestExternalFileOptions::default();
    opts.set_reject_too_old_file(true);
    opts
}

#[test]
fn ingestion_rejects_only_files_older_than_periodic_compaction_seconds() {
    let dir = tempfile::Builder::new()
        .prefix("_rust_rocksdb_reject_too_old_ingest_files")
        .tempdir()
        .unwrap();
    let old = dir.path().join("old.sst");
    write_sst(&old, b"old", b"v-old");
    std::thread::sleep(OLDER_THAN_MAX_AGE);

    let path = DBPath::new("_rust_rocksdb_reject_too_old_ingest");
    let db = DB::open(&options_with_max_age(), &path).unwrap();

    let err = db
        .ingest_external_file_opts(&rejecting_ingestion(), vec![&old])
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidArgument, "{err}");
    assert!(err.to_string().contains("reject_too_old_file"), "{err}");
    assert_eq!(db.get(b"old").unwrap(), None, "nothing should be ingested");

    // A file younger than the limit goes in with the option on. It is written
    // just before its ingestion: whole-second ages mean anything slow between
    // the two, such as opening the DB on a loaded runner, could age it past
    // the one-second limit.
    let fresh = dir.path().join("fresh.sst");
    write_sst(&fresh, b"fresh", b"v-fresh");
    db.ingest_external_file_opts(&rejecting_ingestion(), vec![&fresh])
        .unwrap();
    assert_eq!(db.get(b"fresh").unwrap(), Some(b"v-fresh".to_vec()));

    // And the old file goes in with the option off, its default.
    let default_opts = IngestExternalFileOptions::default();
    assert!(!default_opts.get_reject_too_old_file());
    db.ingest_external_file_opts(&default_opts, vec![&old])
        .unwrap();
    assert_eq!(db.get(b"old").unwrap(), Some(b"v-old".to_vec()));
}

#[test]
fn import_rejects_files_older_than_periodic_compaction_seconds() {
    let source_path = DBPath::new("_rust_rocksdb_reject_too_old_import_source");
    let source = MtDB::open(&options_with_max_age(), &source_path).unwrap();
    source
        .create_cf("exported", &options_with_max_age())
        .unwrap();
    let cf = source.cf_handle("exported").unwrap();
    source.put_cf(&cf, b"k", b"v").unwrap();
    source.flush_cf(&cf).unwrap();

    let export_path = DBPath::new("_rust_rocksdb_reject_too_old_import_export");
    let metadata = Checkpoint::new(&source)
        .unwrap()
        .export_column_family(&cf, &export_path)
        .unwrap();
    std::thread::sleep(OLDER_THAN_MAX_AGE);

    let dest_path = DBPath::new("_rust_rocksdb_reject_too_old_import_dest");
    let dest = MtDB::open(&options_with_max_age(), &dest_path).unwrap();

    let mut rejecting = ImportColumnFamilyOptions::default();
    rejecting.set_reject_too_old_file(true);
    let err = dest
        .create_column_family_with_import(
            &options_with_max_age(),
            "rejected",
            &rejecting,
            &metadata,
        )
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidArgument, "{err}");
    assert!(err.to_string().contains("reject_too_old_file"), "{err}");
    assert!(
        dest.cf_handle("rejected").is_none(),
        "a rejected import should not leave the column family behind"
    );

    // The same files import with the option off, its default.
    let default_opts = ImportColumnFamilyOptions::default();
    assert!(!default_opts.get_reject_too_old_file());
    dest.create_column_family_with_import(
        &options_with_max_age(),
        "imported",
        &default_opts,
        &metadata,
    )
    .unwrap();
    let cf = dest.cf_handle("imported").unwrap();
    assert_eq!(dest.get_cf(&cf, b"k").unwrap(), Some(b"v".to_vec()));
}
