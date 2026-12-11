#![allow(clippy::module_name_repetitions)]

use yoke::Yoke;

pub mod commit;
pub mod prefixes;
pub mod repository;
pub mod tag;

pub type Yoked<T> = Yoke<T, Box<[u8]>>;

/// The context that the error of every failed write to the database carries. The indexer ends its
/// pass at such an error.
#[derive(Debug)]
pub struct WriteFailed;

impl std::fmt::Display for WriteFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Failed to write to the database")
    }
}

pub const SCHEMA_VERSION: &str = "8";
