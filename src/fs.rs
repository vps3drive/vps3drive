use crate::cache::{upload_file_concurrent, DiskCache, UploadJob, WriteBackQueue, CACHE_CHUNK_SIZE};
use crate::s3::{now_filetime, S3Client};
use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static NEXT_STAGING_SEQ: AtomicU64 = AtomicU64::new(1);
use windows::Win32::Foundation::{
    STATUS_ACCESS_DENIED, STATUS_DIRECTORY_NOT_EMPTY, STATUS_MEDIA_WRITE_PROTECTED,
    STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_PATH_NOT_FOUND,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY,
};
use winfsp::filesystem::{
    DirBuffer, DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext,
    ModificationDescriptor, OpenFileInfo, VolumeInfo, WideNameInfo,
};
use winfsp::U16CStr;
use winfsp_sys::{FspCleanupDelete, FILE_ACCESS_RIGHTS, FILE_FLAGS_AND_ATTRIBUTES};

const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
const FILE_DELETE_ON_CLOSE: u32 = 0x0000_1000;
const DELETED_TOMBSTONE_TTL: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
struct CachedMeta {
    is_dir: bool,
    size: u64,
    last_modified: u64,
}

struct DirCacheEntry {
    fetched_at: Instant,
    children: Vec<(String, CachedMeta)>,
}

pub struct S3FileSystem {
    client: Arc<S3Client>,
    cache_scope: String,
    bucket: String,
    prefix: String,
    volume_label: String,
    read_only: bool,
    cache_ttl: Duration,
    multipart_part_size: usize,
    upload_concurrency: usize,
    prefetch_chunks: u64,
    soft_delete: bool,
    trash_prefix: String,
    disk_cache: Arc<DiskCache>,
    write_back_queue: Option<Arc<WriteBackQueue>>,
    dir_cache: Arc<Mutex<HashMap<String, DirCacheEntry>>>,
    meta_cache: Arc<Mutex<HashMap<String, (Instant, Option<CachedMeta>)>>>,
    deleted_tombstones: Mutex<HashMap<String, Instant>>,
}

pub struct S3FileContext {
    key: Mutex<String>,
    is_dir: bool,
    dir_buffer: DirBuffer,
    state: Mutex<FileState>,
}

