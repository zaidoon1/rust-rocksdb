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

//! What `DB` and `TransactionDB` share for their batched pinned reads: turning
//! keys into `rocksdb_slice_t`s and taking ownership of what the shims return.
//!
//! A batch of up to [`INLINE`] keys keeps its key slices, and for the per-key
//! form its results, on the stack. Keys taken by value are held there too when
//! `INLINE` of them fit in [`INLINE_OWNED_KEY_BYTES`]. The only heap allocation
//! Rust makes for such a batch is the `Vec` it returns.

use std::mem::{MaybeUninit, size_of};
use std::{ptr, slice};

use libc::{c_char, c_uchar};

use crate::{DBPinnableBatch, DBPinnableSlice, Error, ffi, ffi_util::convert_rocksdb_error};

/// The largest batch that needs no heap allocation for its key slices or
/// per-key results. It is RocksDB's `MultiGetContext::MAX_BATCH_SIZE`, the
/// batch its own MultiGet keeps its per-key state on the stack for.
const INLINE: usize = 32;

/// Keys taken by value stay on the stack only if `INLINE` of them fit in this
/// many bytes, so a large key type does not make every call reserve that much
/// stack. `Vec<u8>`, `String`, `Box<[u8]>` and `[u8; 32]` all fit.
const INLINE_OWNED_KEY_BYTES: usize = 1024;

#[inline]
fn slice_of(key: &[u8]) -> ffi::rocksdb_slice_t {
    ffi::rocksdb_slice_t {
        data: key.as_ptr().cast::<c_char>(),
        size: key.len(),
    }
}

/// Calls `f` with every key borrowed as a `rocksdb_slice_t`.
pub(crate) fn with_key_slices<'k, R>(
    keys: impl IntoIterator<Item = &'k [u8]>,
    f: impl FnOnce(&[ffi::rocksdb_slice_t]) -> R,
) -> R {
    let mut keys = keys.into_iter();
    if keys.size_hint().0 > INLINE {
        let heap: Vec<_> = keys.map(slice_of).collect();
        return f(&heap);
    }
    let mut inline = [MaybeUninit::<ffi::rocksdb_slice_t>::uninit(); INLINE];
    let mut len = 0;
    while len < INLINE {
        let Some(key) = keys.next() else {
            break;
        };
        inline[len].write(slice_of(key));
        len += 1;
    }
    // SAFETY: the first `len` slots were written above.
    let filled = unsafe { slice::from_raw_parts(inline.as_ptr().cast(), len) };
    // An iterator that has returned `None` is not asked again.
    let next = if len == INLINE { keys.next() } else { None };
    let Some(next) = next else {
        return f(filled);
    };
    let mut heap = Vec::with_capacity(INLINE + 1 + keys.size_hint().0);
    heap.extend_from_slice(filled);
    heap.push(slice_of(next));
    heap.extend(keys.map(slice_of));
    f(&heap)
}

/// Up to `INLINE` keys taken by value, dropped with this.
struct InlineKeys<K> {
    keys: [MaybeUninit<K>; INLINE],
    len: usize,
}

impl<K> InlineKeys<K> {
    fn new() -> Self {
        Self {
            keys: [const { MaybeUninit::uninit() }; INLINE],
            len: 0,
        }
    }

    fn as_slice(&self) -> &[K] {
        // SAFETY: the first `len` slots hold keys.
        unsafe { slice::from_raw_parts(self.keys.as_ptr().cast(), self.len) }
    }

    /// Moves every key, in order, to the end of `all`.
    fn move_into(mut self, all: &mut Vec<K>) {
        all.reserve(self.len);
        // SAFETY: `all` has room for `len` more, and the keys are forgotten
        // here as `all` takes them, so each is dropped once.
        unsafe {
            ptr::copy_nonoverlapping(
                self.keys.as_ptr().cast::<K>(),
                all.as_mut_ptr().add(all.len()),
                self.len,
            );
            all.set_len(all.len() + self.len);
        }
        self.len = 0;
    }
}

