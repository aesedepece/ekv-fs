//! Filesystem operations: write, stat, open, delete, list, and append.

use ekv::{Database, flash::Flash};
use embassy_sync::blocking_mutex::raw::RawMutex;
use heapless::{String, Vec};

use crate::error::Error;
use crate::file::EkvFile;
use crate::key::{self, KEY_BUF_CAP, KEY_SUFFIX_OVERHEAD};
use crate::meta::{FileMeta, META_BUF_LEN};
use crate::write::WriteBatch;

/// One committed file returned by [`EkvFs::list_committed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedFile<const MAX_PATH_LEN: usize> {
    /// Stored path.
    pub path: String<MAX_PATH_LEN>,
    /// Committed metadata.
    pub meta: FileMeta,
}

/// Keys deleted in one `ekv` commit during a range delete.
const DELETE_BATCH: usize = 16;

/// Chunked virtual file system backed by an [`ekv::Database`].
///
/// Configure capacity at compile time with const generics:
///
/// - `MAX_PATH_LEN`: longest path string (bytes) you will store.
/// - `CHUNK_SIZE`: payload size per flash write/read unit.
pub struct EkvFs<'a, F: Flash, M: RawMutex, const MAX_PATH_LEN: usize, const CHUNK_SIZE: usize> {
    db: &'a Database<F, M>,
}

