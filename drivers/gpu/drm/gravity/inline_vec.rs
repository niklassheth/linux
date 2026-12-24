// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Short lists that only allocate once they outgrow their inline storage.

use kernel::{
    alloc::Flags,
    prelude::*, //
};

/// Append-only list of `T` storing the first `N` items inline and the rest in a [`KVec`].
pub(crate) struct InlineVec<T, const N: usize> {
    inline: [Option<T>; N],
    /// Number of items in `inline`.
    inline_len: usize,
    spill: KVec<T>,
}

impl<T, const N: usize> InlineVec<T, N> {
    pub(crate) const fn new() -> Self {
        Self {
            inline: [const { None }; N],
            inline_len: 0,
            spill: KVec::new(),
        }
    }

    /// Create an empty list which can hold `capacity` items without allocating again.
    pub(crate) fn with_capacity(capacity: usize, flags: Flags) -> Result<Self> {
        let mut list = Self::new();
        if capacity > N {
            list.spill.reserve(capacity - N, flags)?;
        }
        Ok(list)
    }

    /// Append `item`, or drop it and return an error if there is no space left.
    pub(crate) fn push_within_capacity(&mut self, item: T) -> Result {
        if let Some(slot) = self.inline.get_mut(self.inline_len) {
            *slot = Some(item);
            self.inline_len += 1;
            return Ok(());
        }
        self.spill.push_within_capacity(item).map_err(|_| ENOMEM)
    }

    /// Consume the list and iterate over its items in order.
    pub(crate) fn into_items(self) -> impl Iterator<Item = T> {
        // Not a method call, as `pin_init::Init` also has a `chain()`.
        Iterator::chain(self.inline.into_iter().flatten(), self.spill)
    }
}