impl<K> Drop for InlineKeys<K> {
    fn drop(&mut self) {
        // SAFETY: the first `len` slots hold keys nothing else owns.
        unsafe {
            ptr::drop_in_place(ptr::slice_from_raw_parts_mut(
                self.keys.as_mut_ptr().cast::<K>(),
                self.len,
            ));
        }
    }
}

/// [`with_key_slices`] for keys taken by value, which have to be held
/// somewhere until `f` returns.
pub(crate) fn with_owned_key_slices<K: AsRef<[u8]>, R>(
    keys: impl IntoIterator<Item = K>,
    f: impl FnOnce(&[ffi::rocksdb_slice_t]) -> R,
) -> R {
    let keys = keys.into_iter();
    if size_of::<K>() > INLINE_OWNED_KEY_BYTES / INLINE || keys.size_hint().0 > INLINE {
        let held: Vec<K> = keys.collect();
        return with_key_slices(held.iter().map(AsRef::as_ref), f);
    }
    // In a function of its own because an unoptimized build gives every local
    // of a function room in its frame, whichever branch runs. Here the inline
    // batch would take that room before the check above sent a large key type
    // to the heap.
    with_inline_owned_key_slices(keys, f)
}

/// [`with_owned_key_slices`] for a key type that `INLINE` keys of fit in
/// `INLINE_OWNED_KEY_BYTES`.
fn with_inline_owned_key_slices<K: AsRef<[u8]>, R>(
    mut keys: impl Iterator<Item = K>,
    f: impl FnOnce(&[ffi::rocksdb_slice_t]) -> R,
) -> R {
    let mut inline = InlineKeys::new();
    while inline.len < INLINE {
        let Some(key) = keys.next() else {
            break;
        };
        inline.keys[inline.len].write(key);
        inline.len += 1;
    }
    let next = if inline.len == INLINE {
        keys.next()
    } else {
        None
    };
    let Some(next) = next else {
        return with_key_slices(inline.as_slice().iter().map(AsRef::as_ref), f);
    };
    let mut held = Vec::with_capacity(INLINE + 1 + keys.size_hint().0);
    inline.move_into(&mut held);
    held.push(next);
    held.extend(keys);
    // More than `INLINE` keys, so the slices go straight to the heap too.
    with_key_slices(held.iter().map(AsRef::as_ref), f)
}

/// Runs one per-key pinned read of `num_keys` keys and takes ownership of
/// every value and error it returns. `read(results, errptr)` calls a
/// `*_batched_multi_get_pinned_values` shim and returns its status, and
/// `shim` names it in the error for a failure with no message.
///
/// A failure of the whole read becomes that error for every key.
pub(crate) fn pinned_values<'a>(
    num_keys: usize,
    shim: &str,
    read: impl FnOnce(*mut ffi::rust_rocksdb_pinned_result_t, *mut *mut c_char) -> c_uchar,
) -> Vec<Result<Option<DBPinnableSlice<'a>>, Error>> {
    if num_keys == 0 {
        return Vec::new();
    }
    let mut inline = [MaybeUninit::<ffi::rust_rocksdb_pinned_result_t>::uninit(); INLINE];
    let mut heap: Vec<ffi::rust_rocksdb_pinned_result_t> = Vec::new();
    let results = if num_keys <= INLINE {
        inline.as_mut_ptr().cast()
    } else {
        heap.reserve_exact(num_keys);
        heap.as_mut_ptr()
    };
    let mut err = ptr::null_mut();
    let filled = read(results, &raw mut err);
    if filled == 0 || !err.is_null() {
        // The shim released every result before reporting this. Without a
        // message they would all read as not found.
        let error = if err.is_null() {
            Error::new(format!("{shim} failed and had no memory left to say why"))
        } else {
            convert_rocksdb_error(err)
        };
        return (0..num_keys).map(|_| Err(error.clone())).collect();
    }
    // SAFETY: a shim that reports success has written every one of the
    // `num_keys` results (c_api_extensions.h), and `results` has room for
    // that many.
    let results = unsafe { slice::from_raw_parts(results, num_keys) };
    results
        .iter()
        // SAFETY: each result is the shim's, handed over exactly once.
        .map(|result| unsafe { take_pinned_result(result) })
        .collect()
}

