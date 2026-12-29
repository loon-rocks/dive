//! Storage backends for runtime state: threads, messages, and the
//! observed-shape cache. `FileStore` (plain files, the default) and
//! `MemoryStore` (ephemeral, for CI) both implement `dive_core::Store`.

mod blobs;
mod catalog;
mod file;
mod layout;
mod memory;
mod migrate;
mod postgres;
mod postgres_catalog;
mod recording;
mod session;

pub use blobs::{cache_dir, files_dir, ObjectFiles, S3Settings, FILES_DIR};
pub use catalog::MemoryCatalog;
pub use file::{marker_format, FileStore, STORE_FORMAT, STORE_FORMAT_OLDEST};
pub use memory::MemoryStore;
pub use postgres::{
    Missing, PgSettings, PgStore, POSTGRES_SCHEMA, POSTGRES_SCHEMA_FLOOR, SESSION_GRANTS,
    SESSION_SEQUENCE_GRANTS,
};
pub use postgres_catalog::PgCatalog;
pub use recording::RecordingRegistry;
pub use session::{wall_clock, Clock};
