//! On-disk metadata for a stored file.

use serde::{Deserialize, Serialize};

/// Serialized metadata stored under the `m:{path}` key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileMeta {
    /// Total file size in bytes.
    pub size: usize,
    /// Number of chunk keys (`c:{path}:{i}`) for this file.
    pub chunks: usize,
}

/// Stack buffer large enough for postcard-encoded [`FileMeta`].
pub(crate) const META_BUF_LEN: usize = 32;