/// # Safety
///
/// `result` must come from a `*_batched_multi_get_pinned_values` shim, and
/// nothing else may take ownership of its value or error.
unsafe fn take_pinned_result<'a>(
    result: &ffi::rust_rocksdb_pinned_result_t,
) -> Result<Option<DBPinnableSlice<'a>>, Error> {
    if !result.error.is_null() {
        if !result.value.is_null() {
            // The shim never sets both; release the value rather than leak it.
            unsafe { ffi::rust_rocksdb_pinned_value_destroy(result.value) };
        }
        return Err(convert_rocksdb_error(result.error));
    }
    if result.value.is_null() {
        return Ok(None);
    }
    // SAFETY: the shim hands over `value`, and `data`/`size` describe its bytes.
    Ok(Some(unsafe {
        DBPinnableSlice::from_shim(result.value, result.data.cast::<u8>(), result.size)
    }))
}

/// Runs one batch read of `num_keys` keys. `create(errptr)` calls a
/// `*_batched_multi_get_pinned` shim, and `shim` names it in the error for a
/// null batch with no message. An empty batch never reaches RocksDB.
pub(crate) fn pinnable_batch<'a>(
    num_keys: usize,
    shim: &str,
    create: impl FnOnce(*mut *mut c_char) -> *mut ffi::rust_rocksdb_pinnable_batch_t,
) -> Result<DBPinnableBatch<'a>, Error> {
    if num_keys == 0 {
        return Ok(DBPinnableBatch::empty());
    }
    let mut err = ptr::null_mut();
    let batch = create(&raw mut err);
    if !err.is_null() {
        // The shims return null with every error; free a batch anyway rather
        // than leak it.
        if !batch.is_null() {
            unsafe { ffi::rust_rocksdb_pinnable_batch_destroy(batch) };
        }
        return Err(convert_rocksdb_error(err));
    }
    if batch.is_null() {
        // A null batch with no error means the shim could not even allocate
        // the message.
        return Err(Error::new(format!("{shim} returned no batch")));
    }
    // SAFETY: the shim returns a uniquely owned batch.
    Ok(unsafe { DBPinnableBatch::from_c(batch) })
}

#[cfg(test)]
mod tests {
    use super::*;

    const EMPTY_RESULT: ffi::rust_rocksdb_pinned_result_t = ffi::rust_rocksdb_pinned_result_t {
        value: ptr::null_mut(),
        data: ptr::null(),
        size: 0,
        error: ptr::null_mut(),
    };

    fn addresses(slices: &[ffi::rocksdb_slice_t]) -> Vec<(usize, usize)> {
        slices
            .iter()
            .map(|slice| (slice.data as usize, slice.size))
            .collect()
    }

    /// Every batch size either side of the inline limit.
    const COUNTS: [usize; 7] = [
        0,
        1,
        INLINE - 1,
        INLINE,
        INLINE + 1,
        2 * INLINE,
        3 * INLINE + 2,
    ];

    fn contents(slices: &[ffi::rocksdb_slice_t]) -> Vec<Vec<u8>> {
        slices
            .iter()
            .map(|slice| unsafe {
                std::slice::from_raw_parts(slice.data.cast::<u8>(), slice.size).to_vec()
            })
            .collect()
    }

    #[test]
    fn key_slices_borrow_every_key_in_order_on_either_side_of_inline() {
        for count in COUNTS {
            let keys: Vec<Vec<u8>> = (0..count).map(|i| vec![b'k'; i + 1]).collect();
            let expected: Vec<(usize, usize)> = keys
                .iter()
                .map(|key| (key.as_ptr() as usize, key.len()))
                .collect();

            // A known length goes straight to the heap past `INLINE`; an
            // unknown one fills the stack first and then spills.
            let borrowed = with_key_slices(keys.iter().map(Vec::as_slice), addresses);
            assert_eq!(borrowed, expected, "borrowed, {count} keys, known length");
            let borrowed =
                with_key_slices(keys.iter().map(Vec::as_slice).filter(|_| true), addresses);
            assert_eq!(borrowed, expected, "borrowed, {count} keys, unknown length");

            // Owned keys move, so compare contents rather than addresses.
            let owned = with_owned_key_slices(keys.clone(), contents);
            assert_eq!(owned, keys, "owned, {count} keys, known length");
            let owned = with_owned_key_slices(keys.clone().into_iter().filter(|_| true), contents);
            assert_eq!(owned, keys, "owned, {count} keys, unknown length");
        }
    }

