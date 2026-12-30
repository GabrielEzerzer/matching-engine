//! The crate's only unsafe code: a hint that starts loading the cache line of a value about to be read.
//! It never reads or writes the value, so it cannot change any result; elsewhere than x86-64 it does nothing.

#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub(crate) fn prefetch<T>(item: &T) {
    use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
    let address = std::ptr::from_ref(item).cast::<i8>();
    // SAFETY: a prefetch never faults or touches memory semantically, and the address comes from a live reference.
    unsafe { _mm_prefetch::<_MM_HINT_T0>(address) }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub(crate) fn prefetch_beyond(bytes: &[u8], at: usize) {
    use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
    let address = bytes.as_ptr().wrapping_add(at).cast::<i8>();
    // SAFETY: a prefetch never faults, whatever the address, and reads nothing the program can observe.
    unsafe { _mm_prefetch::<_MM_HINT_T0>(address) }
}

#[cfg(not(target_arch = "x86_64"))]
#[inline(always)]
pub(crate) fn prefetch<T>(_item: &T) {}

#[cfg(not(target_arch = "x86_64"))]
#[inline(always)]
pub(crate) fn prefetch_beyond(_bytes: &[u8], _at: usize) {}
