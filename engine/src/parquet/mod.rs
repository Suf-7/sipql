//! A Parquet reader written from the format specification.
//!
//! `meta` reads the footer, statistics and page index. `encoding` turns encoded bytes into
//! values. `page` reads the pages of one column chunk, either all of them or only those that
//! overlap a set of row ranges.

pub mod encoding;
pub mod meta;
pub mod page;
pub mod thrift;