    #[test]
    fn keys_too_large_for_the_stack_are_held_on_the_heap() {
        // 32 of these take 2 KiB, over `INLINE_OWNED_KEY_BYTES`.
        #[derive(Clone)]
        struct LargeKey([u8; 64]);
        impl AsRef<[u8]> for LargeKey {
            fn as_ref(&self) -> &[u8] {
                &self.0
            }
        }
        assert!(size_of::<LargeKey>() * INLINE > INLINE_OWNED_KEY_BYTES);
        for count in COUNTS {
            let keys: Vec<LargeKey> = (0..count).map(|i| LargeKey([i as u8; 64])).collect();
            let expected: Vec<Vec<u8>> = keys.iter().map(|key| key.0.to_vec()).collect();
            let owned = with_owned_key_slices(keys.clone().into_iter().filter(|_| true), contents);
            assert_eq!(owned, expected, "{count} large keys");
        }
    }

    /// The stack pointer. Addresses of locals won't do: AddressSanitizer
    /// can move them to a stack of its own on the heap. Only where pointers
    /// are 64-bit: x32 and arm64 ILP32 would put the 64-bit register in a
    /// 32-bit `usize`, which rustc warns about.
    #[cfg(all(
        target_pointer_width = "64",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    fn stack_pointer() -> usize {
        let sp: usize;
        // SAFETY: copies the stack pointer into a register, nothing more.
        #[cfg(target_arch = "x86_64")]
        unsafe {
            std::arch::asm!("mov {}, rsp", out(reg) sp, options(nomem, nostack, preserves_flags));
        }
        // SAFETY: as above.
        #[cfg(target_arch = "aarch64")]
        unsafe {
            std::arch::asm!("mov {}, sp", out(reg) sp, options(nomem, nostack, preserves_flags));
        }
        sp
    }

    /// `with_owned_key_slices` sends a key type too large for the stack to the
    /// heap, and has to keep it off the stack in an unoptimized build too,
    /// where every local of a function takes room in its frame whichever
    /// branch runs.
    #[cfg(all(
        target_pointer_width = "64",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    #[cfg_attr(miri, ignore = "Miri has no stack pointer to read")]
    fn keys_too_large_for_the_stack_take_no_stack_room_for_the_inline_batch() {
        const KEY_BYTES: usize = 16 * 1024;
        // Not inlined, so an optimized build cannot fold the frames under
        // the call into this test's own, which the stack pointer read above
        // the call already includes.
        #[inline(never)]
        fn stack_used_by_the_call(keys: Vec<[u8; KEY_BYTES]>, outer: usize) -> usize {
            // An unknown length, so only the key size sends the keys to the heap.
            with_owned_key_slices(keys.into_iter().filter(|_| true), |slices| {
                assert_eq!(slices.len(), 3);
                outer.abs_diff(stack_pointer())
            })
        }
        const { assert!(KEY_BYTES * INLINE > INLINE_OWNED_KEY_BYTES) };
        let keys = vec![[7u8; KEY_BYTES]; 3];
        let depth = stack_used_by_the_call(keys, stack_pointer());
        let inline_batch = INLINE * KEY_BYTES;
        assert!(
            depth < inline_batch / 4,
            "{depth} bytes of stack under the call, against {inline_batch} for \
             {INLINE} keys held inline"
        );
    }

    /// Yields `Some` up to `stop`, then `None` once, then two more `Some`s.
    struct Unfused {
        next: usize,
        stop: usize,
    }

    impl Iterator for Unfused {
        type Item = Vec<u8>;
        fn next(&mut self) -> Option<Vec<u8>> {
            let i = self.next;
            self.next += 1;
            (i != self.stop && i <= self.stop + 2).then(|| vec![i as u8])
        }
    }

