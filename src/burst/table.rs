//! Fixed tables whose indexes wrap at their power-of-two size, so that no access needs a bounds check.
//! Tables of integers start as zeroed pages from the allocator, so memory that is never touched costs nothing.

use std::ops::{Index, IndexMut};

use crate::prefetch::prefetch;

pub(super) struct Table<T, const N: usize>(Box<[T; N]>);

impl<T: Clone, const N: usize> Table<T, N> {
    pub(super) fn filled(value: T) -> Self {
        const { assert!(N.is_power_of_two()) };
        let items: Box<[T]> = vec![value; N].into_boxed_slice();
        match items.try_into() {
            Ok(items) => Self(items),
            Err(_) => unreachable!("the vector has exactly N items"),
        }
    }
}

impl<T, const N: usize> Table<T, N> {
    #[inline(always)]
    pub(super) fn warm(&self, i: usize) {
        prefetch(&self.0[i & (N - 1)]);
    }
}

impl<T, const N: usize> Index<usize> for Table<T, N> {
    type Output = T;

    #[inline(always)]
    fn index(&self, i: usize) -> &T {
        &self.0[i & (N - 1)]
    }
}

impl<T, const N: usize> IndexMut<usize> for Table<T, N> {
    #[inline(always)]
    fn index_mut(&mut self, i: usize) -> &mut T {
        &mut self.0[i & (N - 1)]
    }
}

#[derive(Clone, Copy)]
pub(super) struct Slots<T, const N: usize>(pub(super) [T; N]);

impl<T, const N: usize> Index<usize> for Slots<T, N> {
    type Output = T;

    #[inline(always)]
    fn index(&self, i: usize) -> &T {
        const { assert!(N.is_power_of_two()) };
        &self.0[i & (N - 1)]
    }
}

impl<T, const N: usize> IndexMut<usize> for Slots<T, N> {
    #[inline(always)]
    fn index_mut(&mut self, i: usize) -> &mut T {
        &mut self.0[i & (N - 1)]
    }
}
