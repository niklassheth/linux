// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Per-generation DCP wire layouts and firmware method catalogs.
//!
//! Only modern Apple Silicon firmware ABIs (M4 26.6.2 and M5 27.3.0) are
//! supported. All wire structs live in `wire_common`, `m4`, and `m5` with
//! compile-time `size_of!` and `offset_of!` layout assertions.

pub(crate) mod m4;
pub(crate) mod m5;
pub(crate) mod wire_common;
