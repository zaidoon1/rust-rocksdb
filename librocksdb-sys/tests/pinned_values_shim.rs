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

//! `rust_rocksdb_batched_multi_get_pinned_values` as a C caller sees it.
//!
//! rust-rocksdb zeroes the results array before every call, so its tests
//! cannot tell whether the shim does. A C caller may pass whatever its stack
//! held, and the header promises that every result is overwritten.

use std::ffi::CString;
use std::ptr;
use std::slice;

use rust_librocksdb_sys::*;

fn slice_of(bytes: &[u8]) -> rocksdb_slice_t {
    rocksdb_slice_t {
        data: bytes.as_ptr().cast(),
        size: bytes.len(),
    }
}

#[test]
fn pinned_values_overwrite_every_result_the_caller_passes() {
    let dir = std::env::temp_dir().join(format!(
        "rust-librocksdb-sys-pinned-values-{}",
        uuid::Uuid::new_v4()
    ));
    let path = CString::new(dir.to_str().unwrap()).unwrap();
    unsafe {
        let options = rocksdb_options_create();
        rocksdb_options_set_create_if_missing(options, 1);
        let mut err = ptr::null_mut();
        let db = rocksdb_open(options, path.as_ptr(), &mut err);
        assert!(err.is_null(), "open failed");
        let write_options = rocksdb_writeoptions_create();
        rocksdb_put(
            db,
            write_options,
            b"a".as_ptr().cast(),
            1,
            b"1".as_ptr().cast(),
            1,
            &mut err,
        );
        assert!(err.is_null(), "put failed");
        let read_options = rocksdb_readoptions_create();

        // Neither slot is a real value or error; touching either would crash.
        let stale = rust_rocksdb_pinned_result_t {
            value: ptr::dangling_mut(),
            data: b"stale".as_ptr().cast(),
            size: 5,
            error: ptr::dangling_mut(),
        };
        let keys = [slice_of(b"a"), slice_of(b"missing")];
        let mut results = [stale; 2];
        let filled = rust_rocksdb_batched_multi_get_pinned_values(
            db,
            read_options,
            ptr::null_mut(),
            keys.len(),
            keys.as_ptr(),
            0,
            results.as_mut_ptr(),
            &mut err,
        );
        assert!(err.is_null(), "the read failed as a whole");
        assert_eq!(filled, 1, "a read that filled every result reports it");

        let [found, missing] = results;
        assert!(
            missing.value.is_null()
                && missing.data.is_null()
                && missing.size == 0
                && missing.error.is_null(),
            "a missing key's result must be zeroed, not left as the caller passed it"
        );
        assert!(found.error.is_null());
        assert!(!found.value.is_null());
        assert_eq!(
            slice::from_raw_parts(found.data.cast::<u8>(), found.size),
            b"1"
        );
        rust_rocksdb_pinned_value_destroy(found.value);

        rocksdb_readoptions_destroy(read_options);
        rocksdb_writeoptions_destroy(write_options);
        rocksdb_close(db);
        rocksdb_destroy_db(options, path.as_ptr(), &mut err);
        assert!(err.is_null(), "destroy failed");
        rocksdb_options_destroy(options);
    }
    let _ = std::fs::remove_dir_all(dir);
}