    #[test]
    fn the_keys_end_at_the_first_none() {
        for stop in [0, 1, INLINE - 1] {
            let expected: Vec<Vec<u8>> = (0..stop).map(|i| vec![i as u8]).collect();
            let owned = with_owned_key_slices(Unfused { next: 0, stop }, contents);
            assert_eq!(owned, expected, "owned, None after {stop} keys");
            let held: Vec<Vec<u8>> = (0..stop + 3).map(|i| vec![i as u8]).collect();
            let borrowed = with_key_slices(
                Unfused { next: 0, stop }.map(|key| held[key[0] as usize].as_slice()),
                contents,
            );
            assert_eq!(borrowed, expected, "borrowed, None after {stop} keys");
        }
    }

    /// What a `*_batched_multi_get_pinned_values` shim leaves after a failed
    /// read: every result empty, status 0, and `message` in `*errptr` if it
    /// could allocate one.
    fn failed_read(
        message: Option<&str>,
    ) -> impl FnOnce(*mut ffi::rust_rocksdb_pinned_result_t, *mut *mut c_char) -> c_uchar {
        move |results, err| {
            for i in 0..3 {
                unsafe { results.add(i).write(EMPTY_RESULT) };
            }
            if let Some(message) = message {
                let message = std::ffi::CString::new(message).unwrap();
                unsafe { *err = libc::strdup(message.as_ptr()) };
            }
            0
        }
    }

    #[test]
    fn a_failed_read_is_an_error_for_every_key_even_without_a_message() {
        for message in [Some("IO error: disk gone"), None] {
            let results = pinned_values(3, "fake_shim", failed_read(message));
            assert_eq!(results.len(), 3);
            for result in results {
                let Err(error) = result else {
                    panic!("a failed read reads as a found or missing key");
                };
                let error = error.into_string();
                match message {
                    Some(message) => assert_eq!(error, message),
                    None => assert!(error.contains("fake_shim"), "{error}"),
                }
            }
        }
    }

    /// A key that counts its live copies and can panic in `as_ref`.
    struct Key {
        _held: std::rc::Rc<()>,
        panics: bool,
    }

    impl AsRef<[u8]> for Key {
        fn as_ref(&self) -> &[u8] {
            assert!(!self.panics, "as_ref panicked");
            b"key"
        }
    }

    fn counted_keys(marker: &std::rc::Rc<()>, count: usize, panic_at: Option<usize>) -> Vec<Key> {
        (0..count)
            .map(|i| Key {
                _held: std::rc::Rc::clone(marker),
                panics: Some(i) == panic_at,
            })
            .collect()
    }

    #[test]
    fn owned_keys_are_dropped_once_whichever_path_holds_them() {
        for count in COUNTS {
            let marker = std::rc::Rc::new(());
            let seen = with_owned_key_slices(
                counted_keys(&marker, count, None)
                    .into_iter()
                    .filter(|_| true),
                |slices| {
                    let held = std::rc::Rc::strong_count(&marker);
                    assert_eq!(held, count + 1, "{count} keys held");
                    slices.len()
                },
            );
            assert_eq!(seen, count);
            assert_eq!(
                std::rc::Rc::strong_count(&marker),
                1,
                "{count} keys released"
            );
        }
    }

    #[test]
    fn owned_keys_are_dropped_once_when_a_key_panics() {
        for (count, panic_at) in [(3, 2), (INLINE, INLINE - 1), (INLINE + 2, INLINE + 1)] {
            let marker = std::rc::Rc::new(());
            let keys = counted_keys(&marker, count, Some(panic_at));
            let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                with_owned_key_slices(
                    keys.into_iter().filter(|_| true),
                    <[ffi::rocksdb_slice_t]>::len,
                )
            }));
            assert!(read.is_err(), "as_ref of key {panic_at} panics");
            assert_eq!(
                std::rc::Rc::strong_count(&marker),
                1,
                "{count} keys released after a panic at {panic_at}"
            );
        }
    }
}