impl S3FileContext {
    fn key_str(&self) -> String {
        self.key.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

enum WriteBackend {
    None,
    /// Streaming sequential upload: buffers up to 8 MB, uploads parts on the fly.
    Streaming {
        buf: Vec<u8>,
        upload_id: Option<String>,
        parts: Vec<(usize, String)>,
        written_total: u64,
    },
    /// Temp-file fallback for random writes or modifying an existing remote file.
    TempFile {
        file: File,
        path: PathBuf,
    },
}

struct FileState {
    size: u64,
    last_modified: u64,
    backend: WriteBackend,
    dirty: bool,
    delete_on_close: bool,
    deleted_remotely: bool,
}

impl Drop for FileState {
    fn drop(&mut self) {
        if let WriteBackend::TempFile { path, .. } = &self.backend {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl S3FileSystem {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        client: Arc<S3Client>,
        bucket: String,
        prefix: String,
        volume_label: String,
        read_only: bool,
        cache_ttl_secs: u64,
        multipart_part_size_mb: usize,
        upload_concurrency: usize,
        prefetch_chunks: u64,
        soft_delete: bool,
        trash_prefix: String,
        disk_cache: Arc<DiskCache>,
        write_back_queue: Option<Arc<WriteBackQueue>>,
    ) -> Self {
        let clean_prefix = prefix.trim().trim_matches('/').to_string();
        let part_mb = multipart_part_size_mb.clamp(5, 128);
        let clean_trash = trash_prefix.trim().trim_matches('/').to_string();
        let clean_trash = if clean_trash.is_empty() {
            ".trash".to_string()
        } else {
            clean_trash
        };
        let cache_scope = client.cache_scope();
        Self {
            client,
            cache_scope,
            bucket,
            prefix: clean_prefix,
            volume_label,
            read_only,
            cache_ttl: Duration::from_secs(cache_ttl_secs),
            multipart_part_size: part_mb * 1024 * 1024,
            upload_concurrency: upload_concurrency.clamp(1, 8),
            prefetch_chunks: prefetch_chunks.min(8),
            soft_delete,
            trash_prefix: clean_trash,
            disk_cache,
            write_back_queue,
            dir_cache: Arc::new(Mutex::new(HashMap::new())),
            meta_cache: Arc::new(Mutex::new(HashMap::new())),
            deleted_tombstones: Mutex::new(HashMap::new()),
        }
    }

    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    pub fn client(&self) -> &Arc<S3Client> {
        &self.client
    }

    pub fn resolve_s3_key_from_relative(&self, rel_path: &str) -> String {
        let clean = rel_path
            .trim_start_matches(['\\', '/'])
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_string();
        if self.prefix.is_empty() {
            clean
        } else if clean.is_empty() {
            self.prefix.clone()
        } else {
            format!("{}/{}", self.prefix, clean)
        }
    }

    pub fn clear_cache(&self) {
        if let Ok(mut dc) = self.dir_cache.lock() {
            dc.clear();
        }
        if let Ok(mut mc) = self.meta_cache.lock() {
            mc.clear();
        }
        self.disk_cache
            .invalidate_prefix(&self.cache_scope, &self.bucket, "");
    }

    pub fn purge_path_cache(&self, key: &str) {
        let clean = key.trim_end_matches('/');
        if let Ok(mut mc) = self.meta_cache.lock() {
            let prefix_slash = format!("{clean}/");
            mc.retain(|k, _| k != clean && !k.starts_with(&prefix_slash));
        }
        let parent = Self::parent_dir(clean);
        if let Ok(mut dc) = self.dir_cache.lock() {
            let prefix_slash = format!("{clean}/");
            dc.retain(|k, _| k != clean && k != &parent && !k.starts_with(&prefix_slash));
        }
        self.disk_cache
            .invalidate_prefix(&self.cache_scope, &self.bucket, clean);
    }

    fn trash_root(&self) -> String {
        if self.prefix.is_empty() {
            self.trash_prefix.clone()
        } else {
            format!("{}/{}", self.prefix, self.trash_prefix)
        }
    }

    fn is_in_trash(&self, key: &str) -> bool {
        let root = self.trash_root();
        key == root || key.starts_with(&format!("{root}/"))
    }

    fn move_to_trash(&self, key: &str) -> Result<(), String> {
        let rel = if !self.prefix.is_empty() {
            key.strip_prefix(&format!("{}/", self.prefix))
                .unwrap_or(key)
        } else {
            key
        };
        let ts = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
        let dst = format!("{}/{}_{}", self.trash_root(), ts, rel);
        if self.client.copy_object(&self.bucket, key, &dst).is_err() {
            let data = self.client.get_object(&self.bucket, key)?;
            self.client.put_object(&self.bucket, &dst, &data)?;
        }
        self.client.delete_object(&self.bucket, key)?;
        self.invalidate_path(&dst);
        Ok(())
    }

    fn is_root_key(&self, key: &str) -> bool {
        key == self.prefix
    }

    fn normalize_key(&self, path: &U16CStr) -> String {
        let s = path.to_string_lossy();
        let trimmed = s.trim_start_matches(['\\', '/']).replace('\\', "/");
        let clean = trimmed.trim_end_matches('/');
        if self.prefix.is_empty() {
            clean.to_string()
        } else if clean.is_empty() {
            self.prefix.clone()
        } else {
            format!("{}/{}", self.prefix, clean)
        }
    }

    fn parent_dir(key: &str) -> String {
        match key.rfind('/') {
            Some(idx) => key[..idx].to_string(),
            None => String::new(),
        }
    }

    fn invalidate_path(&self, key: &str) {
        if let Ok(mut mc) = self.meta_cache.lock() {
            mc.remove(key);
        }
        let parent = Self::parent_dir(key);
        if let Ok(mut dc) = self.dir_cache.lock() {
            dc.remove(&parent);
            dc.remove(key);
        }
    }

    fn list_dir(&self, dir_key: &str) -> Result<Vec<(String, CachedMeta)>, String> {
        if let Ok(dc) = self.dir_cache.lock() {
            if let Some(entry) = dc.get(dir_key) {
                if entry.fetched_at.elapsed() < self.cache_ttl {
                    return Ok(entry.children.clone());
                }
            }
        }

        let prefix = if dir_key.is_empty() {
            String::new()
        } else {
            format!("{dir_key}/")
        };

        let (objects, folders) = self.client.list_objects(&self.bucket, &prefix)?;
        let mut children_map: HashMap<String, CachedMeta> = HashMap::new();

        for folder in folders {
            let trimmed = folder.trim_end_matches('/');
            if let Some(name) = trimmed.strip_prefix(&prefix) {
                if !name.is_empty() && !name.contains('/') {
                    children_map.insert(
                        name.to_string(),
                        CachedMeta {
                            is_dir: true,
                            size: 0,
                            last_modified: now_filetime(),
                        },
                    );
                }
            }
        }

        for obj in objects {
            if obj.key == prefix {
                continue;
            }
            if let Some(rest) = obj.key.strip_prefix(&prefix) {
                if rest.is_empty() {
                    continue;
                }
                if let Some(slash) = rest.find('/') {
                    let folder_name = &rest[..slash];
                    children_map.entry(folder_name.to_string()).or_insert(CachedMeta {
                        is_dir: true,
                        size: 0,
                        last_modified: obj.last_modified_filetime,
                    });
                } else {
                    children_map.insert(
                        rest.to_string(),
                        CachedMeta {
                            is_dir: false,
                            size: obj.size,
                            last_modified: obj.last_modified_filetime,
                        },
                    );
                }
            }
        }

        if let Ok(mut tombs) = self.deleted_tombstones.lock() {
            tombs.retain(|_, ts| ts.elapsed() < DELETED_TOMBSTONE_TTL);
            if !tombs.is_empty() {
                children_map.retain(|name, _| {
                    let full = if dir_key.is_empty() {
                        name.clone()
                    } else {
                        format!("{dir_key}/{name}")
                    };
                    !tombs.contains_key(&full)
                });
            }
        }

        let mut children: Vec<(String, CachedMeta)> = children_map.into_iter().collect();
        children.sort_by(|a, b| a.0.cmp(&b.0));

        if let Ok(mut dc) = self.dir_cache.lock() {
            dc.insert(
                dir_key.to_string(),
                DirCacheEntry {
                    fetched_at: Instant::now(),
                    children: children.clone(),
                },
            );
        }
        if let Ok(mut mc) = self.meta_cache.lock() {
            for (name, meta) in &children {
                let full_key = if dir_key.is_empty() {
                    name.clone()
                } else {
                    format!("{dir_key}/{name}")
                };
                mc.insert(full_key, (Instant::now(), Some(meta.clone())));
            }
        }

        Ok(children)
    }

    fn get_meta_resolved(&self, key: &str) -> Result<Option<(String, CachedMeta)>, String> {
        if self.is_root_key(key) {
            return Ok(Some((
                key.to_string(),
                CachedMeta {
                    is_dir: true,
                    size: 0,
                    last_modified: now_filetime(),
                },
            )));
        }

        if let Ok(mc) = self.meta_cache.lock() {
            if let Some((ts, Some(cached))) = mc.get(key) {
                if ts.elapsed() < self.cache_ttl {
                    return Ok(Some((key.to_string(), cached.clone())));
                }
            }
        }

        let parent_raw = Self::parent_dir(key);
        let real_parent = if parent_raw.is_empty() || self.is_root_key(&parent_raw) {
            parent_raw
        } else if let Some((rp, pmeta)) = self.get_meta_resolved(&parent_raw)? {
            if !pmeta.is_dir {
                return Ok(None);
            }
            rp
        } else {
            return Ok(None);
        };

        let name = key.rsplit('/').next().unwrap_or(key);
        let children = self.list_dir(&real_parent)?;

        if let Some((real_name, meta)) = children.iter().find(|(n, _)| n == name) {
            let real_key = if real_parent.is_empty() {
                real_name.clone()
            } else {
                format!("{real_parent}/{real_name}")
            };
            return Ok(Some((real_key, meta.clone())));
        }

        let name_lower = name.to_lowercase();
        if let Some((real_name, meta)) = children
            .into_iter()
            .find(|(n, _)| n.to_lowercase() == name_lower)
        {
            let real_key = if real_parent.is_empty() {
                real_name
            } else {
                format!("{real_parent}/{real_name}")
            };
            return Ok(Some((real_key, meta)));
        }

        if let Ok(mut mc) = self.meta_cache.lock() {
            mc.insert(key.to_string(), (Instant::now(), None));
        }
        Ok(None)
    }

    fn resolve_key_preserving_parent_case(&self, raw_key: &str) -> String {
        if self.is_root_key(raw_key) || raw_key.is_empty() {
            return raw_key.to_string();
        }
        let parent_raw = Self::parent_dir(raw_key);
        let leaf = raw_key.rsplit('/').next().unwrap_or(raw_key);
        if parent_raw.is_empty() || self.is_root_key(&parent_raw) {
            if parent_raw.is_empty() {
                leaf.to_string()
            } else {
                format!("{parent_raw}/{leaf}")
            }
        } else if let Ok(Some((real_parent, _))) = self.get_meta_resolved(&parent_raw) {
            format!("{real_parent}/{leaf}")
        } else {
            raw_key.to_string()
        }
    }

    fn get_meta(&self, key: &str) -> Result<Option<CachedMeta>, String> {
        Ok(self.get_meta_resolved(key)?.map(|(_, m)| m))
    }

    fn fill_file_info(&self, meta: &CachedMeta, info: &mut FileInfo) {
        let mut attrs = if meta.is_dir {
            FILE_ATTRIBUTE_DIRECTORY.0
        } else {
            FILE_ATTRIBUTE_NORMAL.0
        };
        if self.read_only && !meta.is_dir {
            attrs |= FILE_ATTRIBUTE_READONLY.0;
        }
        info.file_attributes = attrs;
        info.file_size = meta.size;
        info.allocation_size = (meta.size + 4095) & !4095;
        info.creation_time = meta.last_modified;
        info.last_access_time = meta.last_modified;
        info.last_write_time = meta.last_modified;
        info.change_time = meta.last_modified;
    }

    fn effective_part_size(&self, expected_size: u64) -> usize {
        let base = (self.multipart_part_size as u64).max(5 * 1024 * 1024);
        let min_for_limit = ((expected_size.saturating_add(9_499)) / 9_500 + 1_048_575) & !1_048_575;
        base.max(min_for_limit) as usize
    }

    fn download_existing_to_temp_file(&self, key: &str, size: u64) -> Result<(File, PathBuf), String> {
        let (mut file, path) = Self::open_temp_file(None).map_err(|e| e.to_string())?;
        let mut offset = 0u64;
        while offset < size {
            let len = (size - offset).min(CACHE_CHUNK_SIZE) as usize;
            let chunk = self.client.get_object_range(&self.bucket, key, offset, len)?;
            if chunk.is_empty() {
                break;
            }
            file.write_all(&chunk).map_err(|e| e.to_string())?;
            offset += chunk.len() as u64;
        }
        file.flush().map_err(|e| e.to_string())?;
        Ok((file, path))
    }

    fn open_temp_file(initial: Option<&[u8]>) -> std::io::Result<(File, PathBuf)> {
        let id = now_filetime();
        let path = std::env::temp_dir().join(format!("vps3drive-rust-{id}-{}.tmp", std::process::id()));
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&path)?;
        if let Some(bytes) = initial {
            file.write_all(bytes)?;
        }
        Ok((file, path))
    }

    pub(crate) fn staging_dir() -> PathBuf {
        let dir = crate::app_data_dir().join("staging");
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    fn next_staging_path(key: &str) -> PathBuf {
        let seq = NEXT_STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
        let millis = chrono::Utc::now().timestamp_millis();
        let leaf = key.rsplit('/').next().unwrap_or("file");
        let safe_leaf: String = leaf
            .chars()
            .take(40)
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        Self::staging_dir().join(format!(
            "wb-{millis}-{seq}-{}_{safe_leaf}.bin",
            std::process::id()
        ))
    }

    fn execute_remote_delete(&self, ctx_key: &str, is_dir: bool) -> Result<(), String> {
        if is_dir {
            let marker = format!("{ctx_key}/");
            self.client.delete_folder_marker(&self.bucket, &marker)
        } else if self.soft_delete && !self.is_in_trash(ctx_key) {
            self.move_to_trash(ctx_key)
        } else {
            self.client.delete_object(&self.bucket, ctx_key)
        }
    }

    fn update_caches_on_write(&self, key: &str, size: u64, last_modified: u64) {
        self.disk_cache
            .invalidate_key(&self.cache_scope, &self.bucket, key);
        if let Ok(mut mc) = self.meta_cache.lock() {
            mc.insert(
                key.to_string(),
                (
                    Instant::now(),
                    Some(CachedMeta {
                        is_dir: false,
                        size,
                        last_modified,
                    }),
                ),
            );
        }
        let parent = Self::parent_dir(key);
        if let Ok(mut dc) = self.dir_cache.lock() {
            dc.remove(&parent);
            dc.remove(key);
        }
    }

    fn make_wb_completion_hook(&self, key: &str) -> Arc<dyn Fn(Result<(), String>) + Send + Sync> {
        let mc = Arc::clone(&self.meta_cache);
        let dc = Arc::clone(&self.dir_cache);
        let key_owned = key.to_string();
        let parent = Self::parent_dir(key);
        Arc::new(move |res: Result<(), String>| {
            if res.is_err() {
                // Upload was rejected by S3: evict optimistic metadata so drive reflects S3 truth
                if let Ok(mut m) = mc.lock() {
                    m.remove(&key_owned);
                }
                if let Ok(mut d) = dc.lock() {
                    d.remove(&parent);
                    d.remove(&key_owned);
                }
            }
        })
    }

    fn flush_state(&self, key: &str, state: &mut FileState, force_sync: bool) -> Result<(), String> {
        if !state.dirty || state.delete_on_close {
            return Ok(());
        }

        let mut queued = false;
        let expected_size = state.size;
        let part_sz = self.effective_part_size(expected_size);

        match &mut state.backend {
            WriteBackend::None => {}
            WriteBackend::Streaming {
                buf,
                upload_id,
                parts,
                written_total,
            } => {
                // If file size was pre-allocated larger than written bytes (sparse/zero-filled), stream zeros without O(size) RAM.
                if expected_size > *written_total {
                    let mut remaining = expected_size - *written_total;
                    if upload_id.is_none() && expected_size <= part_sz as u64 {
                        buf.resize(expected_size as usize, 0);
                        *written_total = expected_size;
                    } else {
                        let zero_block = [0u8; 65_536];
                        while remaining > 0 {
                            let step = (remaining as usize).min(zero_block.len());
                            buf.extend_from_slice(&zero_block[..step]);
                            *written_total += step as u64;
                            remaining -= step as u64;
                            while buf.len() >= part_sz {
                                let uid = match upload_id {
                                    Some(id) => id.clone(),
                                    None => {
                                        let id = self
                                            .client
                                            .create_multipart_upload(&self.bucket, key)
                                            .inspect_err(|e| {
                                                crate::log_debug(&format!(
                                                    "ERROR: CreateMultipartUpload failed for {}/{key}: {e}",
                                                    self.bucket
                                                ));
                                            })?;
                                        *upload_id = Some(id.clone());
                                        id
                                    }
                                };
                                let chunk: Vec<u8> = buf.drain(..part_sz).collect();
                                let pn = parts.len() + 1;
                                match self.client.upload_part(&self.bucket, key, &uid, pn, &chunk) {
                                    Ok(etag) => parts.push((pn, etag)),
                                    Err(e) => {
                                        let _ = self.client.abort_multipart_upload(&self.bucket, key, &uid);
                                        crate::log_debug(&format!(
                                            "ERROR: Multipart upload_part failed for {}/{key}: {e}",
                                            self.bucket
                                        ));
                                        return Err(e);
                                    }
                                }
                            }
                        }
                    }
                }

                if let Some(uid) = upload_id.take() {
                    if !buf.is_empty() {
                        let pn = parts.len() + 1;
                        match self.client.upload_part(&self.bucket, key, &uid, pn, buf) {
                            Ok(etag) => parts.push((pn, etag)),
                            Err(e) => {
                                let _ = self.client.abort_multipart_upload(&self.bucket, key, &uid);
                                crate::log_debug(&format!(
                                    "ERROR: Multipart upload_part failed for {}/{key}: {e}",
                                    self.bucket
                                ));
                                return Err(e);
                            }
                        }
                        buf.clear();
                    }
                    if let Err(e) = self
                        .client
                        .complete_multipart_upload(&self.bucket, key, &uid, parts)
                    {
                        let _ = self.client.abort_multipart_upload(&self.bucket, key, &uid);
                        crate::log_debug(&format!(
                            "ERROR: CompleteMultipartUpload failed for {}/{key}: {e}",
                            self.bucket
                        ));
                        return Err(e);
                    }
                    parts.clear();
                } else if !force_sync {
                    if let Some(ref queue) = self.write_back_queue {
                        let staging_path = Self::next_staging_path(key);
                        std::fs::write(&staging_path, &*buf).map_err(|e| e.to_string())?;
                        let size = buf.len() as u64;
                        let tid = queue.tracker().start_transfer(
                            &self.bucket,
                            key,
                            "upload",
                            size,
                            "queued",
                        );
                        queue.enqueue(UploadJob {
                            transfer_id: tid,
                            scope: self.cache_scope.clone(),
                            client: Arc::clone(&self.client),
                            bucket: self.bucket.clone(),
                            key: key.to_string(),
                            staging_path,
                            size,
                            part_size: part_sz,
                            concurrency: self.upload_concurrency,
                            on_complete: Some(self.make_wb_completion_hook(key)),
                        });
                        queued = true;
                    } else if let Err(e) = self.client.put_object(&self.bucket, key, buf) {
                        crate::log_debug(&format!(
                            "ERROR: Synchronous PUT failed for {}/{key}: {e}",
                            self.bucket
                        ));
                        return Err(e);
                    }
                } else if let Err(e) = self.client.put_object(&self.bucket, key, buf) {
                    crate::log_debug(&format!(
                        "ERROR: Flush PUT failed for {}/{key}: {e}",
                        self.bucket
                    ));
                    return Err(e);
                }
            }
            WriteBackend::TempFile { file, path } => {
                file.flush().map_err(|e| e.to_string())?;
                if !force_sync {
                    if let Some(ref queue) = self.write_back_queue {
                        let staging_path = Self::next_staging_path(key);
                        let src_path = path.clone();
                        // Close the TempFile handle before renaming so Windows doesn't hold a lock.
                        state.backend = WriteBackend::None;
                        if std::fs::rename(&src_path, &staging_path).is_err() {
                            std::fs::copy(&src_path, &staging_path).map_err(|e| e.to_string())?;
                            let _ = std::fs::remove_file(&src_path);
                        }
                        let tid = queue.tracker().start_transfer(
                            &self.bucket,
                            key,
                            "upload",
                            state.size,
                            "queued",
                        );
                        queue.enqueue(UploadJob {
                            transfer_id: tid,
                            scope: self.cache_scope.clone(),
                            client: Arc::clone(&self.client),
                            bucket: self.bucket.clone(),
                            key: key.to_string(),
                            staging_path,
                            size: state.size,
                            part_size: part_sz,
                            concurrency: self.upload_concurrency,
                            on_complete: Some(self.make_wb_completion_hook(key)),
                        });
                        queued = true;
                    } else if let Err(e) = upload_file_concurrent(
                        &self.client,
                        &self.bucket,
                        key,
                        path,
                        state.size,
                        part_sz,
                        self.upload_concurrency,
                        |_| {},
                    ) {
                        crate::log_debug(&format!(
                            "ERROR: Synchronous file upload failed for {}/{key}: {e}",
                            self.bucket
                        ));
                        return Err(e);
                    }
                } else if let Err(e) = upload_file_concurrent(
                    &self.client,
                    &self.bucket,
                    key,
                    path,
                    state.size,
                    part_sz,
                    self.upload_concurrency,
                    |_| {},
                ) {
                    crate::log_debug(&format!(
                        "ERROR: Flush file upload failed for {}/{key}: {e}",
                        self.bucket
                    ));
                    return Err(e);
                }
            }
        }

        state.dirty = false;
        if queued {
            self.update_caches_on_write(key, state.size, state.last_modified);
        } else {
            self.disk_cache
                .invalidate_key(&self.cache_scope, &self.bucket, key);
            self.invalidate_path(key);
        }
        Ok(())
    }
}

impl FileSystemContext for S3FileSystem {
    type FileContext = S3FileContext;

    fn get_volume_info(&self, out_volume_info: &mut VolumeInfo) -> winfsp::Result<()> {
        out_volume_info.total_size = 1024 * 1024 * 1024 * 1024;
        out_volume_info.free_size = 512 * 1024 * 1024 * 1024;
        out_volume_info.set_volume_label(&self.volume_label);
        Ok(())
    }

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        _security_descriptor: Option<&mut [c_void]>,
        reparse_point_resolver: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> winfsp::Result<FileSecurity> {
        if let Some(sec) = reparse_point_resolver(file_name) {
            return Ok(sec);
        }
        let key = self.normalize_key(file_name);
        let meta = self
            .get_meta(&key)
            .map_err(|_| STATUS_OBJECT_PATH_NOT_FOUND)?
            .ok_or(STATUS_OBJECT_NAME_NOT_FOUND)?;

        let mut attrs = if meta.is_dir {
            FILE_ATTRIBUTE_DIRECTORY.0
        } else {
            FILE_ATTRIBUTE_NORMAL.0
        };
        if self.read_only && !meta.is_dir {
            attrs |= FILE_ATTRIBUTE_READONLY.0;
        }

        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: 0,
            attributes: attrs,
        })
    }

    fn open(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _granted_access: FILE_ACCESS_RIGHTS,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Self::FileContext> {
        let raw_key = self.normalize_key(file_name);
        let (real_key, meta) = self
            .get_meta_resolved(&raw_key)
            .map_err(|_| STATUS_OBJECT_PATH_NOT_FOUND)?
            .ok_or(STATUS_OBJECT_NAME_NOT_FOUND)?;

        let req_del_on_close = (create_options & FILE_DELETE_ON_CLOSE) != 0;
        let mut deleted_remotely = false;
        if req_del_on_close {
            if self.read_only {
                return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
            }
            if meta.is_dir {
                let children = self
                    .list_dir(&real_key)
                    .map_err(|_| STATUS_ACCESS_DENIED)?;
                if !children.is_empty() {
                    return Err(STATUS_DIRECTORY_NOT_EMPTY.into());
                }
            }
            if let Err(err) = self.execute_remote_delete(&real_key, meta.is_dir) {
                crate::log_debug(&format!(
                    "ERROR: Delete-on-close failed for {}/{real_key}: {err}",
                    self.bucket
                ));
                return Err(STATUS_ACCESS_DENIED.into());
            }
            deleted_remotely = true;
            if let Ok(mut tombs) = self.deleted_tombstones.lock() {
                tombs.insert(real_key.clone(), Instant::now());
            }
            self.purge_path_cache(&real_key);
        }

        self.fill_file_info(&meta, file_info.as_mut());

        Ok(S3FileContext {
            key: Mutex::new(real_key),
            is_dir: meta.is_dir,
            dir_buffer: DirBuffer::new(),
            state: Mutex::new(FileState {
                size: meta.size,
                last_modified: meta.last_modified,
                backend: WriteBackend::None,
                dirty: false,
                delete_on_close: req_del_on_close,
                deleted_remotely,
            }),
        })
    }

    fn create(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _granted_access: FILE_ACCESS_RIGHTS,
        _file_attributes: FILE_FLAGS_AND_ATTRIBUTES,
        _security_descriptor: Option<&[c_void]>,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        _extra_buffer_is_reparse_point: bool,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Self::FileContext> {
        if self.read_only {
            return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
        }
        let raw_key = self.normalize_key(file_name);
        if self.is_root_key(&raw_key) {
            return Err(STATUS_ACCESS_DENIED.into());
        }
        let key = self.resolve_key_preserving_parent_case(&raw_key);

        if let Ok(Some(_)) = self.get_meta_resolved(&key) {
            return Err(STATUS_OBJECT_NAME_COLLISION.into());
        }

        if let Ok(mut tombs) = self.deleted_tombstones.lock() {
            tombs.remove(&key);
        }

        let now = now_filetime();
        let meta = CachedMeta {
            is_dir: (create_options & FILE_DIRECTORY_FILE) != 0,
            size: 0,
            last_modified: now,
        };
        let is_dir = meta.is_dir;

        if is_dir {
            let marker = format!("{key}/");
            self.client
                .put_object(&self.bucket, &marker, &[])
                .map_err(|e| {
                    crate::log_debug(&format!(
                        "ERROR: Create directory failed for {}/{marker}: {e}",
                        self.bucket
                    ));
                    STATUS_ACCESS_DENIED
                })?;
            self.invalidate_path(&key);
            if let Ok(mut mc) = self.meta_cache.lock() {
                mc.insert(key.clone(), (Instant::now(), Some(meta.clone())));
            }
        }

        self.fill_file_info(&meta, file_info.as_mut());

        Ok(S3FileContext {
            key: Mutex::new(key),
            is_dir,
            dir_buffer: DirBuffer::new(),
            state: Mutex::new(FileState {
                size: 0,
                last_modified: now,
                backend: if is_dir {
                    WriteBackend::None
                } else {
                    WriteBackend::Streaming {
                        buf: Vec::new(),
                        upload_id: None,
                        parts: Vec::new(),
                        written_total: 0,
                    }
                },
                dirty: !is_dir,
                delete_on_close: (create_options & FILE_DELETE_ON_CLOSE) != 0,
                deleted_remotely: false,
            }),
        })
    }

    fn get_file_info(&self, context: &Self::FileContext, file_info: &mut FileInfo) -> winfsp::Result<()> {
        let state = context.state.lock().map_err(|_| STATUS_ACCESS_DENIED)?;
        let meta = CachedMeta {
            is_dir: context.is_dir,
            size: state.size,
            last_modified: state.last_modified,
        };
        self.fill_file_info(&meta, file_info);
        Ok(())
    }

    fn get_security(
        &self,
        _context: &Self::FileContext,
        _security_descriptor: Option<&mut [c_void]>,
    ) -> winfsp::Result<u64> {
        Ok(0)
    }

    fn set_security(
        &self,
        _context: &Self::FileContext,
        _security_information: u32,
        _modification_descriptor: ModificationDescriptor,
    ) -> winfsp::Result<()> {
        Ok(())
    }

    fn set_basic_info(
        &self,
        context: &Self::FileContext,
        _file_attributes: u32,
        _creation_time: u64,
        _last_access_time: u64,
        _last_write_time: u64,
        _last_change_time: u64,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        self.get_file_info(context, file_info)
    }

    fn read(
        &self,
        context: &Self::FileContext,
        buffer: &mut [u8],
        offset: u64,
    ) -> winfsp::Result<u32> {
        if context.is_dir {
            return Err(STATUS_ACCESS_DENIED.into());
        }
        let mut state = context.state.lock().map_err(|_| STATUS_ACCESS_DENIED)?;
        if offset >= state.size {
            return Ok(0);
        }

        match &mut state.backend {
            WriteBackend::Streaming {
                buf,
                upload_id: None,
                ..
            } => {
                let start = offset as usize;
                let avail = buf.len().saturating_sub(start);
                let to_copy = avail.min(buffer.len());
                buffer[..to_copy].copy_from_slice(&buf[start..start + to_copy]);
                return Ok(to_copy as u32);
            }
            WriteBackend::TempFile { file, .. } => {
                file.seek(SeekFrom::Start(offset)).map_err(|_| STATUS_ACCESS_DENIED)?;
                let n = file.read(buffer).map_err(|_| STATUS_ACCESS_DENIED)?;
                return Ok(n as u32);
            }
            _ => {}
        }

        let total_size = state.size;
        let max_len = (total_size - offset).min(buffer.len() as u64) as usize;
        drop(state);
        let ctx_key = context.key_str();

        if max_len > 0 {
            if let Some(staged) = self
                .write_back_queue
                .as_ref()
                .and_then(|q| q.get_inflight_staging_path(&self.cache_scope, &self.bucket, &ctx_key))
            {
                if let Ok(mut sf) = File::open(&staged) {
                    if sf.seek(SeekFrom::Start(offset)).is_ok() {
                        if let Ok(n) = sf.read(&mut buffer[..max_len]) {
                            return Ok(n as u32);
                        }
                    }
                }
            }
        }

        if self.disk_cache.is_enabled() && max_len > 0 {
            let mut copied = 0usize;
            while copied < max_len {
                let cur_off = offset + copied as u64;
                let chunk_idx = cur_off / CACHE_CHUNK_SIZE;
                let in_chunk = (cur_off % CACHE_CHUNK_SIZE) as usize;

                let chunk_data = if let Some(cached) = self.disk_cache.get_chunk(
                    &self.cache_scope,
                    &self.bucket,
                    &ctx_key,
                    chunk_idx,
                ) {
                    cached
                } else {
                    let chunk_start = chunk_idx * CACHE_CHUNK_SIZE;
                    let chunk_len = (total_size - chunk_start).min(CACHE_CHUNK_SIZE) as usize;
                    let fetched = self
                        .client
                        .get_object_range(&self.bucket, &ctx_key, chunk_start, chunk_len)
                        .map_err(|_| STATUS_ACCESS_DENIED)?;
                    self.disk_cache.put_chunk(
                        &self.cache_scope,
                        &self.bucket,
                        &ctx_key,
                        chunk_idx,
                        &fetched,
                    );
                    fetched
                };

                if in_chunk >= chunk_data.len() {
                    break;
                }
                let avail = chunk_data.len() - in_chunk;
                let take = avail.min(max_len - copied);
                buffer[copied..copied + take].copy_from_slice(&chunk_data[in_chunk..in_chunk + take]);
                copied += take;

                // Trigger sequential range-request prefetching for next chunks
                if self.prefetch_chunks > 0 {
                    for ahead in 1..=self.prefetch_chunks {
                        let next_idx = chunk_idx + ahead;
                        let next_start = next_idx * CACHE_CHUNK_SIZE;
                        if next_start >= total_size {
                            break;
                        }
                        if self.disk_cache.try_begin_prefetch(
                            &self.cache_scope,
                            &self.bucket,
                            &ctx_key,
                            next_idx,
                        ) {
                            let client = Arc::clone(&self.client);
                            let cache = Arc::clone(&self.disk_cache);
                            let scope = self.cache_scope.clone();
                            let bucket = self.bucket.clone();
                            let key = ctx_key.clone();
                            let fetch_len = (total_size - next_start).min(CACHE_CHUNK_SIZE) as usize;
                            std::thread::spawn(move || {
                                if let Ok(data) =
                                    client.get_object_range(&bucket, &key, next_start, fetch_len)
                                {
                                    cache.put_chunk(&scope, &bucket, &key, next_idx, &data);
                                }
                                cache.end_prefetch(&scope, &bucket, &key, next_idx);
                            });
                        }
                    }
                }
            }
            return Ok(copied as u32);
        }

        let bytes = self
            .client
            .get_object_range(&self.bucket, &ctx_key, offset, max_len)
            .map_err(|_| STATUS_ACCESS_DENIED)?;
        let to_copy = bytes.len().min(buffer.len());
        buffer[..to_copy].copy_from_slice(&bytes[..to_copy]);
        Ok(to_copy as u32)
    }

    fn write(
        &self,
        context: &Self::FileContext,
        buffer: &[u8],
        offset: u64,
        write_to_eof: bool,
        constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<u32> {
        if self.read_only {
            return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
        }
        if context.is_dir {
            return Err(STATUS_ACCESS_DENIED.into());
        }

        let ctx_key = context.key_str();
        let mut state = context.state.lock().map_err(|_| STATUS_ACCESS_DENIED)?;
        let current_size = state.size;

        if matches!(state.backend, WriteBackend::None) {
            if current_size == 0 && offset == 0 {
                state.backend = WriteBackend::Streaming {
                    buf: Vec::new(),
                    upload_id: None,
                    parts: Vec::new(),
                    written_total: 0,
                };
            } else if current_size > 0 {
                let (file, path) = self
                    .download_existing_to_temp_file(&ctx_key, current_size)
                    .map_err(|_| STATUS_ACCESS_DENIED)?;
                state.backend = WriteBackend::TempFile { file, path };
            } else {
                let (file, path) = Self::open_temp_file(None).map_err(|_| STATUS_ACCESS_DENIED)?;
                state.backend = WriteBackend::TempFile { file, path };
            }
        }

        let target_offset = if write_to_eof { current_size } else { offset };
        if constrained_io && target_offset >= current_size {
            return Ok(0);
        }
        let write_len = if constrained_io {
            (current_size - target_offset).min(buffer.len() as u64) as usize
        } else {
            buffer.len()
        };

        // If streaming backend receives a non-sequential write, convert to TempFile if no parts uploaded yet.
        let need_convert = match &state.backend {
            WriteBackend::Streaming {
                upload_id,
                written_total,
                ..
            } => target_offset != *written_total && upload_id.is_none(),
            _ => false,
        };
        if need_convert {
            if let WriteBackend::Streaming { buf, .. } =
                std::mem::replace(&mut state.backend, WriteBackend::None)
            {
                let (file, path) = Self::open_temp_file(Some(&buf)).map_err(|_| STATUS_ACCESS_DENIED)?;
                let target_len = current_size.max(target_offset + write_len as u64);
                file.set_len(target_len).map_err(|_| STATUS_ACCESS_DENIED)?;
                state.backend = WriteBackend::TempFile { file, path };
            }
        }

        let mut updated_size: Option<u64> = None;
        let part_sz = self.effective_part_size(current_size.max(target_offset + write_len as u64));
        match &mut state.backend {
            WriteBackend::Streaming {
                buf,
                upload_id,
                parts,
                written_total,
            } => {
                buf.extend_from_slice(&buffer[..write_len]);
                *written_total += write_len as u64;
                if *written_total > current_size {
                    updated_size = Some(*written_total);
                }

                while buf.len() >= part_sz {
                    let uid = match upload_id {
                        Some(id) => id.clone(),
                        None => {
                            let id = self
                                .client
                                .create_multipart_upload(&self.bucket, &ctx_key)
                                .map_err(|_| STATUS_ACCESS_DENIED)?;
                            *upload_id = Some(id.clone());
                            id
                        }
                    };
                    let chunk: Vec<u8> = buf.drain(..part_sz).collect();
                    let pn = parts.len() + 1;
                    let etag = self
                        .client
                        .upload_part(&self.bucket, &ctx_key, &uid, pn, &chunk)
                        .map_err(|_| STATUS_ACCESS_DENIED)?;
                    parts.push((pn, etag));
                }
                if buf.capacity() > part_sz * 3 {
                    buf.shrink_to(part_sz * 2);
                }
            }
            WriteBackend::TempFile { file, .. } => {
                file.seek(SeekFrom::Start(target_offset))
                    .map_err(|_| STATUS_ACCESS_DENIED)?;
                file.write_all(&buffer[..write_len])
                    .map_err(|_| STATUS_ACCESS_DENIED)?;
                let end = target_offset + write_len as u64;
                if end > current_size {
                    updated_size = Some(end);
                }
            }
            WriteBackend::None => unreachable!(),
        }
        if let Some(sz) = updated_size {
            state.size = sz;
        }

        state.last_modified = now_filetime();
        state.dirty = true;

        let meta = CachedMeta {
            is_dir: false,
            size: state.size,
            last_modified: state.last_modified,
        };
        self.fill_file_info(&meta, file_info);
        Ok(write_len as u32)
    }

    fn set_file_size(
        &self,
        context: &Self::FileContext,
        new_size: u64,
        set_allocation_size: bool,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        if self.read_only {
            return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
        }
        if context.is_dir {
            return Err(STATUS_ACCESS_DENIED.into());
        }
        let ctx_key = context.key_str();
        let mut state = context.state.lock().map_err(|_| STATUS_ACCESS_DENIED)?;
        if !set_allocation_size {
            if new_size == 0 {
                if let WriteBackend::Streaming {
                    upload_id: Some(uid),
                    ..
                } = &mut state.backend
                {
                    let _ = self.client.abort_multipart_upload(&self.bucket, &ctx_key, uid);
                }
                state.backend = WriteBackend::Streaming {
                    buf: Vec::new(),
                    upload_id: None,
                    parts: Vec::new(),
                    written_total: 0,
                };
            } else {
                if matches!(state.backend, WriteBackend::None) {
                    if state.size > 0 {
                        let (file, path) = self
                            .download_existing_to_temp_file(&ctx_key, state.size)
                            .map_err(|_| STATUS_ACCESS_DENIED)?;
                        state.backend = WriteBackend::TempFile { file, path };
                    } else {
                        let (file, path) =
                            Self::open_temp_file(None).map_err(|_| STATUS_ACCESS_DENIED)?;
                        state.backend = WriteBackend::TempFile { file, path };
                    }
                }
                let spill_to_temp = match &mut state.backend {
                    WriteBackend::Streaming {
                        buf,
                        upload_id: None,
                        written_total,
                        ..
                    } => {
                        if *written_total == 0 && buf.is_empty() {
                            // CopyFileExW pre-allocates full target size before writing offset 0:
                            // keep RAM buffer empty so sequential writes stream in bounded parts.
                            false
                        } else if new_size <= *written_total {
                            buf.truncate(new_size as usize);
                            if buf.capacity() > self.multipart_part_size * 3 {
                                buf.shrink_to(self.multipart_part_size * 2);
                            }
                            *written_total = new_size;
                            false
                        } else {
                            true
                        }
                    }
                    WriteBackend::TempFile { file, .. } => {
                        file.set_len(new_size).map_err(|_| STATUS_ACCESS_DENIED)?;
                        false
                    }
                    _ => false,
                };
                if spill_to_temp {
                    if let WriteBackend::Streaming { buf, .. } =
                        std::mem::replace(&mut state.backend, WriteBackend::None)
                    {
                        let (file, path) =
                            Self::open_temp_file(Some(&buf)).map_err(|_| STATUS_ACCESS_DENIED)?;
                        file.set_len(new_size).map_err(|_| STATUS_ACCESS_DENIED)?;
                        state.backend = WriteBackend::TempFile { file, path };
                    }
                }
            }
            state.size = new_size;
            state.last_modified = now_filetime();
            state.dirty = true;
        }
        let meta = CachedMeta {
            is_dir: false,
            size: state.size,
            last_modified: state.last_modified,
        };
        self.fill_file_info(&meta, file_info);
        Ok(())
    }

    fn overwrite(
        &self,
        context: &Self::FileContext,
        _file_attributes: FILE_FLAGS_AND_ATTRIBUTES,
        _replace_file_attributes: bool,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        if self.read_only {
            return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
        }
        let mut state = context.state.lock().map_err(|_| STATUS_ACCESS_DENIED)?;
        state.backend = WriteBackend::Streaming {
            buf: Vec::new(),
            upload_id: None,
            parts: Vec::new(),
            written_total: 0,
        };
        state.size = 0;
        state.last_modified = now_filetime();
        state.dirty = true;
        let meta = CachedMeta {
            is_dir: false,
            size: 0,
            last_modified: state.last_modified,
        };
        self.fill_file_info(&meta, file_info);
        Ok(())
    }

    fn flush(
        &self,
        context: Option<&Self::FileContext>,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        let Some(ctx) = context else {
            return Ok(());
        };
        let ctx_key = ctx.key_str();
        let mut state = ctx.state.lock().map_err(|_| STATUS_ACCESS_DENIED)?;
        if !ctx.is_dir {
            self.flush_state(&ctx_key, &mut state, true)
                .map_err(|_| STATUS_ACCESS_DENIED)?;
        }
        let meta = CachedMeta {
            is_dir: ctx.is_dir,
            size: state.size,
            last_modified: state.last_modified,
        };
        self.fill_file_info(&meta, file_info);
        Ok(())
    }

    fn set_delete(
        &self,
        context: &Self::FileContext,
        _file_name: &U16CStr,
        delete_file: bool,
    ) -> winfsp::Result<()> {
        if self.read_only {
            return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
        }
        let ctx_key = context.key_str();
        if context.is_dir && delete_file {
            let children = self
                .list_dir(&ctx_key)
                .map_err(|_| STATUS_ACCESS_DENIED)?;
            if !children.is_empty() {
                return Err(STATUS_DIRECTORY_NOT_EMPTY.into());
            }
        }
        let mut state = context.state.lock().map_err(|_| STATUS_ACCESS_DENIED)?;
        if delete_file {
            if !state.deleted_remotely {
                if let WriteBackend::Streaming {
                    upload_id: Some(uid),
                    ..
                } = &mut state.backend
                {
                    let _ = self.client.abort_multipart_upload(&self.bucket, &ctx_key, uid);
                }
                if let Err(err) = self.execute_remote_delete(&ctx_key, context.is_dir) {
                    crate::log_debug(&format!(
                        "ERROR: Delete failed for {}/{ctx_key}: {err}",
                        self.bucket
                    ));
                    return Err(STATUS_ACCESS_DENIED.into());
                }
                state.deleted_remotely = true;
                state.dirty = false;
                if let Ok(mut tombs) = self.deleted_tombstones.lock() {
                    tombs.insert(ctx_key.clone(), Instant::now());
                }
                self.purge_path_cache(&ctx_key);
            }
            state.delete_on_close = true;
        } else {
            state.delete_on_close = false;
        }
        Ok(())
    }

    fn cleanup(&self, context: &Self::FileContext, _file_name: Option<&U16CStr>, flags: u32) {
        let delete_flag = (flags & (FspCleanupDelete as u32)) != 0;
        let ctx_key = context.key_str();
        if let Ok(mut state) = context.state.lock() {
            if state.delete_on_close || delete_flag {
                if state.deleted_remotely {
                    state.dirty = false;
                    return;
                }
                if let WriteBackend::Streaming {
                    upload_id: Some(uid),
                    ..
                } = &mut state.backend
                {
                    let _ = self.client.abort_multipart_upload(&self.bucket, &ctx_key, uid);
                }
                match self.execute_remote_delete(&ctx_key, context.is_dir) {
                    Ok(()) => {
                        state.deleted_remotely = true;
                        state.dirty = false;
                        if let Ok(mut tombs) = self.deleted_tombstones.lock() {
                            tombs.insert(ctx_key.clone(), Instant::now());
                        }
                        self.purge_path_cache(&ctx_key);
                    }
                    Err(err) => {
                        crate::log_debug(&format!(
                            "ERROR: Cleanup delete failed for {}/{ctx_key}: {err}",
                            self.bucket
                        ));
                        state.dirty = false;
                    }
                }
            } else if !context.is_dir {
                let _ = self.flush_state(&ctx_key, &mut state, false);
            }
        }
    }

    fn close(&self, context: Self::FileContext) {
        let ctx_key = context.key_str();
        if let Ok(mut state) = context.state.lock() {
            if !state.delete_on_close && !state.deleted_remotely && !context.is_dir {
                let _ = self.flush_state(&ctx_key, &mut state, false);
            }
        }
    }

    fn rename(
        &self,
        context: &Self::FileContext,
        file_name: &U16CStr,
        new_file_name: &U16CStr,
        replace_if_exists: bool,
    ) -> winfsp::Result<()> {
        if self.read_only {
            return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
        }
        let raw_old = self.normalize_key(file_name);
        let ctx_key = context.key_str();
        let old_key = if !ctx_key.is_empty()
            && !self.is_root_key(&ctx_key)
            && ctx_key.to_lowercase() == raw_old.to_lowercase()
        {
            ctx_key
        } else {
            self.get_meta_resolved(&raw_old)
                .ok()
                .flatten()
                .map(|(rk, _)| rk)
                .unwrap_or(raw_old)
        };

        let raw_new = self.normalize_key(new_file_name);
        let new_key = self.resolve_key_preserving_parent_case(&raw_new);
        if old_key == new_key || new_key.is_empty() {
            return Ok(());
        }

        if !replace_if_exists {
            if let Ok(Some((existing_key, _))) = self.get_meta_resolved(&new_key) {
                if existing_key.to_lowercase() != old_key.to_lowercase() {
                    return Err(STATUS_OBJECT_NAME_COLLISION.into());
                }
            }
        }

        let is_dir = context.is_dir
            || self
                .get_meta(&old_key)
                .ok()
                .flatten()
                .map(|m| m.is_dir)
                .unwrap_or(false);

        if is_dir {
            let old_marker = format!("{old_key}/");
            let new_marker = format!("{new_key}/");
            let objs = self
                .client
                .list_objects_recursive(&self.bucket, &old_marker)
                .map_err(|_| STATUS_ACCESS_DENIED)?;
            self.client
                .put_object(&self.bucket, &new_marker, &[])
                .map_err(|_| STATUS_ACCESS_DENIED)?;
            let mut deleted_old_marker = false;
            for obj in objs {
                if obj.key == old_marker {
                    self.client
                        .delete_folder_marker(&self.bucket, &old_marker)
                        .map_err(|_| STATUS_ACCESS_DENIED)?;
                    deleted_old_marker = true;
                    continue;
                }
                if let Some(suffix) = obj.key.strip_prefix(&old_marker) {
                    let dst = format!("{new_marker}{suffix}");
                    if obj.key.ends_with('/') {
                        self.client
                            .put_object(&self.bucket, &dst, &[])
                            .map_err(|_| STATUS_ACCESS_DENIED)?;
                        self.client
                            .delete_folder_marker(&self.bucket, &obj.key)
                            .map_err(|_| STATUS_ACCESS_DENIED)?;
                    } else {
                        if self.client.copy_object(&self.bucket, &obj.key, &dst).is_err() {
                            let part_sz = self.effective_part_size(obj.size);
                            let (_f, tmp_path) = self
                                .download_existing_to_temp_file(&obj.key, obj.size)
                                .map_err(|_| STATUS_ACCESS_DENIED)?;
                            let res = upload_file_concurrent(
                                &self.client,
                                &self.bucket,
                                &dst,
                                &tmp_path,
                                obj.size,
                                part_sz,
                                self.upload_concurrency,
                                |_| {},
                            );
                            let _ = std::fs::remove_file(&tmp_path);
                            res.map_err(|_| STATUS_ACCESS_DENIED)?;
                        }
                        self.client
                            .delete_object(&self.bucket, &obj.key)
                            .map_err(|_| STATUS_ACCESS_DENIED)?;
                    }
                }
            }
            if !deleted_old_marker {
                self.client
                    .delete_folder_marker(&self.bucket, &old_marker)
                    .map_err(|_| STATUS_ACCESS_DENIED)?;
            }
        } else {
            // If file has buffered dirty data not yet flushed to S3, flush synchronously before rename
            if let Ok(mut st) = context.state.lock() {
                if st.dirty {
                    self.flush_state(&old_key, &mut st, true)
                        .map_err(|_| STATUS_ACCESS_DENIED)?;
                }
            }
            if self.client.copy_object(&self.bucket, &old_key, &new_key).is_err() {
                let sz = self
                    .get_meta(&old_key)
                    .ok()
                    .flatten()
                    .map(|m| m.size)
                    .unwrap_or(0);
                let part_sz = self.effective_part_size(sz);
                let (_f, tmp_path) = self
                    .download_existing_to_temp_file(&old_key, sz)
                    .map_err(|_| STATUS_ACCESS_DENIED)?;
                let res = upload_file_concurrent(
                    &self.client,
                    &self.bucket,
                    &new_key,
                    &tmp_path,
                    sz,
                    part_sz,
                    self.upload_concurrency,
                    |_| {},
                );
                let _ = std::fs::remove_file(&tmp_path);
                res.map_err(|_| STATUS_ACCESS_DENIED)?;
            }
            self.client
                .delete_object(&self.bucket, &old_key)
                .map_err(|_| STATUS_ACCESS_DENIED)?;
        }

        if let Ok(mut k) = context.key.lock() {
            if *k == old_key {
                *k = new_key.clone();
            } else if let Some(rest) = k.strip_prefix(&format!("{old_key}/")) {
                *k = format!("{new_key}/{rest}");
            }
        }

        if let Ok(mut tombs) = self.deleted_tombstones.lock() {
            tombs.insert(old_key.clone(), Instant::now());
            tombs.remove(&new_key);
        }

        self.purge_path_cache(&old_key);
        self.purge_path_cache(&new_key);

        let now = now_filetime();
        let sz = context.state.lock().map(|s| s.size).unwrap_or(0);
        if let Ok(mut mc) = self.meta_cache.lock() {
            mc.insert(old_key, (Instant::now(), None));
            mc.insert(
                new_key,
                (
                    Instant::now(),
                    Some(CachedMeta {
                        is_dir,
                        size: if is_dir { 0 } else { sz },
                        last_modified: now,
                    }),
                ),
            );
        }

        Ok(())
    }

    fn read_directory(
        &self,
        context: &Self::FileContext,
        _pattern: Option<&U16CStr>,
        marker: DirMarker,
        buffer: &mut [u8],
    ) -> winfsp::Result<u32> {
        let ctx_key = context.key_str();
        if let Ok(lock) = context.dir_buffer.acquire(marker.is_none(), None) {
            let entries = self
                .list_dir(&ctx_key)
                .map_err(|_| STATUS_OBJECT_PATH_NOT_FOUND)?;

            let mut dot = DirInfo::<255>::new();
            dot.file_info_mut().file_attributes = FILE_ATTRIBUTE_DIRECTORY.0;
            let _ = dot.set_name(".");
            let _ = lock.write(&mut dot);

            let mut dotdot = DirInfo::<255>::new();
            dotdot.file_info_mut().file_attributes = FILE_ATTRIBUTE_DIRECTORY.0;
            let _ = dotdot.set_name("..");
            let _ = lock.write(&mut dotdot);

            for (name, meta) in entries {
                let mut di = DirInfo::<255>::new();
                self.fill_file_info(&meta, di.file_info_mut());
                if di.set_name(&name).is_ok() && lock.write(&mut di).is_err() {
                    break;
                }
            }
        }
        Ok(context.dir_buffer.read(marker, buffer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::s3::S3Config;
    use std::collections::BTreeMap;
    use std::io::{BufRead, BufReader, Read as IoRead, Write as IoWrite};
    use std::net::TcpListener;
    use winfsp::U16CString;

    #[derive(Clone, Debug)]
    struct MockVersion {
        vid: String,
        data: Vec<u8>,
        is_delete_marker: bool,
    }

    /// Simulates a Ceph RGW / S3-compatible server WITH versioning enabled AND strict rejection
    /// of CopyObject/GetObject on `/` pseudo-directory markers.
    fn spawn_mock_ceph_s3(versioned: bool) -> (String, Arc<Mutex<BTreeMap<String, Vec<MockVersion>>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let store: Arc<Mutex<BTreeMap<String, Vec<MockVersion>>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let store_ref = Arc::clone(&store);

        std::thread::spawn(move || {
            let mut next_vid = 1u64;
            while let Ok((mut stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let parts: Vec<&str> = req_line.trim().split_whitespace().collect();
                if parts.len() < 2 {
                    continue;
                }
                let method = parts[0].to_string();
                let raw_target = parts[1].to_string();

                let mut content_len = 0usize;
                let mut copy_source: Option<String> = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((hk, hv)) = line.split_once(':') {
                        if hk.eq_ignore_ascii_case("content-length") {
                            content_len = hv.trim().parse().unwrap_or(0);
                        } else if hk.eq_ignore_ascii_case("x-amz-copy-source") {
                            copy_source = Some(hv.trim().to_string());
                        }
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body);
                }

                let (path_part, query_part) = match raw_target.split_once('?') {
                    Some((p, q)) => (p, q),
                    None => (raw_target.as_str(), ""),
                };

                fn pct_decode(s: &str) -> String {
                    let bytes = s.as_bytes();
                    let mut out = Vec::new();
                    let mut i = 0;
                    while i < bytes.len() {
                        if bytes[i] == b'%' && i + 2 < bytes.len() {
                            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                                if let Ok(v) = u8::from_str_radix(hex_str, 16) {
                                    out.push(v);
                                    i += 3;
                                    continue;
                                }
                            }
                        }
                        out.push(bytes[i]);
                        i += 1;
                    }
                    String::from_utf8_lossy(&out).into_owned()
                }

                fn xml_escape(s: &str) -> String {
                    s.replace('&', "&amp;")
                        .replace('<', "&lt;")
                        .replace('>', "&gt;")
                        .replace('"', "&quot;")
                }

                // path-style: /testbucket/<key>
                let stripped = path_part
                    .strip_prefix("/testbucket/")
                    .or_else(|| path_part.strip_prefix("/testbucket"))
                    .unwrap_or("");
                let key = pct_decode(stripped);

                let mut qmap: HashMap<String, String> = HashMap::new();
                for pair in query_part.split('&').filter(|s| !s.is_empty()) {
                    let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                    qmap.insert(pct_decode(k), pct_decode(v));
                }

                let mut st = store_ref.lock().unwrap();

                if method == "GET" && qmap.contains_key("versions") {
                    let prefix = qmap.get("prefix").cloned().unwrap_or_default();
                    let mut xml = String::from(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListVersionsResult><IsTruncated>false</IsTruncated>",
                    );
                    for (k, vers) in st.iter() {
                        if k.starts_with(&prefix) {
                            for (idx, v) in vers.iter().rev().enumerate() {
                                let latest = if idx == 0 { "true" } else { "false" };
                                if v.is_delete_marker {
                                    xml.push_str(&format!(
                                        "<DeleteMarker><Key>{}</Key><VersionId>{}</VersionId><IsLatest>{latest}</IsLatest><LastModified>2026-12-03T00:00:00Z</LastModified></DeleteMarker>",
                                        xml_escape(k),
                                        v.vid
                                    ));
                                } else {
                                    xml.push_str(&format!(
                                        "<Version><Key>{}</Key><VersionId>{}</VersionId><IsLatest>{latest}</IsLatest><LastModified>2026-12-03T00:00:00Z</LastModified><Size>{}</Size></Version>",
                                        xml_escape(k),
                                        v.vid,
                                        v.data.len()
                                    ));
                                }
                            }
                        }
                    }
                    xml.push_str("</ListVersionsResult>");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        xml.len(),
                        xml
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if method == "GET" && qmap.get("list-type").map(|s| s.as_str()) == Some("2") {
                    let prefix = qmap.get("prefix").cloned().unwrap_or_default();
                    let delimiter = qmap.get("delimiter").cloned().unwrap_or_default();
                    let mut contents_xml = String::new();
                    let mut common_prefixes = std::collections::BTreeSet::new();

                    for (k, vers) in st.iter() {
                        let Some(latest) = vers.last() else { continue };
                        if latest.is_delete_marker || !k.starts_with(&prefix) {
                            continue;
                        }
                        let rest = &k[prefix.len()..];
                        if !delimiter.is_empty() {
                            if let Some(pos) = rest.find(&delimiter) {
                                let cp = format!("{}{}", prefix, &rest[..pos + delimiter.len()]);
                                if cp != prefix {
                                    common_prefixes.insert(cp);
                                    continue;
                                }
                            }
                        }
                        contents_xml.push_str(&format!(
                            "<Contents><Key>{}</Key><Size>{}</Size><LastModified>2026-12-03T00:00:00Z</LastModified></Contents>",
                            xml_escape(k),
                            latest.data.len()
                        ));
                    }
                    let mut cp_xml = String::new();
                    for cp in common_prefixes {
                        cp_xml.push_str(&format!(
                            "<CommonPrefixes><Prefix>{}</Prefix></CommonPrefixes>",
                            xml_escape(&cp)
                        ));
                    }
                    let xml = format!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult><IsTruncated>false</IsTruncated>{contents_xml}{cp_xml}</ListBucketResult>"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        xml.len(),
                        xml
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if method == "PUT" {
                    if let Some(cs) = copy_source {
                        let src_decoded = pct_decode(
                            cs.strip_prefix("/testbucket/").unwrap_or(&cs),
                        );
                        // Simulate Ceph RGW / strict S3 rejecting CopyObject on `/` folder marker!
                        if src_decoded.ends_with('/') {
                            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                            continue;
                        }
                        let src_bytes = st
                            .get(&src_decoded)
                            .and_then(|v| v.last())
                            .filter(|v| !v.is_delete_marker)
                            .map(|v| v.data.clone());
                        if let Some(data) = src_bytes {
                            let vid = if versioned {
                                next_vid += 1;
                                format!("v{next_vid}")
                            } else {
                                "null".to_string()
                            };
                            let entry = st.entry(key).or_default();
                            if !versioned {
                                entry.clear();
                            }
                            entry.push(MockVersion {
                                vid,
                                data,
                                is_delete_marker: false,
                            });
                            let body_xml = "<CopyObjectResult><ETag>\"abc\"</ETag></CopyObjectResult>";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body_xml.len(),
                                body_xml
                            );
                            let _ = stream.write_all(resp.as_bytes());
                        } else {
                            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        }
                    } else {
                        let vid = if versioned {
                            next_vid += 1;
                            format!("v{next_vid}")
                        } else {
                            "null".to_string()
                        };
                        let entry = st.entry(key).or_default();
                        if !versioned {
                            entry.clear();
                        }
                        entry.push(MockVersion {
                            vid,
                            data: body,
                            is_delete_marker: false,
                        });
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nETag: \"123\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    }
                } else if method == "GET" {
                    // Simulate strict S3 rejecting GET on `/` directory marker!
                    if key.ends_with('/') {
                        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        continue;
                    }
                    if let Some(v) = st.get(&key).and_then(|vers| vers.last()).filter(|v| !v.is_delete_marker) {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            v.data.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.write_all(&v.data);
                    } else {
                        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    }
                } else if method == "DELETE" {
                    if let Some(vid) = qmap.get("versionId") {
                        if let Some(vers) = st.get_mut(&key) {
                            vers.retain(|v| &v.vid != vid);
                            if vers.is_empty() {
                                st.remove(&key);
                            }
                        }
                    } else if versioned {
                        next_vid += 1;
                        let dm_vid = format!("v{next_vid}");
                        st.entry(key).or_default().push(MockVersion {
                            vid: dm_vid,
                            data: Vec::new(),
                            is_delete_marker: true,
                        });
                    } else {
                        st.remove(&key);
                    }
                    let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                }
            }
        });

        (format!("http://127.0.0.1:{}", addr.port()), store)
    }

    #[test]
    fn test_create_and_rename_folder_removes_old_folder_on_versioned_ceph_s3() {
        let (endpoint, store) = spawn_mock_ceph_s3(true);
        let client = Arc::new(
            S3Client::new(S3Config {
                endpoint,
                region: "hn".to_string(),
                access_key: "test".to_string(),
                secret_key: "secret".to_string(),
                path_style: true,
                custom_headers: Vec::new(),
                timeout_secs: 10,
                no_proxy: true,
                proxy_url: None,
            })
            .unwrap(),
        );
        let cache_dir = std::env::temp_dir().join(format!("vps3_fs_test_{}", std::process::id()));
        let disk_cache = Arc::new(DiskCache::new(cache_dir.clone(), 16, false));
        let fs = S3FileSystem::new(
            client,
            "testbucket".to_string(),
            String::new(),
            "Test".to_string(),
            false,
            30,
            8,
            2,
            0,
            false,
            ".trash".to_string(),
            disk_cache,
            None,
        );

        let old_name = U16CString::from_str("\\New folder").unwrap();
        let new_name = U16CString::from_str("\\Project & Docs").unwrap();
        let mut oi = unsafe { std::mem::zeroed::<OpenFileInfo>() };

        // 1. Explorer creates "New folder"
        let ctx = fs
            .create(
                &old_name,
                FILE_DIRECTORY_FILE,
                0,
                0,
                None,
                0,
                None,
                false,
                &mut oi,
            )
            .expect("create New folder should succeed");
        assert!(store.lock().unwrap().contains_key("New folder/"));

        // 2. WinFsp kernel driver passes UPPERCASE `file_name` ("\\NEW FOLDER") when case_sensitive_search=false!
        let winfsp_upper_old = U16CString::from_str("\\NEW FOLDER").unwrap();
        fs.rename(&ctx, &winfsp_upper_old, &new_name, false)
            .expect("rename folder should succeed even when WinFsp uppercases file_name");

        // Context key updated to new folder
        assert_eq!(ctx.key_str(), "Project & Docs");

        // 3. Close handle (simulating Explorer closing directory handle after rename)
        fs.cleanup(&ctx, None, 0);
        fs.close(ctx);

        // 4. Verify S3 store has ONLY "Project & Docs/" and ZERO versions/markers of "New folder/"!
        {
            let st = store.lock().unwrap();
            assert!(
                !st.contains_key("New folder/"),
                "Old folder marker + all versions MUST be completely removed from S3, got: {:?}",
                st.keys().collect::<Vec<_>>()
            );
            assert!(
                st.contains_key("Project & Docs/"),
                "New folder marker must exist on S3"
            );
            assert_eq!(st.len(), 1);
        }

        // 5. Verify directory listing on root shows ONLY "Project & Docs"
        let root_entries = fs.list_dir("").expect("list root");
        let names: Vec<String> = root_entries.into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, vec!["Project & Docs".to_string()]);

        let _ = std::fs::remove_dir_all(&cache_dir);
    }

    #[derive(Default)]
    struct PolicyMockRules {
        deny_delete_keys: std::collections::HashSet<String>,
        deny_put_keys: std::collections::HashSet<String>,
    }

    fn spawn_policy_mock_s3(
        bucket_name: &str,
        initial: Vec<(&str, &[u8])>,
        rules: PolicyMockRules,
    ) -> (String, Arc<Mutex<BTreeMap<String, Vec<u8>>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut init_map = BTreeMap::new();
        for (k, v) in initial {
            init_map.insert(k.to_string(), v.to_vec());
        }
        let store = Arc::new(Mutex::new(init_map));
        let store_ref = Arc::clone(&store);
        let rules = Arc::new(rules);
        let bprefix = format!("/{bucket_name}");

        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let parts: Vec<&str> = req_line.trim().split_whitespace().collect();
                if parts.len() < 2 {
                    continue;
                }
                let method = parts[0].to_string();
                let raw_target = parts[1].to_string();

                let mut content_len = 0usize;
                let mut range_hdr: Option<String> = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((hk, hv)) = line.split_once(':') {
                        if hk.eq_ignore_ascii_case("content-length") {
                            content_len = hv.trim().parse().unwrap_or(0);
                        } else if hk.eq_ignore_ascii_case("range") {
                            range_hdr = Some(hv.trim().to_string());
                        }
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body);
                }

                let (path_part, query_part) = match raw_target.split_once('?') {
                    Some((p, q)) => (p, q),
                    None => (raw_target.as_str(), ""),
                };
                let stripped = path_part
                    .strip_prefix(&format!("{bprefix}/"))
                    .or_else(|| path_part.strip_prefix(&bprefix))
                    .unwrap_or("");
                let key = stripped.replace("%20", " ");

                let mut st = store_ref.lock().unwrap();
                if method == "GET" && query_part.contains("list-type=2") {
                    let mut contents = String::new();
                    for (k, data) in st.iter() {
                        contents.push_str(&format!(
                            "<Contents><Key>{k}</Key><Size>{}</Size><LastModified>2026-12-04T00:00:00Z</LastModified></Contents>",
                            data.len()
                        ));
                    }
                    let xml = format!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{xml}",
                        xml.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if method == "GET" {
                    if let Some(data) = st.get(&key) {
                        let slice: &[u8] = if let Some(r) = range_hdr.and_then(|s| s.strip_prefix("bytes=").map(str::to_string)) {
                            if let Some((a, b)) = r.split_once('-') {
                                let start: usize = a.parse().unwrap_or(0).min(data.len());
                                let end: usize = b.parse::<usize>().map(|e| (e + 1).min(data.len())).unwrap_or(data.len());
                                &data[start..end]
                            } else {
                                data.as_slice()
                            }
                        } else {
                            data.as_slice()
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            slice.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.write_all(slice);
                    } else {
                        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    }
                } else if method == "PUT" {
                    if rules.deny_put_keys.contains(&key) {
                        let err = "<Error><Code>AccessDenied</Code><Message>PUT denied</Message></Error>";
                        let resp = format!(
                            "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err}",
                            err.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    } else {
                        st.insert(key, body);
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nETag: \"ok\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    }
                } else if method == "DELETE" {
                    if rules.deny_delete_keys.contains(&key) {
                        let err = "<Error><Code>AccessDenied</Code><Message>DELETE denied</Message></Error>";
                        let resp = format!(
                            "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err}",
                            err.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    } else {
                        st.remove(&key);
                        let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    }
                }
            }
        });

        (format!("http://127.0.0.1:{}", addr.port()), store)
    }

    #[test]
    fn test_qa_bug1_disk_cache_isolates_same_bucket_key_across_different_endpoints() {
        let (ep_a, _) = spawn_policy_mock_s3("qa", vec![("keep.txt", b"AAAA")], PolicyMockRules::default());
        let (ep_b, _) = spawn_policy_mock_s3("qa", vec![("keep.txt", b"BBBB")], PolicyMockRules::default());

        let client_a = Arc::new(
            S3Client::new(S3Config {
                endpoint: ep_a,
                region: "us-east-1".to_string(),
                access_key: "acctA".to_string(),
                secret_key: "secA".to_string(),
                path_style: true,
                custom_headers: Vec::new(),
                timeout_secs: 10,
                no_proxy: true,
                proxy_url: None,
            })
            .unwrap(),
        );
        let client_b = Arc::new(
            S3Client::new(S3Config {
                endpoint: ep_b,
                region: "us-east-1".to_string(),
                access_key: "acctB".to_string(),
                secret_key: "secB".to_string(),
                path_style: true,
                custom_headers: Vec::new(),
                timeout_secs: 10,
                no_proxy: true,
                proxy_url: None,
            })
            .unwrap(),
        );

        let cache_dir = std::env::temp_dir().join(format!("vps3_qa_bug1_{}", std::process::id()));
        // Shared DiskCache across BOTH drives (Disk Cache ON!)
        let shared_cache = Arc::new(DiskCache::new(cache_dir.clone(), 64, true));

        let fs_a = S3FileSystem::new(
            client_a,
            "qa".to_string(),
            String::new(),
            "DriveA".to_string(),
            false,
            30,
            8,
            2,
            0,
            false,
            ".trash".to_string(),
            Arc::clone(&shared_cache),
            None,
        );
        let fs_b = S3FileSystem::new(
            client_b,
            "qa".to_string(),
            String::new(),
            "DriveB".to_string(),
            false,
            30,
            8,
            2,
            0,
            false,
            ".trash".to_string(),
            Arc::clone(&shared_cache),
            None,
        );

        let fname = U16CString::from_str("\\keep.txt").unwrap();
        let mut oi = unsafe { std::mem::zeroed::<OpenFileInfo>() };

        // Read keep.txt from Drive A -> "AAAA"
        let ctx_a = fs_a.open(&fname, 0, 0, &mut oi).expect("open A");
        let mut buf_a = [0u8; 16];
        let n_a = fs_a.read(&ctx_a, &mut buf_a, 0).expect("read A") as usize;
        assert_eq!(&buf_a[..n_a], b"AAAA");
        fs_a.close(ctx_a);

        // Read keep.txt from Drive B -> MUST return "BBBB", NOT cached "AAAA"!
        let ctx_b = fs_b.open(&fname, 0, 0, &mut oi).expect("open B");
        let mut buf_b = [0u8; 16];
        let n_b = fs_b.read(&ctx_b, &mut buf_b, 0).expect("read B") as usize;
        assert_eq!(
            &buf_b[..n_b],
            b"BBBB",
            "Drive B must return its own endpoint's BBBB, not Drive A's cached AAAA!"
        );
        fs_b.close(ctx_b);

        let _ = std::fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn test_qa_bug2_delete_rejected_403_fails_keeps_file_visible_and_logs_error() {
        let mut rules = PolicyMockRules::default();
        rules.deny_delete_keys.insert("keep.txt".to_string());
        let (ep, store) = spawn_policy_mock_s3("qa", vec![("keep.txt", b"AAAA")], rules);

        let client = Arc::new(
            S3Client::new(S3Config {
                endpoint: ep,
                region: "us-east-1".to_string(),
                access_key: "acct".to_string(),
                secret_key: "sec".to_string(),
                path_style: true,
                custom_headers: Vec::new(),
                timeout_secs: 10,
                no_proxy: true,
                proxy_url: None,
            })
            .unwrap(),
        );

        let cache_dir = std::env::temp_dir().join(format!("vps3_qa_bug2_{}", std::process::id()));
        let fs = S3FileSystem::new(
            client,
            "qa".to_string(),
            String::new(),
            "Drive".to_string(),
            false,
            30,
            8,
            2,
            0,
            false,
            ".trash".to_string(),
            Arc::new(DiskCache::new(cache_dir.clone(), 16, false)),
            None,
        );

        let fname = U16CString::from_str("\\keep.txt").unwrap();
        let mut oi = unsafe { std::mem::zeroed::<OpenFileInfo>() };

        // 1. Standard Windows delete flow: open -> set_delete(true) -> cleanup -> close
        let ctx = fs.open(&fname, 0, 0, &mut oi).expect("open keep.txt");
        let del_res = fs.set_delete(&ctx, &fname, true);
        assert!(
            del_res.is_err(),
            "set_delete MUST return error to Windows when S3 returns 403!"
        );
        fs.cleanup(&ctx, None, 0);
        fs.close(ctx);

        // 2. Legacy FILE_DELETE_ON_CLOSE flow must also fail directly on open()
        let del_on_close_res = fs.open(&fname, FILE_DELETE_ON_CLOSE, 0, &mut oi);
        assert!(
            del_on_close_res.is_err(),
            "FILE_DELETE_ON_CLOSE open MUST fail when S3 returns 403!"
        );

        // 3. File must still exist on S3 AND remain visible on the drive (no false tombstone/cache eviction!)
        assert!(store.lock().unwrap().contains_key("keep.txt"));
        let entries = fs.list_dir("").expect("list root");
        assert!(
            entries.iter().any(|(n, _)| n == "keep.txt"),
            "keep.txt must remain visible in directory listing after rejected delete!"
        );

        // 4. app.log must contain the logged 403 delete failure
        let log_text = std::fs::read_to_string(crate::app_data_dir().join("app.log")).unwrap_or_default();
        assert!(
            log_text.contains("qa/keep.txt") && log_text.contains("403"),
            "app.log must record the 403 delete error"
        );

        let _ = std::fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn test_qa_bug3_write_back_preserves_staging_on_403_and_cleans_up_on_200() {
        use crate::cache::TransferTracker;

        let mut rules = PolicyMockRules::default();
        rules.deny_put_keys.insert("reject.txt".to_string());
        let (ep, store) = spawn_policy_mock_s3("qa", vec![], rules);

        let client = Arc::new(
            S3Client::new(S3Config {
                endpoint: ep,
                region: "us-east-1".to_string(),
                access_key: "acct".to_string(),
                secret_key: "sec".to_string(),
                path_style: true,
                custom_headers: Vec::new(),
                timeout_secs: 10,
                no_proxy: true,
                proxy_url: None,
            })
            .unwrap(),
        );

        let tracker = Arc::new(TransferTracker::new());
        let wb_queue = Arc::new(WriteBackQueue::new(2, Arc::clone(&tracker)));
        let cache_dir = std::env::temp_dir().join(format!("vps3_qa_bug3_{}", std::process::id()));
        let fs = S3FileSystem::new(
            client,
            "qa".to_string(),
            String::new(),
            "Drive".to_string(),
            false,
            30,
            8,
            2,
            0,
            false,
            ".trash".to_string(),
            Arc::new(DiskCache::new(cache_dir.clone(), 16, false)),
            Some(Arc::clone(&wb_queue)),
        );

        let mut oi = unsafe { std::mem::zeroed::<OpenFileInfo>() };
        let mut fi = unsafe { std::mem::zeroed::<FileInfo>() };

        // Write pass.txt and reject.txt back-to-back in the same millisecond
        let pass_name = U16CString::from_str("\\pass.txt").unwrap();
        let ctx_pass = fs.create(&pass_name, 0, 0, 0, None, 0, None, false, &mut oi).unwrap();
        fs.write(&ctx_pass, b"PASS_PAYLOAD", 0, false, false, &mut fi).unwrap();
        fs.cleanup(&ctx_pass, None, 0);
        fs.close(ctx_pass);

        let reject_name = U16CString::from_str("\\reject.txt").unwrap();
        let ctx_rej = fs.create(&reject_name, 0, 0, 0, None, 0, None, false, &mut oi).unwrap();
        fs.write(&ctx_rej, b"PRECIOUS_REJECTED_DATA", 0, false, false, &mut fi).unwrap();
        fs.cleanup(&ctx_rej, None, 0);
        fs.close(ctx_rej);

        // Wait for background Write-Back workers to complete both jobs
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snap = tracker.snapshot();
            let done_count = snap
                .iter()
                .filter(|t| t.status == "done" || t.status == "error")
                .count();
            if done_count >= 2 || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
        }

        let snap = tracker.snapshot();
        let pass_item = snap.iter().find(|t| t.key == "pass.txt").expect("pass transfer");
        let rej_item = snap.iter().find(|t| t.key == "reject.txt").expect("reject transfer");

        // pass.txt succeeded -> uploaded to S3, no staging file kept
        assert_eq!(pass_item.status, "done");
        assert!(pass_item.staging_path.is_none());
        assert_eq!(
            store.lock().unwrap().get("pass.txt").map(|v| v.as_slice()),
            Some(b"PASS_PAYLOAD".as_slice())
        );

        // reject.txt failed with 403 -> marked error, staging file PRESERVED with exact bytes, NOT in S3 or fake meta_cache!
        assert_eq!(rej_item.status, "error");
        let preserved_path = PathBuf::from(
            rej_item
                .staging_path
                .as_ref()
                .expect("staging_path MUST be preserved on upload failure"),
        );
        assert!(
            preserved_path.exists(),
            "Failed staging file must NOT be deleted on 403!"
        );
        assert_eq!(
            std::fs::read(&preserved_path).unwrap(),
            b"PRECIOUS_REJECTED_DATA"
        );
        assert!(!store.lock().unwrap().contains_key("reject.txt"));
        assert!(
            fs.get_meta("reject.txt").unwrap().is_none(),
            "Optimistic meta_cache entry for reject.txt must be evicted after 403!"
        );

        // Explicit FlushFileBuffers (`flush`) on a rejected key must synchronously return error to Windows!
        let ctx_sync = fs.create(&reject_name, 0, 0, 0, None, 0, None, false, &mut oi).unwrap();
        fs.write(&ctx_sync, b"SYNC_TEST", 0, false, false, &mut fi).unwrap();
        let flush_res = fs.flush(Some(&ctx_sync), &mut fi);
        assert!(
            flush_res.is_err(),
            "Explicit FlushFileBuffers must report 403 error synchronously!"
        );

        // Clean up test artifacts
        let _ = std::fs::remove_file(&preserved_path);
        let _ = std::fs::remove_file(preserved_path.with_extension("meta.json"));
        let _ = std::fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn test_large_20gb_preallocated_set_file_size_allocates_zero_ram() {
        let (endpoint, _store) = spawn_mock_ceph_s3(false);
        let client = Arc::new(
            S3Client::new(S3Config {
                endpoint,
                region: "hn".to_string(),
                access_key: "test".to_string(),
                secret_key: "secret".to_string(),
                path_style: true,
                custom_headers: Vec::new(),
                timeout_secs: 10,
                no_proxy: true,
                proxy_url: None,
            })
            .unwrap(),
        );
        let cache_dir =
            std::env::temp_dir().join(format!("vps3drive-test-20gb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cache_dir);
        let disk_cache = Arc::new(DiskCache::new(cache_dir.clone(), 1024, false));
        let fs = S3FileSystem::new(
            client,
            "testbucket".to_string(),
            String::new(),
            "Test".to_string(),
            false,
            10,
            8,
            4,
            0,
            false,
            ".Trash".to_string(),
            disk_cache,
            None,
        );

        let mut oi = unsafe { std::mem::zeroed::<OpenFileInfo>() };
        let mut fi = unsafe { std::mem::zeroed::<FileInfo>() };
        let name = U16CString::from_str("\\big20g.bin").unwrap();
        let ctx = fs
            .create(&name, 0, 0, 0, None, 0, None, false, &mut oi)
            .expect("create big20g.bin");

        let twenty_gb: u64 = 20 * 1024 * 1024 * 1024;
        fs.set_file_size(&ctx, twenty_gb, false, &mut fi)
            .expect("set_file_size(20GB) must succeed without OOM");
        assert_eq!(fi.file_size, twenty_gb);

        {
            let st = ctx.state.lock().unwrap();
            assert_eq!(st.size, twenty_gb);
            match &st.backend {
                WriteBackend::Streaming {
                    buf, written_total, ..
                } => {
                    assert_eq!(
                        buf.capacity(),
                        0,
                        "Pre-allocating 20 GB must allocate 0 bytes in Streaming RAM buffer!"
                    );
                    assert_eq!(*written_total, 0);
                }
                _ => panic!("Expected Streaming backend after create + pre-allocate"),
            }
        }

        // Prevent close() from streaming 20 GB of zeros in unit test by marking delete_on_close.
        fs.set_delete(&ctx, &name, true).ok();
        fs.close(ctx);
        let _ = std::fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn test_preallocated_multipart_streaming_upload_bounded_buffer() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let endpoint = format!("http://127.0.0.1:{}", addr.port());

        let assembled: Arc<Mutex<BTreeMap<String, Vec<u8>>>> = Arc::new(Mutex::new(BTreeMap::new()));
        let uploads: Arc<Mutex<BTreeMap<String, (String, BTreeMap<usize, Vec<u8>>)>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let assembled_ref = Arc::clone(&assembled);
        let uploads_ref = Arc::clone(&uploads);

        std::thread::spawn(move || {
            let mut next_uid = 1u64;
            while let Ok((mut stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let parts: Vec<&str> = req_line.trim().split_whitespace().collect();
                if parts.len() < 2 {
                    continue;
                }
                let method = parts[0].to_string();
                let raw_target = parts[1].to_string();
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((hk, hv)) = line.split_once(':') {
                        if hk.eq_ignore_ascii_case("content-length") {
                            content_len = hv.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                let (path_part, query_part) = raw_target
                    .split_once('?')
                    .unwrap_or((raw_target.as_str(), ""));
                let key = path_part
                    .strip_prefix("/testbucket/")
                    .unwrap_or("")
                    .to_string();
                let mut qmap: HashMap<String, String> = HashMap::new();
                for pair in query_part.split('&').filter(|s| !s.is_empty()) {
                    let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                    qmap.insert(k.to_string(), v.to_string());
                }

                if method == "GET" && qmap.get("list-type").map(|s| s.as_str()) == Some("2") {
                    let xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        xml.len(),
                        xml
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if method == "POST" && qmap.contains_key("uploads") {
                    next_uid += 1;
                    let uid = format!("uid-{next_uid}");
                    uploads_ref
                        .lock()
                        .unwrap()
                        .insert(uid.clone(), (key, BTreeMap::new()));
                    let xml = format!(
                        "<InitiateMultipartUploadResult><UploadId>{uid}</UploadId></InitiateMultipartUploadResult>"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        xml.len(),
                        xml
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if method == "PUT" && qmap.contains_key("uploadId") && qmap.contains_key("partNumber") {
                    let uid = qmap.get("uploadId").unwrap().clone();
                    let pn: usize = qmap.get("partNumber").unwrap().parse().unwrap_or(1);
                    if let Some((_, pmap)) = uploads_ref.lock().unwrap().get_mut(&uid) {
                        pmap.insert(pn, body);
                    }
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nETag: \"etag-{pn}\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if method == "POST" && qmap.contains_key("uploadId") {
                    let uid = qmap.get("uploadId").unwrap().clone();
                    if let Some((obj_key, pmap)) = uploads_ref.lock().unwrap().remove(&uid) {
                        let mut full = Vec::new();
                        for (_, part_bytes) in pmap {
                            full.extend_from_slice(&part_bytes);
                        }
                        assembled_ref.lock().unwrap().insert(obj_key, full);
                    }
                    let xml = "<CompleteMultipartUploadResult><ETag>\"done\"</ETag></CompleteMultipartUploadResult>";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        xml.len(),
                        xml
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                }
            }
        });

        let client = Arc::new(
            S3Client::new(S3Config {
                endpoint,
                region: "hn".to_string(),
                access_key: "test".to_string(),
                secret_key: "secret".to_string(),
                path_style: true,
                custom_headers: Vec::new(),
                timeout_secs: 10,
                no_proxy: true,
                proxy_url: None,
            })
            .unwrap(),
        );
        let cache_dir =
            std::env::temp_dir().join(format!("vps3drive-test-stream-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cache_dir);
        let disk_cache = Arc::new(DiskCache::new(cache_dir.clone(), 1024, false));
        // part_size_mb = 5 MB, total file = 13 MB (3 multipart parts)
        let fs = S3FileSystem::new(
            client,
            "testbucket".to_string(),
            String::new(),
            "Test".to_string(),
            false,
            10,
            5,
            2,
            0,
            false,
            ".Trash".to_string(),
            disk_cache,
            None,
        );

        let total_size: u64 = 13 * 1024 * 1024;
        let mut oi = unsafe { std::mem::zeroed::<OpenFileInfo>() };
        let mut fi = unsafe { std::mem::zeroed::<FileInfo>() };
        let name = U16CString::from_str("\\stream13m.bin").unwrap();
        let ctx = fs
            .create(&name, 0, 0, 0, None, 0, None, false, &mut oi)
            .expect("create stream13m.bin");

        // Pre-allocate 13 MB just like CopyFileExW does before writing offset 0
        fs.set_file_size(&ctx, total_size, false, &mut fi).unwrap();

        let mut max_buf_cap = 0usize;
        let mut expected = Vec::with_capacity(total_size as usize);
        for chunk_idx in 0..13u8 {
            let chunk = vec![chunk_idx.wrapping_add(1); 1024 * 1024];
            expected.extend_from_slice(&chunk);
            let offset = chunk_idx as u64 * 1024 * 1024;
            let written = fs.write(&ctx, &chunk, offset, false, false, &mut fi).unwrap();
            assert_eq!(written, 1024 * 1024);
            let st = ctx.state.lock().unwrap();
            if let WriteBackend::Streaming { buf, .. } = &st.backend {
                max_buf_cap = max_buf_cap.max(buf.capacity());
            } else {
                panic!("Expected Streaming backend throughout sequential writes");
            }
        }

        assert!(
            max_buf_cap <= 10 * 1024 * 1024,
            "Streaming buffer capacity ({max_buf_cap} bytes) must stay bounded near part_size (5 MB), never growing to file size!"
        );

        fs.cleanup(&ctx, None, 0);
        fs.close(ctx);

        let stored = assembled.lock().unwrap().get("stream13m.bin").cloned();
        assert_eq!(stored.as_deref(), Some(expected.as_slice()));
        let _ = std::fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn test_complete_multipart_upload_200_internal_error_is_detected() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let endpoint = format!("http://127.0.0.1:{}", addr.port());

        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let parts: Vec<&str> = req_line.trim().split_whitespace().collect();
                if parts.len() < 2 {
                    continue;
                }
                let method = parts[0].to_string();
                let raw_target = parts[1].to_string();
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((hk, hv)) = line.split_once(':') {
                        if hk.eq_ignore_ascii_case("content-length") {
                            content_len = hv.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                let (_, query_part) = raw_target
                    .split_once('?')
                    .unwrap_or((raw_target.as_str(), ""));
                let mut qmap: HashMap<String, String> = HashMap::new();
                for pair in query_part.split('&').filter(|s| !s.is_empty()) {
                    let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                    qmap.insert(k.to_string(), v.to_string());
                }

                if method == "GET" && qmap.get("list-type").map(|s| s.as_str()) == Some("2") {
                    let xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        xml.len(),
                        xml
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if method == "POST" && qmap.contains_key("uploads") {
                    let xml = "<InitiateMultipartUploadResult><UploadId>uid-err</UploadId></InitiateMultipartUploadResult>";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        xml.len(),
                        xml
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if method == "PUT" && qmap.contains_key("uploadId") && qmap.contains_key("partNumber") {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nETag: \"etag-1\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                } else if method == "POST" && qmap.contains_key("uploadId") {
                    // Simulate S3 returning HTTP 200 OK with XML <Error><Code>InternalError</Code>
                    let xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>InternalError</Code><Message>We encountered an internal error. Please try again.</Message></Error>";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        xml.len(),
                        xml
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if method == "DELETE" {
                    let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                } else {
                    let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                }
            }
        });

        let client = Arc::new(
            S3Client::new(S3Config {
                endpoint,
                region: "hn".to_string(),
                access_key: "test".to_string(),
                secret_key: "secret".to_string(),
                path_style: true,
                custom_headers: Vec::new(),
                timeout_secs: 10,
                no_proxy: true,
                proxy_url: None,
            })
            .unwrap(),
        );
        let cache_dir =
            std::env::temp_dir().join(format!("vps3drive-test-200err-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cache_dir);
        let disk_cache = Arc::new(DiskCache::new(cache_dir.clone(), 1024, false));
        let fs = S3FileSystem::new(
            client,
            "testbucket".to_string(),
            String::new(),
            "Test".to_string(),
            false,
            10,
            5,
            2,
            0,
            false,
            ".Trash".to_string(),
            disk_cache,
            None,
        );

        let mut oi = unsafe { std::mem::zeroed::<OpenFileInfo>() };
        let mut fi = unsafe { std::mem::zeroed::<FileInfo>() };
        let name = U16CString::from_str("\\fail200.bin").unwrap();
        let ctx = fs.create(&name, 0, 0, 0, None, 0, None, false, &mut oi).unwrap();

        let chunk = vec![0xABu8; 6 * 1024 * 1024];
        fs.write(&ctx, &chunk, 0, false, false, &mut fi).unwrap();

        let flush_res = fs.flush(Some(&ctx), &mut fi);
        assert!(
            flush_res.is_err(),
            "CompleteMultipartUpload returning HTTP 200 <Error>InternalError</Error> MUST fail flush()!"
        );
        assert!(
            fs.get_meta("fail200.bin").unwrap().is_none(),
            "Failed 200 InternalError upload must NOT appear in meta_cache!"
        );

        fs.cleanup(&ctx, None, 0);
        fs.close(ctx);
        let _ = std::fs::remove_dir_all(&cache_dir);
    }
}