impl<'a, F: Flash, M: RawMutex, const MAX_PATH_LEN: usize, const CHUNK_SIZE: usize>
    EkvFs<'a, F, M, MAX_PATH_LEN, CHUNK_SIZE>
{
    const _KEY_LEN_OK: () = assert!(MAX_PATH_LEN + KEY_SUFFIX_OVERHEAD <= KEY_BUF_CAP);

    /// Creates a filesystem handle over an existing `ekv` database.
    pub const fn new(db: &'a Database<F, M>) -> Self {
        Self { db }
    }

    /// Returns metadata for a file at `path`, or [`Error::NotFound`].
    pub async fn stat(&self, path: &str) -> Result<FileMeta, Error> {
        key::check_path(path, MAX_PATH_LEN)?;
        self.read_meta(path).await
    }

    /// Opens a file for sequential reading from the beginning.
    pub async fn open(
        &self,
        path: &str,
    ) -> Result<EkvFile<'a, F, M, MAX_PATH_LEN, CHUNK_SIZE>, Error> {
        key::check_path(path, MAX_PATH_LEN)?;
        let meta = self.read_meta(path).await?;

        let mut safe_path = String::<MAX_PATH_LEN>::new();
        safe_path.push_str(path).map_err(|_| Error::PathTooLong)?;

        Ok(EkvFile::new(self.db, safe_path, meta))
    }

    /// Writes (or replaces) the entire file at `path` with `data`.
    ///
    /// If a file already exists, its previous chunk keys are removed in the same
    /// write transaction before the new payload is stored.
    pub async fn write_file(&self, path: &str, data: &[u8]) -> Result<(), Error> {
        key::check_path(path, MAX_PATH_LEN)?;

        self.prepare_write(path).await?;

        let mut tx = self.db.write_transaction().await;

        let chunk_count = data.chunks(CHUNK_SIZE).count();
        let mut key_buf = String::<KEY_BUF_CAP>::new();

        for (i, chunk_data) in data.chunks(CHUNK_SIZE).enumerate() {
            key::format_chunk_key(&mut key_buf, path, i)?;
            tx.write(key_buf.as_bytes(), chunk_data)
                .await
                .map_err(Error::from_db)?;
        }

        let meta = FileMeta {
            size: data.len(),
            chunks: chunk_count,
        };

        key::format_meta_key(&mut key_buf, path)?;
        let mut meta_buf = [0u8; META_BUF_LEN];
        let meta_bytes = postcard::to_slice(&meta, &mut meta_buf).map_err(|_| Error::Serialize)?;

        tx.write(key_buf.as_bytes(), meta_bytes)
            .await
            .map_err(Error::from_db)?;

        tx.commit().await.map_err(Error::from_db)?;

        Ok(())
    }

    /// Deletes the file at `path`, including orphan `c:{path}:*` keys.
    ///
    /// Returns [`Error::NotFound`] when neither meta nor chunks exist.
    pub async fn delete_file(&self, path: &str) -> Result<(), Error> {
        key::check_path(path, MAX_PATH_LEN)?;
        let had_meta = self.read_meta(path).await.is_ok();
        let removed_chunks = self.delete_chunk_range(path).await?;
        self.delete_meta_key(path).await?;
        if had_meta || removed_chunks {
            Ok(())
        } else {
            Err(Error::NotFound)
        }
    }

    /// Range-deletes staged chunks and meta so a new write can start clean.
    ///
    /// Missing files are not an error.
    pub async fn prepare_write(&self, path: &str) -> Result<(), Error> {
        key::check_path(path, MAX_PATH_LEN)?;
        self.delete_chunk_range(path).await?;
        self.delete_meta_key(path).await
    }

    /// Starts a chunked write of `path`. Call [`EkvFs::prepare_write`] first.
    pub fn write_batch(
        &self,
        path: &str,
    ) -> Result<WriteBatch<'_, F, M, MAX_PATH_LEN, CHUNK_SIZE>, Error> {
        key::check_path(path, MAX_PATH_LEN)?;
        let mut safe_path = String::<MAX_PATH_LEN>::new();
        safe_path.push_str(path).map_err(|_| Error::PathTooLong)?;
        Ok(WriteBatch::new(self.db, safe_path))
    }

    /// Writes one sorted batch of staged chunks in a single commit.
    pub async fn write_chunk_batch(
        &self,
        path: &str,
        chunks: &[(usize, &[u8])],
    ) -> Result<(), Error> {
        let mut batch = self.write_batch(path)?;
        for (index, data) in chunks {
            batch.write_chunk(*index, data).await?;
        }
        batch.flush().await
    }

    /// Writes `m:{path}` after staged chunks are flushed.
    pub async fn commit_meta(&self, path: &str, size: usize, chunks: usize) -> Result<(), Error> {
        key::check_path(path, MAX_PATH_LEN)?;
        let meta = FileMeta { size, chunks };
        let mut key_buf = String::<KEY_BUF_CAP>::new();
        key::format_meta_key(&mut key_buf, path)?;
        let mut meta_buf = [0u8; META_BUF_LEN];
        let meta_bytes = postcard::to_slice(&meta, &mut meta_buf).map_err(|_| Error::Serialize)?;
        let mut tx = self.db.write_transaction().await;
        tx.write(key_buf.as_bytes(), meta_bytes)
            .await
            .map_err(Error::from_db)?;
        tx.commit().await.map_err(Error::from_db)?;
        Ok(())
    }

    /// Reads one flushed staged chunk written before meta commit.
    pub async fn read_staged_chunk(
        &self,
        path: &str,
        index: usize,
        buf: &mut [u8],
    ) -> Result<usize, Error> {
        key::check_path(path, MAX_PATH_LEN)?;
        let mut key_buf = String::<KEY_BUF_CAP>::new();
        key::format_chunk_key(&mut key_buf, path, index)?;
        let tx = self.db.read_transaction().await;
        tx.read(key_buf.as_bytes(), buf)
            .await
            .map_err(|_| Error::NotFound)
    }

    /// Lists committed files in `m:` key order.
    pub async fn list_committed<const N: usize>(
        &self,
        out: &mut Vec<ListedFile<MAX_PATH_LEN>, N>,
    ) -> Result<(), Error> {
        out.clear();
        let tx = self.db.read_transaction().await;
        let mut cursor = tx
            .read_range(&b"m:"[..]..&b"m;"[..])
            .await
            .map_err(Error::from_db)?;
        let mut key_buf = [0u8; KEY_BUF_CAP];
        let mut val_buf = [0u8; META_BUF_LEN];
        loop {
            let Some((key_len, val_len)) = cursor
                .next(&mut key_buf, &mut val_buf)
                .await
                .map_err(Error::from_db)?
            else {
                break;
            };
            let Ok(key) = core::str::from_utf8(&key_buf[..key_len]) else {
                continue;
            };
            let Some(path) = key::path_from_meta_key(key) else {
                continue;
            };
            if path.len() > MAX_PATH_LEN {
                continue;
            }
            let Ok(meta) = postcard::from_bytes::<FileMeta>(&val_buf[..val_len]) else {
                continue;
            };
            let mut stored = String::<MAX_PATH_LEN>::new();
            stored.push_str(path).map_err(|_| Error::PathTooLong)?;
            out.push(ListedFile { path: stored, meta })
                .map_err(|_| Error::Database)?;
        }
        Ok(())
    }

    /// Sums [`FileMeta::size`] of every committed `m:` record.
    pub async fn sum_committed_file_bytes(&self) -> Result<usize, Error> {
        let tx = self.db.read_transaction().await;
        let mut cursor = tx
            .read_range(&b"m:"[..]..&b"m;"[..])
            .await
            .map_err(Error::from_db)?;
        let mut key_buf = [0u8; KEY_BUF_CAP];
        let mut val_buf = [0u8; META_BUF_LEN];
        let mut total = 0usize;
        loop {
            let Some((_, val_len)) = cursor
                .next(&mut key_buf, &mut val_buf)
                .await
                .map_err(Error::from_db)?
            else {
                break;
            };
            let Ok(meta) = postcard::from_bytes::<FileMeta>(&val_buf[..val_len]) else {
                continue;
            };
            total = total.saturating_add(meta.size);
        }
        Ok(total)
    }

    /// Appends `data` to `path`, creating the file when it is missing.
    pub async fn append(&self, path: &str, data: &[u8]) -> Result<(), Error> {
        key::check_path(path, MAX_PATH_LEN)?;
        if data.is_empty() {
            return Ok(());
        }
        let meta = match self.read_meta(path).await {
            Ok(meta) => meta,
            Err(Error::NotFound) => return self.write_file(path, data).await,
            Err(err) => return Err(err),
        };

        let mut remaining = data;
        let mut size = meta.size;
        let mut chunks = meta.chunks;

        if size > 0 && size % CHUNK_SIZE != 0 {
            let last = chunks.saturating_sub(1);
            let mut tail = [0u8; CHUNK_SIZE];
            let filled = size % CHUNK_SIZE;
            let n = self.read_staged_chunk(path, last, &mut tail).await?;
            if n < filled {
                return Err(Error::Database);
            }
            let space = CHUNK_SIZE - filled;
            let take = core::cmp::min(space, remaining.len());
            tail[filled..filled + take].copy_from_slice(&remaining[..take]);
            let mut key_buf = String::<KEY_BUF_CAP>::new();
            key::format_chunk_key(&mut key_buf, path, last)?;
            let mut tx = self.db.write_transaction().await;
            tx.write(key_buf.as_bytes(), &tail[..filled + take])
                .await
                .map_err(Error::from_db)?;
            tx.commit().await.map_err(Error::from_db)?;
            remaining = &remaining[take..];
            size += take;
        }

        while !remaining.is_empty() {
            let take = core::cmp::min(CHUNK_SIZE, remaining.len());
            let mut key_buf = String::<KEY_BUF_CAP>::new();
            key::format_chunk_key(&mut key_buf, path, chunks)?;
            let mut tx = self.db.write_transaction().await;
            tx.write(key_buf.as_bytes(), &remaining[..take])
                .await
                .map_err(Error::from_db)?;
            tx.commit().await.map_err(Error::from_db)?;
            remaining = &remaining[take..];
            size += take;
            chunks += 1;
        }

        self.commit_meta(path, size, chunks).await
    }

    async fn read_meta(&self, path: &str) -> Result<FileMeta, Error> {
        let mut key_buf = String::<KEY_BUF_CAP>::new();
        key::format_meta_key(&mut key_buf, path)?;

        let mut buf = [0u8; META_BUF_LEN];
        let tx = self.db.read_transaction().await;

        match tx.read(key_buf.as_bytes(), &mut buf).await {
            Ok(len) => postcard::from_bytes(&buf[..len]).map_err(|_| Error::Serialize),
            Err(_) => Err(Error::NotFound),
        }
    }

    async fn delete_chunk_range(&self, path: &str) -> Result<bool, Error> {
        let mut prefix = String::<KEY_BUF_CAP>::new();
        key::format_chunk_prefix(&mut prefix, path)?;
        let end = key::prefix_end::<KEY_BUF_CAP>(prefix.as_str())?;
        let mut removed = false;
        loop {
            let mut keys = Vec::<String<KEY_BUF_CAP>, DELETE_BATCH>::new();
            {
                let tx = self.db.read_transaction().await;
                let mut cursor = tx
                    .read_range(prefix.as_bytes()..end.as_bytes())
                    .await
                    .map_err(Error::from_db)?;
                let mut key_buf = [0u8; KEY_BUF_CAP];
                let mut val_buf = [0u8; CHUNK_SIZE];
                while keys.len() < DELETE_BATCH {
                    let Some((key_len, _)) = cursor
                        .next(&mut key_buf, &mut val_buf)
                        .await
                        .map_err(Error::from_db)?
                    else {
                        break;
                    };
                    let mut key = String::<KEY_BUF_CAP>::new();
                    key.push_str(
                        core::str::from_utf8(&key_buf[..key_len]).map_err(|_| Error::Database)?,
                    )
                    .map_err(|_| Error::KeyTooLong)?;
                    keys.push(key).map_err(|_| Error::Database)?;
                }
            }
            if keys.is_empty() {
                return Ok(removed);
            }
            removed = true;
            let mut wtx = self.db.write_transaction().await;
            for key in keys.iter() {
                wtx.delete(key.as_bytes()).await.map_err(Error::from_db)?;
            }
            wtx.commit().await.map_err(Error::from_db)?;
        }
    }

    async fn delete_meta_key(&self, path: &str) -> Result<(), Error> {
        let mut key_buf = String::<KEY_BUF_CAP>::new();
        key::format_meta_key(&mut key_buf, path)?;
        let mut tx = self.db.write_transaction().await;
        let _ = tx.delete(key_buf.as_bytes()).await;
        tx.commit().await.map_err(Error::from_db)?;
        Ok(())
    }
}
