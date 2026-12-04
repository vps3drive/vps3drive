#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod cache;
mod fs;
mod s3;
mod shell;

use crate::cache::{DiskCache, TransferItem, TransferTracker, WriteBackQueue};
use crate::fs::S3FileSystem;
use crate::s3::{now_filetime, S3Client, S3Config, S3Entry, S3VersionEntry};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::WindowBuilder;
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, MouseButton, TrayIconBuilder, TrayIconEvent};
use winfsp::host::{FileSystemHost, VolumeParams};
use wry::http::Response;
use wry::{WebContext, WebViewBuilder};

const HTML_UI: &str = include_str!("ui.html");
const LOGO_PNG: &[u8] = include_bytes!("../assets/vps3drive-logo.png");

fn default_true() -> bool {
    true
}
fn default_mount_type() -> String {
    "network".to_string()
}
fn default_cache_ttl() -> u64 {
    30
}
fn default_part_mb() -> usize {
    8
}

#[derive(Clone, Serialize, Deserialize)]
struct StorageAccount {
    id: String,
    name: String,
    #[serde(default)]
    account_type: String,
    endpoint: String,
    region: String,
    access_key: String,
    secret_key: String,
    path_style: bool,
    #[serde(default = "default_true")]
    use_ssl: bool,
}

fn default_trash_prefix() -> String {
    ".trash".to_string()
}

#[derive(Clone, Serialize, Deserialize)]
struct MappedDrive {
    id: String,
    account_id: String,
    bucket: String,
    #[serde(default)]
    prefix: String,
    drive_letter: String,
    volume_label: String,
    #[serde(default = "default_mount_type")]
    mount_type: String,
    #[serde(default = "default_cache_ttl")]
    cache_ttl_secs: u64,
    read_only: bool,
    auto_mount: bool,
    #[serde(default)]
    soft_delete: bool,
    #[serde(default = "default_trash_prefix")]
    trash_prefix: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct CustomHeader {
    name: String,
    value: String,
}

fn default_proxy_mode() -> String { "SystemProxy".to_string() }
fn default_proxy_port() -> u16 { 8080 }
fn default_1024() -> u32 { 1024 }
fn default_2048() -> u32 { 2048 }
fn default_4() -> u32 { 4 }
fn default_3() -> u32 { 3 }
fn default_log_level() -> String { "Info".to_string() }
fn default_14() -> u32 { 14 }
fn default_60() -> u64 { 60 }
fn default_256() -> u32 { 256 }

fn default_2048_u64() -> u64 { 2048 }
fn default_2_u64() -> u64 { 2 }

#[derive(Clone, Serialize, Deserialize)]
struct PersistedState {
    accounts: Vec<StorageAccount>,
    drives: Vec<MappedDrive>,
    #[serde(default = "default_true")]
    start_minimized_on_windows_startup: bool,
    auto_mount_on_startup: bool,
    #[serde(default)]
    minimize_to_tray: bool,
    #[serde(default = "default_true")]
    check_updates_on_startup: bool,
    #[serde(default = "default_part_mb")]
    multipart_part_size_mb: usize,
    #[serde(default)]
    custom_headers: Vec<CustomHeader>,
    // Performance & I/O
    #[serde(default = "default_true")]
    disk_cache_enabled: bool,
    #[serde(default = "default_2048_u64")]
    disk_cache_mb: u64,
    #[serde(default = "default_true")]
    write_back_enabled: bool,
    #[serde(default = "default_2_u64")]
    prefetch_chunks: u64,
    // Explorer integration
    #[serde(default = "default_true")]
    context_menu_enabled: bool,
    // Proxy
    #[serde(default = "default_proxy_mode")]
    proxy_mode: String,
    #[serde(default)]
    proxy_server: String,
    #[serde(default = "default_proxy_port")]
    proxy_port: u16,
    #[serde(default)]
    proxy_requires_auth: bool,
    #[serde(default)]
    proxy_username: String,
    // Bandwidth
    #[serde(default)]
    throttle_uploads: bool,
    #[serde(default = "default_1024")]
    max_upload_kbps: u32,
    #[serde(default)]
    throttle_downloads: bool,
    #[serde(default = "default_2048")]
    max_download_kbps: u32,
    // Data Integrity
    #[serde(default = "default_true")]
    verify_upload_integrity: bool,
    #[serde(default = "default_true")]
    verify_download_integrity: bool,
    // Queueing
    #[serde(default = "default_4")]
    max_concurrent_uploads: u32,
    #[serde(default = "default_4")]
    max_concurrent_downloads: u32,
    #[serde(default = "default_3")]
    retry_count: u32,
    // Logging & Advanced
    #[serde(default = "default_log_level")]
    log_level: String,
    #[serde(default = "default_14")]
    log_retention_days: u32,
    #[serde(default = "default_60")]
    request_timeout_secs: u64,
    #[serde(default = "default_256")]
    read_buffer_kb: u32,
}

impl Default for PersistedState {
    fn default() -> Self {
        Self {
            accounts: Vec::new(),
            drives: Vec::new(),
            start_minimized_on_windows_startup: true,
            auto_mount_on_startup: true,
            minimize_to_tray: false,
            check_updates_on_startup: true,
            multipart_part_size_mb: 8,
            custom_headers: Vec::new(),
            disk_cache_enabled: true,
            disk_cache_mb: 2048,
            write_back_enabled: true,
            prefetch_chunks: 2,
            context_menu_enabled: true,
            proxy_mode: default_proxy_mode(),
            proxy_server: String::new(),
            proxy_port: 8080,
            proxy_requires_auth: false,
            proxy_username: String::new(),
            throttle_uploads: false,
            max_upload_kbps: 1024,
            throttle_downloads: false,
            max_download_kbps: 2048,
            verify_upload_integrity: true,
            verify_download_integrity: true,
            max_concurrent_uploads: 4,
            max_concurrent_downloads: 4,
            retry_count: 3,
            log_level: default_log_level(),
            log_retention_days: 14,
            request_timeout_secs: 60,
            read_buffer_kb: 256,
        }
    }
}

#[derive(Serialize)]
struct DriveView {
    id: String,
    account_id: String,
    bucket: String,
    prefix: String,
    drive_letter: String,
    volume_label: String,
    mount_type: String,
    cache_ttl_secs: u64,
    read_only: bool,
    auto_mount: bool,
    soft_delete: bool,
    trash_prefix: String,
    status: String,
}

#[derive(Serialize)]
struct UiStatePayload<'a> {
    accounts: &'a [StorageAccount],
    drives: Vec<DriveView>,
    start_with_windows: bool,
    start_minimized_on_windows_startup: bool,
    auto_mount_on_startup: bool,
    minimize_to_tray: bool,
    check_updates_on_startup: bool,
    multipart_part_size_mb: usize,
    disk_cache_enabled: bool,
    disk_cache_mb: u64,
    write_back_enabled: bool,
    prefetch_chunks: u64,
    disk_cache_bytes: u64,
    disk_cache_chunks: usize,
    context_menu_enabled: bool,
    context_menu_installed: bool,
    transfers: Vec<TransferItem>,
    proxy_mode: &'a str,
    proxy_server: &'a str,
    proxy_port: u16,
    proxy_requires_auth: bool,
    proxy_username: &'a str,
    throttle_uploads: bool,
    max_upload_kbps: u32,
    throttle_downloads: bool,
    max_download_kbps: u32,
    verify_upload_integrity: bool,
    verify_download_integrity: bool,
    max_concurrent_uploads: u32,
    max_concurrent_downloads: u32,
    retry_count: u32,
    log_level: &'a str,
    log_retention_days: u32,
    request_timeout_secs: u64,
    read_buffer_kb: u32,
    custom_headers: &'a [CustomHeader],
    logs: &'a [String],
}

#[derive(Clone, Serialize, Debug)]
struct UpdateInfo {
    update_available: bool,
    is_rebuild: bool,
    current_version: String,
    latest_version: String,
    download_url: String,
    html_url: String,
    asset_size_bytes: u64,
    package_kind: String,
    published_at: String,
}

#[derive(Clone, Serialize, Debug)]
struct UpdateProgressPayload {
    status: String,
    version: String,
    downloaded_bytes: u64,
    total_bytes: u64,
    percent: f64,
    error: Option<String>,
}

struct ActiveMount {
    stop_tx: Sender<()>,
    handle: JoinHandle<()>,
    fs: Arc<S3FileSystem>,
    status: String,
}

#[derive(Serialize)]
struct TrashEntryView {
    key: String,
    display_name: String,
    original_key: String,
    size: u64,
    last_modified_filetime: u64,
}

enum UserEvent {
    IpcMessage(String),
    BucketsLoaded(Result<Vec<String>, String>),
    AccountTested(Result<String, String>),
    PrefixBrowsed(Result<Vec<String>, String>),
    UpdateChecked(bool, Result<UpdateInfo, String>),
    UpdateProgress(UpdateProgressPayload),
    LaunchInstaller { path: PathBuf, is_portable_zip: bool },
    VersionsLoaded(Result<Vec<S3VersionEntry>, String>),
    VersionActionDone(Result<String, String>),
    TrashLoaded(Result<Vec<TrashEntryView>, String>),
    TrashActionDone(Result<String, String>),
    ShellContextCommand {
        action: String,
        path: String,
        reply_tx: Sender<serde_json::Value>,
    },
    MountStarted(String, String),
    MountFailed(String, String),
    MountStopped(String),
    MountAll,
    UnmountAll,
    ShowWindow,
    ExitApp,
}

struct AppController {
    persisted: PersistedState,
    mounts: HashMap<String, ActiveMount>,
    logs: Vec<String>,
    start_with_windows: bool,
    disk_cache: Arc<DiskCache>,
    transfer_tracker: Arc<TransferTracker>,
    write_back_queue: Arc<WriteBackQueue>,
}

impl AppController {
    fn new() -> Self {
        let persisted = load_state();
        let cache_dir = app_data_dir().join("cache");
        let disk_cache = Arc::new(DiskCache::new(
            cache_dir,
            persisted.disk_cache_mb,
            persisted.disk_cache_enabled,
        ));
        let transfer_tracker = Arc::new(TransferTracker::new());
        let write_back_queue = Arc::new(WriteBackQueue::new(
            persisted.max_concurrent_uploads as usize,
            Arc::clone(&transfer_tracker),
        ));
        Self {
            persisted,
            mounts: HashMap::new(),
            logs: vec!["VPS3Drive Rust Engine initialized (WebView2 + Hybrid Cache + Write-Back).".to_string()],
            start_with_windows: is_startup_enabled(),
            disk_cache,
            transfer_tracker,
            write_back_queue,
        }
    }

    fn log(&mut self, msg: impl Into<String>) {
        let now = chrono::Local::now().format("%H:%M:%S");
        self.logs.push(format!("[{now}] {}", msg.into()));
        if self.logs.len() > 200 {
            self.logs.remove(0);
        }
    }

    fn save(&self) {
        let _ = save_state(&self.persisted);
    }

    fn state_script(&self) -> String {
        let drives = self
            .persisted
            .drives
            .iter()
            .map(|d| {
                let status = self
                    .mounts
                    .get(&d.id)
                    .map(|m| m.status.clone())
                    .unwrap_or_else(|| "Stopped".to_string());
                DriveView {
                    id: d.id.clone(),
                    account_id: d.account_id.clone(),
                    bucket: d.bucket.clone(),
                    prefix: d.prefix.clone(),
                    drive_letter: d.drive_letter.clone(),
                    volume_label: d.volume_label.clone(),
                    mount_type: d.mount_type.clone(),
                    cache_ttl_secs: d.cache_ttl_secs,
                    read_only: d.read_only,
                    auto_mount: d.auto_mount,
                    soft_delete: d.soft_delete,
                    trash_prefix: d.trash_prefix.clone(),
                    status,
                }
            })
            .collect();

        let (disk_cache_bytes, disk_cache_chunks) = self.disk_cache.stats();
        let payload = UiStatePayload {
            accounts: &self.persisted.accounts,
            drives,
            start_with_windows: self.start_with_windows,
            start_minimized_on_windows_startup: self.persisted.start_minimized_on_windows_startup,
            auto_mount_on_startup: self.persisted.auto_mount_on_startup,
            minimize_to_tray: self.persisted.minimize_to_tray,
            check_updates_on_startup: self.persisted.check_updates_on_startup,
            multipart_part_size_mb: self.persisted.multipart_part_size_mb,
            disk_cache_enabled: self.persisted.disk_cache_enabled,
            disk_cache_mb: self.persisted.disk_cache_mb,
            write_back_enabled: self.persisted.write_back_enabled,
            prefetch_chunks: self.persisted.prefetch_chunks,
            disk_cache_bytes,
            disk_cache_chunks,
            context_menu_enabled: self.persisted.context_menu_enabled,
            context_menu_installed: shell::is_context_menu_registered(),
            transfers: self.transfer_tracker.snapshot(),
            proxy_mode: &self.persisted.proxy_mode,
            proxy_server: &self.persisted.proxy_server,
            proxy_port: self.persisted.proxy_port,
            proxy_requires_auth: self.persisted.proxy_requires_auth,
            proxy_username: &self.persisted.proxy_username,
            throttle_uploads: self.persisted.throttle_uploads,
            max_upload_kbps: self.persisted.max_upload_kbps,
            throttle_downloads: self.persisted.throttle_downloads,
            max_download_kbps: self.persisted.max_download_kbps,
            verify_upload_integrity: self.persisted.verify_upload_integrity,
            verify_download_integrity: self.persisted.verify_download_integrity,
            max_concurrent_uploads: self.persisted.max_concurrent_uploads,
            max_concurrent_downloads: self.persisted.max_concurrent_downloads,
            retry_count: self.persisted.retry_count,
            log_level: &self.persisted.log_level,
            log_retention_days: self.persisted.log_retention_days,
            request_timeout_secs: self.persisted.request_timeout_secs,
            read_buffer_kb: self.persisted.read_buffer_kb,
            custom_headers: &self.persisted.custom_headers,
            logs: &self.logs,
        };
        let json = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
        format!("window.onAppState({json});")
    }

    fn build_s3_config(&self, acct: &StorageAccount) -> S3Config {
        let custom_headers = self
            .persisted
            .custom_headers
            .iter()
            .map(|h| (h.name.clone(), h.value.clone()))
            .collect();
        let no_proxy = self.persisted.proxy_mode == "NoProxy";
        let proxy_url = if self.persisted.proxy_mode == "ManualProxy" && !self.persisted.proxy_server.trim().is_empty() {
            let host = self.persisted.proxy_server.trim();
            if host.contains("://") {
                Some(format!("{host}:{}", self.persisted.proxy_port))
            } else {
                Some(format!("http://{host}:{}", self.persisted.proxy_port))
            }
        } else {
            None
        };
        S3Config {
            endpoint: acct.endpoint.clone(),
            region: acct.region.clone(),
            access_key: acct.access_key.clone(),
            secret_key: acct.secret_key.clone(),
            path_style: acct.path_style,
            custom_headers,
            timeout_secs: self.persisted.request_timeout_secs,
            no_proxy,
            proxy_url,
        }
    }

    fn mount_drive(&mut self, id: &str, proxy: tao::event_loop::EventLoopProxy<UserEvent>) {
        if self.mounts.contains_key(id) {
            return;
        }
        let Some(drive) = self.persisted.drives.iter().find(|d| d.id == id).cloned() else {
            return;
        };
        let Some(acct) = self
            .persisted
            .accounts
            .iter()
            .find(|a| a.id == drive.account_id)
            .cloned()
        else {
            self.log("Cannot mount: account not found.");
            return;
        };

        let drive_letter = if drive.drive_letter.ends_with(':') {
            drive.drive_letter.clone()
        } else {
            format!("{}:", drive.drive_letter)
        };
        let label = if drive.volume_label.trim().is_empty() {
            format!("S3:{}", drive.bucket)
        } else {
            drive.volume_label.clone()
        };

        let cfg = self.build_s3_config(&acct);
        let client = match S3Client::new(cfg) {
            Ok(c) => Arc::new(c),
            Err(e) => {
                self.log(format!("Mount failed: {e}"));
                return;
            }
        };

        let wbq = if self.persisted.write_back_enabled {
            Some(Arc::clone(&self.write_back_queue))
        } else {
            None
        };
        let fs_arc = Arc::new(S3FileSystem::new(
            client,
            drive.bucket.clone(),
            drive.prefix.clone(),
            label,
            drive.read_only,
            drive.cache_ttl_secs,
            self.persisted.multipart_part_size_mb,
            self.persisted.max_concurrent_uploads as usize,
            self.persisted.prefetch_chunks,
            drive.soft_delete,
            drive.trash_prefix.clone(),
            Arc::clone(&self.disk_cache),
            wbq,
        ));
        let fs_ref = Arc::clone(&fs_arc);
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let drive_id = drive.id.clone();
        let dl_clone = drive_letter.clone();
        let bucket_clone = drive.bucket.clone();

        let handle = std::thread::spawn(move || {
            let mut params = VolumeParams::new();
            params
                .sector_size(4096)
                .sectors_per_allocation_unit(1)
                .volume_creation_time(now_filetime())
                .volume_serial_number(0x5650_5333)
                .filesystem_name("VPS3Drive")
                .file_info_timeout(5000)
                .case_sensitive_search(false)
                .case_preserved_names(true)
                .unicode_on_disk(true)
                .persistent_acls(false)
                .supports_posix_unlink_rename(true)
                .flush_and_purge_on_cleanup(true)
                .read_only_volume(drive.read_only);

            let mut host = match FileSystemHost::new(params, SharedFs(fs_ref)) {
                Ok(h) => h,
                Err(e) => {
                    let _ = proxy.send_event(UserEvent::MountFailed(
                        drive_id,
                        format!("WinFsp init failed: {e:?}"),
                    ));
                    return;
                }
            };

            if let Err(e) = host.mount(dl_clone.as_str()) {
                let _ = proxy.send_event(UserEvent::MountFailed(
                    drive_id,
                    format!("Mount {dl_clone} failed: {e:?}"),
                ));
                return;
            }
            if let Err(e) = host.start() {
                let _ = proxy.send_event(UserEvent::MountFailed(
                    drive_id,
                    format!("Dispatcher start failed: {e:?}"),
                ));
                return;
            }

            let _ = proxy.send_event(UserEvent::MountStarted(
                drive_id.clone(),
                format!("Mounted {bucket_clone} on {dl_clone}"),
            ));

            let _ = stop_rx.recv();
            host.unmount();
            host.stop();
            drop(host);
            let _ = proxy.send_event(UserEvent::MountStopped(format!("Unmounted {dl_clone}")));
        });

        self.mounts.insert(
            drive.id,
            ActiveMount {
                stop_tx,
                handle,
                fs: fs_arc,
                status: "Mounting".to_string(),
            },
        );
        self.log(format!("Mounting {} on {}...", drive.bucket, drive_letter));
    }

    fn unmount_drive(&mut self, id: &str) {
        if let Some(m) = self.mounts.remove(id) {
            let _ = m.stop_tx.send(());
            let _ = m.handle.join();
        }
    }

    fn unmount_all(&mut self) {
        let ids: Vec<String> = self.mounts.keys().cloned().collect();
        for id in ids {
            self.unmount_drive(&id);
        }
    }

    fn resolve_mount_and_key(&self, win_path: &str) -> Option<(String, Arc<S3FileSystem>, String)> {
        let norm = win_path.trim().replace('/', "\\");
        let drive_prefix = norm.get(0..2)?;
        if !drive_prefix.ends_with(':') {
            return None;
        }
        let drive = self.persisted.drives.iter().find(|d| {
            let dl = d.drive_letter.trim_end_matches(':');
            format!("{dl}:").eq_ignore_ascii_case(drive_prefix)
        })?;
        let mount = self.mounts.get(&drive.id)?;
        let rel = norm.get(2..).unwrap_or("");
        let s3_key = mount.fs.resolve_s3_key_from_relative(rel);
        Some((drive.id.clone(), Arc::clone(&mount.fs), s3_key))
    }

    fn handle_shell_context(
        &mut self,
        action: &str,
        path: &str,
        webview: &wry::WebView,
        window: &tao::window::Window,
    ) -> serde_json::Value {
        let Some((drive_id, fs, s3_key)) = self.resolve_mount_and_key(path) else {
            self.log(format!("Context action '{action}': path is not on a mounted VPS3Drive ({path})."));
            return serde_json::json!({ "ok": false, "error": "Not a mounted VPS3Drive path" });
        };

        let bucket = fs.bucket().to_string();
        match action {
            "presign_1h" | "presign_24h" | "presign_7d" => {
                let secs = match action {
                    "presign_1h" => 3600,
                    "presign_24h" => 86_400,
                    _ => 604_800,
                };
                match fs.client().generate_presigned_url(&bucket, &s3_key, secs) {
                    Ok(url) => {
                        let _ = shell::copy_to_clipboard(&url);
                        self.log(format!("Copied Presigned URL ({action}) for s3://{bucket}/{s3_key}"));
                        let _ = webview.evaluate_script(&self.state_script());
                        serde_json::json!({ "ok": true, "clipboard": url })
                    }
                    Err(e) => {
                        self.log(format!("Presign failed: {e}"));
                        serde_json::json!({ "ok": false, "error": e })
                    }
                }
            }
            "copy_s3_uri" => {
                let uri = format!("s3://{bucket}/{s3_key}");
                let _ = shell::copy_to_clipboard(&uri);
                self.log(format!("Copied S3 URI: {uri}"));
                let _ = webview.evaluate_script(&self.state_script());
                serde_json::json!({ "ok": true, "clipboard": uri })
            }
            "copy_https_url" => {
                let url = fs.client().public_https_url(&bucket, &s3_key);
                let _ = shell::copy_to_clipboard(&url);
                self.log(format!("Copied HTTPS URL: {url}"));
                let _ = webview.evaluate_script(&self.state_script());
                serde_json::json!({ "ok": true, "clipboard": url })
            }
            "purge_cache" => {
                fs.purge_path_cache(&s3_key);
                shell::notify_explorer_refresh(path);
                self.log(format!("Purged cache & refreshed Explorer for {s3_key}"));
                let _ = webview.evaluate_script(&self.state_script());
                serde_json::json!({ "ok": true })
            }
            "open_versions" => {
                window.set_visible(true);
                window.set_focus();
                let d_json = serde_json::to_string(&drive_id).unwrap_or_else(|_| "\"\"".to_string());
                let k_json = serde_json::to_string(&s3_key).unwrap_or_else(|_| "\"\"".to_string());
                let _ = webview.evaluate_script(&format!(
                    "window.openVersionsForKey && window.openVersionsForKey({d_json}, {k_json});"
                ));
                serde_json::json!({ "ok": true })
            }
            _ => serde_json::json!({ "ok": false, "error": "Unknown action" }),
        }
    }
}

struct SharedFs(Arc<S3FileSystem>);

impl winfsp::filesystem::FileSystemContext for SharedFs {
    type FileContext = <S3FileSystem as winfsp::filesystem::FileSystemContext>::FileContext;

    fn get_volume_info(&self, out_volume_info: &mut winfsp::filesystem::VolumeInfo) -> winfsp::Result<()> {
        self.0.get_volume_info(out_volume_info)
    }

    fn get_security_by_name(
        &self,
        file_name: &winfsp::U16CStr,
        security_descriptor: Option<&mut [std::ffi::c_void]>,
        reparse_point_resolver: impl FnOnce(&winfsp::U16CStr) -> Option<winfsp::filesystem::FileSecurity>,
    ) -> winfsp::Result<winfsp::filesystem::FileSecurity> {
        self.0
            .get_security_by_name(file_name, security_descriptor, reparse_point_resolver)
    }

    fn open(
        &self,
        file_name: &winfsp::U16CStr,
        create_options: u32,
        granted_access: winfsp_sys::FILE_ACCESS_RIGHTS,
        file_info: &mut winfsp::filesystem::OpenFileInfo,
    ) -> winfsp::Result<Self::FileContext> {
        self.0.open(file_name, create_options, granted_access, file_info)
    }

    fn close(&self, context: Self::FileContext) {
        self.0.close(context)
    }

    fn create(
        &self,
        file_name: &winfsp::U16CStr,
        create_options: u32,
        granted_access: winfsp_sys::FILE_ACCESS_RIGHTS,
        file_attributes: winfsp_sys::FILE_FLAGS_AND_ATTRIBUTES,
        security_descriptor: Option<&[std::ffi::c_void]>,
        allocation_size: u64,
        extra_buffer: Option<&[u8]>,
        extra_buffer_is_reparse_point: bool,
        file_info: &mut winfsp::filesystem::OpenFileInfo,
    ) -> winfsp::Result<Self::FileContext> {
        self.0.create(
            file_name,
            create_options,
            granted_access,
            file_attributes,
            security_descriptor,
            allocation_size,
            extra_buffer,
            extra_buffer_is_reparse_point,
            file_info,
        )
    }

    fn cleanup(&self, context: &Self::FileContext, file_name: Option<&winfsp::U16CStr>, flags: u32) {
        self.0.cleanup(context, file_name, flags)
    }

    fn flush(
        &self,
        context: Option<&Self::FileContext>,
        file_info: &mut winfsp::filesystem::FileInfo,
    ) -> winfsp::Result<()> {
        self.0.flush(context, file_info)
    }

    fn get_file_info(
        &self,
        context: &Self::FileContext,
        file_info: &mut winfsp::filesystem::FileInfo,
    ) -> winfsp::Result<()> {
        self.0.get_file_info(context, file_info)
    }

    fn get_security(
        &self,
        context: &Self::FileContext,
        security_descriptor: Option<&mut [std::ffi::c_void]>,
    ) -> winfsp::Result<u64> {
        self.0.get_security(context, security_descriptor)
    }

    fn set_security(
        &self,
        context: &Self::FileContext,
        security_information: u32,
        modification_descriptor: winfsp::filesystem::ModificationDescriptor,
    ) -> winfsp::Result<()> {
        self.0
            .set_security(context, security_information, modification_descriptor)
    }

    fn set_basic_info(
        &self,
        context: &Self::FileContext,
        file_attributes: u32,
        creation_time: u64,
        last_access_time: u64,
        last_write_time: u64,
        last_change_time: u64,
        file_info: &mut winfsp::filesystem::FileInfo,
    ) -> winfsp::Result<()> {
        self.0.set_basic_info(
            context,
            file_attributes,
            creation_time,
            last_access_time,
            last_write_time,
            last_change_time,
            file_info,
        )
    }

    fn overwrite(
        &self,
        context: &Self::FileContext,
        file_attributes: winfsp_sys::FILE_FLAGS_AND_ATTRIBUTES,
        replace_file_attributes: bool,
        allocation_size: u64,
        extra_buffer: Option<&[u8]>,
        file_info: &mut winfsp::filesystem::FileInfo,
    ) -> winfsp::Result<()> {
        self.0.overwrite(
            context,
            file_attributes,
            replace_file_attributes,
            allocation_size,
            extra_buffer,
            file_info,
        )
    }

    fn read_directory(
        &self,
        context: &Self::FileContext,
        pattern: Option<&winfsp::U16CStr>,
        marker: winfsp::filesystem::DirMarker,
        buffer: &mut [u8],
    ) -> winfsp::Result<u32> {
        self.0.read_directory(context, pattern, marker, buffer)
    }

    fn rename(
        &self,
        context: &Self::FileContext,
        file_name: &winfsp::U16CStr,
        new_file_name: &winfsp::U16CStr,
        replace_if_exists: bool,
    ) -> winfsp::Result<()> {
        self.0.rename(context, file_name, new_file_name, replace_if_exists)
    }

    fn set_delete(
        &self,
        context: &Self::FileContext,
        file_name: &winfsp::U16CStr,
        delete_file: bool,
    ) -> winfsp::Result<()> {
        self.0.set_delete(context, file_name, delete_file)
    }

    fn set_file_size(
        &self,
        context: &Self::FileContext,
        new_size: u64,
        set_allocation_size: bool,
        file_info: &mut winfsp::filesystem::FileInfo,
    ) -> winfsp::Result<()> {
        self.0
            .set_file_size(context, new_size, set_allocation_size, file_info)
    }

    fn read(
        &self,
        context: &Self::FileContext,
        buffer: &mut [u8],
        offset: u64,
    ) -> winfsp::Result<u32> {
        self.0.read(context, buffer, offset)
    }

    fn write(
        &self,
        context: &Self::FileContext,
        buffer: &[u8],
        offset: u64,
        write_to_eof: bool,
        constrained_io: bool,
        file_info: &mut winfsp::filesystem::FileInfo,
    ) -> winfsp::Result<u32> {
        self.0
            .write(context, buffer, offset, write_to_eof, constrained_io, file_info)
    }
}

fn new_id() -> String {
    format!("{:x}", now_filetime())
}

fn is_startup_enabled() -> bool {
    Command::new("reg")
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            "VPS3DriveRust",
        ])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn set_startup_enabled(enable: bool, minimized: bool) {
    if enable {
        if let Ok(exe) = std::env::current_exe() {
            let val = if minimized {
                format!("\"{}\" --minimized", exe.display())
            } else {
                format!("\"{}\"", exe.display())
            };
            let _ = Command::new("reg")
                .args([
                    "add",
                    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                    "/v",
                    "VPS3DriveRust",
                    "/t",
                    "REG_SZ",
                    "/d",
                    &val,
                    "/f",
                ])
                .output();
        }
    } else {
        let _ = Command::new("reg")
            .args([
                "delete",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v",
                "VPS3DriveRust",
                "/f",
            ])
            .output();
    }
}

pub(crate) fn app_data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("VPS3Drive-Rust")
}

pub(crate) fn log_debug(msg: &str) {
    use std::io::Write;
    let dir = app_data_dir();
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("app.log"))
    {
        let _ = writeln!(f, "[{}] {}", chrono::Local::now().format("%H:%M:%S"), msg);
    }
}

fn show_webview2_missing_dialog(err: &str) {
    use windows::core::HSTRING;
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, IDYES, MB_ICONERROR, MB_YESNO};

    let msg = HSTRING::from(format!(
        "VPS3Drive requires Microsoft Edge WebView2 Runtime, which is missing or failed to initialize.\n\nDetails: {err}\n\nWould you like to download Microsoft Edge WebView2 Runtime now?"
    ));
    let title = HSTRING::from("VPS3Drive - WebView2 Runtime Required");
    let res = unsafe { MessageBoxW(None, &msg, &title, MB_YESNO | MB_ICONERROR) };
    if res == IDYES {
        let _ = Command::new("cmd")
            .args([
                "/c",
                "start",
                "",
                "https://go.microsoft.com/fwlink/p/?LinkId=2124703",
            ])
            .spawn();
    }
}

fn state_path() -> PathBuf {
    app_data_dir().join("state.json")
}

fn load_state() -> PersistedState {
    let path = state_path();
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_state(state: &PersistedState) -> Result<(), String> {
    let path = state_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_string_pretty(state).map_err(|e| e.to_string())?;
    std::fs::write(path, json).map_err(|e| e.to_string())
}

fn load_logo_rgba() -> (Vec<u8>, u32, u32) {
    let img = image::load_from_memory(LOGO_PNG)
        .expect("decode logo png")
        .resize_exact(64, 64, image::imageops::FilterType::Lanczos3)
        .into_rgba8();
    let (w, h) = img.dimensions();
    (img.into_raw(), w, h)
}

fn parse_semver3(s: &str) -> (u32, u32, u32) {
    let clean = s.trim().trim_start_matches(['v', 'V']);
    let mut parts = clean.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

fn detect_runtime_arch() -> &'static str {
    if let Ok(arch) = std::env::var("PROCESSOR_ARCHITEW6432")
        .or_else(|_| std::env::var("PROCESSOR_ARCHITECTURE"))
    {
        let a = arch.trim().to_ascii_uppercase();
        if a.contains("ARM64") || a.contains("AARCH64") {
            return "arm64";
        }
        if a == "AMD64" || a == "X86_64" {
            return "x64";
        }
    }
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    }
}

fn detect_is_portable() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| !dir.join("unins000.exe").exists()))
        .unwrap_or(false)
}

fn current_build_unix_secs() -> i64 {
    option_env!("VPS3DRIVE_BUILD_TS")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0)
}

fn parse_rfc3339_ts(s: &str) -> (i64, String) {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        let local_dt = dt.with_timezone(&chrono::Local);
        (
            dt.timestamp(),
            local_dt.format("%Y-%m-%d %H:%M").to_string(),
        )
    } else {
        (0, String::new())
    }
}

fn parse_github_release_for_target(
    body: &str,
    current: &str,
    current_build_ts: i64,
    arch: &str,
    is_portable: bool,
) -> Result<UpdateInfo, String> {
    let json: serde_json::Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let tag = json
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let html_url = json
        .get("html_url")
        .and_then(|v| v.as_str())
        .unwrap_or("https://github.com/vps3drive/vps3drive/releases")
        .to_string();
    let rel_pub_raw = json
        .get("published_at")
        .or_else(|| json.get("created_at"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let mut dl_url = None;
    let mut asset_size = 0u64;
    let mut asset_updated_raw = String::new();
    let mut resolved_portable = false;

    if let Some(assets) = json.get("assets").and_then(|v| v.as_array()) {
        let want_arm64 = arch.eq_ignore_ascii_case("arm64");

        if is_portable {
            for a in assets {
                if let Some(u) = a.get("browser_download_url").and_then(|v| v.as_str()) {
                    let lower = u.to_ascii_lowercase();
                    let is_arm_asset = lower.contains("arm64") || lower.contains("aarch64");
                    if lower.contains("portable")
                        && lower.ends_with(".zip")
                        && is_arm_asset == want_arm64
                    {
                        dl_url = Some(u.to_string());
                        asset_size = a.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
                        asset_updated_raw = a
                            .get("updated_at")
                            .or_else(|| a.get("created_at"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        resolved_portable = true;
                        break;
                    }
                }
            }
        }

        if dl_url.is_none() {
            for a in assets {
                if let Some(u) = a.get("browser_download_url").and_then(|v| v.as_str()) {
                    let lower = u.to_ascii_lowercase();
                    let is_arm_asset = lower.contains("arm64") || lower.contains("aarch64");
                    if lower.contains("rust")
                        && lower.ends_with(".exe")
                        && is_arm_asset == want_arm64
                    {
                        dl_url = Some(u.to_string());
                        asset_size = a.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
                        asset_updated_raw = a
                            .get("updated_at")
                            .or_else(|| a.get("created_at"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        break;
                    }
                }
            }
        }

        if dl_url.is_none() {
            for a in assets {
                if let Some(u) = a.get("browser_download_url").and_then(|v| v.as_str()) {
                    let lower = u.to_ascii_lowercase();
                    let is_arm_asset = lower.contains("arm64") || lower.contains("aarch64");
                    if lower.ends_with(".exe") && is_arm_asset == want_arm64 {
                        dl_url = Some(u.to_string());
                        asset_size = a.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
                        asset_updated_raw = a
                            .get("updated_at")
                            .or_else(|| a.get("created_at"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        break;
                    }
                }
            }
        }
    }

    let ts_source = if !asset_updated_raw.is_empty() {
        asset_updated_raw.as_str()
    } else {
        rel_pub_raw
    };
    let (asset_ts, published_at) = parse_rfc3339_ts(ts_source);

    let kind_label = if resolved_portable {
        format!("Portable ({arch})")
    } else {
        format!("Setup ({arch})")
    };

    let remote_ver = parse_semver3(&tag);
    let local_ver = parse_semver3(current);
    let newer_semver = !tag.is_empty() && remote_ver > local_ver;
    // Allow 240s buffer for CI packaging/upload right after `cargo build` so a fresh install never flags itself
    let is_rebuild = !tag.is_empty()
        && remote_ver == local_ver
        && current_build_ts > 0
        && asset_ts > current_build_ts + 240;
    let update_available = newer_semver || is_rebuild;

    Ok(UpdateInfo {
        update_available,
        is_rebuild,
        current_version: current.to_string(),
        latest_version: tag,
        download_url: dl_url.unwrap_or_else(|| html_url.clone()),
        html_url,
        asset_size_bytes: asset_size,
        package_kind: kind_label,
        published_at,
    })
}

fn check_github_updates() -> Result<UpdateInfo, String> {
    let current = env!("CARGO_PKG_VERSION");
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .get("https://api.github.com/repos/vps3drive/vps3drive/releases/latest")
        .header("User-Agent", format!("VPS3Drive-Rust/{current}"))
        .header("Accept", "application/vnd.github+json")
        .send()
        .map_err(|e| format!("Update check failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("GitHub API returned {}", resp.status()));
    }
    let body = resp.text().map_err(|e| e.to_string())?;
    parse_github_release_for_target(
        &body,
        current,
        current_build_unix_secs(),
        detect_runtime_arch(),
        detect_is_portable(),
    )
}

fn download_file_with_progress<F>(
    url: &str,
    dest_path: &std::path::Path,
    fallback_total: u64,
    cancel_flag: &std::sync::atomic::AtomicBool,
    mut on_progress: F,
) -> Result<u64, String>
where
    F: FnMut(u64, u64, f64),
{
    use std::io::{Read, Write};
    use std::sync::atomic::Ordering;

    let current = env!("CARGO_PKG_VERSION");
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    let mut resp = client
        .get(url)
        .header("User-Agent", format!("VPS3Drive-Rust/{current}"))
        .send()
        .map_err(|e| format!("Download connection failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("Download server returned HTTP {}", resp.status()));
    }

    let content_len = resp.content_length().unwrap_or(0);
    let total_bytes = if content_len > 0 {
        content_len
    } else {
        fallback_total
    };

    if let Some(parent) = dest_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let part_path = dest_path.with_extension("exe.part");
    let _ = std::fs::remove_file(&part_path);

    let mut file =
        std::fs::File::create(&part_path).map_err(|e| format!("Cannot create temp file: {e}"))?;

    on_progress(0, total_bytes, 0.0);

    let mut downloaded: u64 = 0;
    let mut buf = [0u8; 65536];
    let mut last_emit = std::time::Instant::now();

    loop {
        if cancel_flag.load(Ordering::Relaxed) {
            drop(file);
            let _ = std::fs::remove_file(&part_path);
            return Err("__CANCELLED__".to_string());
        }

        let n = match resp.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                drop(file);
                let _ = std::fs::remove_file(&part_path);
                return Err(format!("Network read error: {e}"));
            }
        };

        if let Err(e) = file.write_all(&buf[..n]) {
            drop(file);
            let _ = std::fs::remove_file(&part_path);
            return Err(format!("Disk write error: {e}"));
        }

        downloaded += n as u64;
        if last_emit.elapsed() >= std::time::Duration::from_millis(60) {
            let pct = if total_bytes > 0 {
                ((downloaded as f64 * 100.0) / (total_bytes as f64)).min(99.9)
            } else {
                0.0
            };
            on_progress(downloaded, total_bytes, pct);
            last_emit = std::time::Instant::now();
        }
    }

    if let Err(e) = file.flush() {
        drop(file);
        let _ = std::fs::remove_file(&part_path);
        return Err(format!("Flush error: {e}"));
    }
    drop(file);

    if downloaded == 0 {
        let _ = std::fs::remove_file(&part_path);
        return Err("Downloaded file is empty".to_string());
    }
    if content_len > 0 && downloaded != content_len {
        let _ = std::fs::remove_file(&part_path);
        return Err(format!(
            "Incomplete download ({downloaded} / {content_len} bytes)"
        ));
    }

    let _ = std::fs::remove_file(dest_path);
    std::fs::rename(&part_path, dest_path)
        .map_err(|e| format!("Failed to finalize installer file: {e}"))?;

    let final_total = if total_bytes > 0 {
        total_bytes.max(downloaded)
    } else {
        downloaded
    };
    on_progress(downloaded, final_total, 100.0);
    Ok(downloaded)
}

fn launch_installer(installer_path: &std::path::Path) -> Result<(), String> {
    use windows::core::HSTRING;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let verb = HSTRING::from("open");
    let file = HSTRING::from(installer_path.as_os_str());
    let params = HSTRING::from("/SILENT /CLOSEAPPLICATIONS");
    let res = unsafe { ShellExecuteW(None, &verb, &file, &params, None, SW_SHOWNORMAL) };
    let code = res.0 as isize;
    if code <= 32 {
        return Err(format!(
            "Installer launch was cancelled or failed (ShellExecute code {code})"
        ));
    }
    Ok(())
}

fn launch_portable_updater(zip_path: &std::path::Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let current_exe =
        std::env::current_exe().map_err(|e| format!("Cannot resolve current exe: {e}"))?;
    let app_dir = current_exe
        .parent()
        .ok_or_else(|| "Cannot resolve app directory".to_string())?;

    let stage_root = std::env::temp_dir().join(format!(
        "vps3drive_portable_upd_{}",
        std::process::id()
    ));
    let extract_dir = stage_root.join("extracted");
    let _ = std::fs::remove_dir_all(&stage_root);
    std::fs::create_dir_all(&extract_dir)
        .map_err(|e| format!("Cannot create staging directory: {e}"))?;

    let ps_script = format!(
        "Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
        zip_path.to_string_lossy().replace('\'', "''"),
        extract_dir.to_string_lossy().replace('\'', "''")
    );
    let status = Command::new("powershell")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps_script])
        .status()
        .map_err(|e| format!("Failed to invoke Expand-Archive: {e}"))?;
    if !status.success() {
        return Err("Failed to extract portable update archive.".to_string());
    }
    if !extract_dir.join("vps3drive-rust.exe").exists() {
        return Err("Extracted portable archive is missing vps3drive-rust.exe.".to_string());
    }

    let cmd_path = stage_root.join("apply_portable.cmd");
    let exe_name = current_exe
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("vps3drive-rust.exe");
    let script = format!(
        "@echo off\r\n\
         setlocal\r\n\
         set \"SRC={}\"\r\n\
         set \"DST={}\"\r\n\
         for /L %%i in (1,1,25) do (\r\n\
           copy /Y \"%SRC%\\vps3drive-rust.exe\" \"%DST%\\{}\" >nul 2>&1 && goto :ok\r\n\
           timeout /t 1 /nobreak >nul\r\n\
         )\r\n\
         exit /b 1\r\n\
         :ok\r\n\
         if exist \"%SRC%\\WebView2Loader.dll\" copy /Y \"%SRC%\\WebView2Loader.dll\" \"%DST%\\WebView2Loader.dll\" >nul 2>&1\r\n\
         if exist \"%SRC%\\winfsp-x64.dll\" copy /Y \"%SRC%\\winfsp-x64.dll\" \"%DST%\\winfsp-x64.dll\" >nul 2>&1\r\n\
         if exist \"%SRC%\\winfsp-a64.dll\" copy /Y \"%SRC%\\winfsp-a64.dll\" \"%DST%\\winfsp-a64.dll\" >nul 2>&1\r\n\
         start \"\" \"%DST%\\{}\"\r\n\
         let _ = del /F /Q \"{}\" >nul 2>&1\r\n\
         rd /S /Q \"%SRC%\" >nul 2>&1\r\n",
        extract_dir.display(),
        app_dir.display(),
        exe_name,
        exe_name,
        zip_path.display()
    );
    let script = script.replace("let _ = del", "del");
    std::fs::write(&cmd_path, script)
        .map_err(|e| format!("Failed to write portable update script: {e}"))?;

    Command::new("cmd")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["/c", &cmd_path.to_string_lossy()])
        .spawn()
        .map_err(|e| format!("Failed to start portable updater: {e}"))?;

    Ok(())
}

fn create_tray_icon() -> Icon {
    let (rgba, w, h) = load_logo_rgba();
    Icon::from_rgba(rgba, w, h).expect("tray icon")
}

fn create_window_icon() -> Option<tao::window::Icon> {
    let (rgba, w, h) = load_logo_rgba();
    tao::window::Icon::from_rgba(rgba, w, h).ok()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 4 && args[1] == "--ctx" {
        let action = &args[2];
        let path = &args[3];
        let _ = shell::send_ctx_command(action, path);
        return;
    }

    log_debug("Starting VPS3Drive (Rust)");
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    // Start local TCP IPC server for Explorer Context Menu commands
    {
        let ipc_proxy = proxy.clone();
        if let Ok(listener) = std::net::TcpListener::bind("127.0.0.1:0") {
            if let Ok(addr) = listener.local_addr() {
                shell::write_ipc_port(addr.port());
            }
            std::thread::spawn(move || {
                use std::io::{BufRead, BufReader, Write};
                for stream in listener.incoming().flatten() {
                    let p = ipc_proxy.clone();
                    std::thread::spawn(move || {
                        let mut reader = BufReader::new(stream);
                        let mut line = String::new();
                        if reader.read_line(&mut line).is_ok() {
                            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) {
                                let action = val.get("action").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                let path = val.get("path").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                let (tx, rx) = mpsc::channel();
                                if p.send_event(UserEvent::ShellContextCommand { action, path, reply_tx: tx }).is_ok() {
                                    if let Ok(reply) = rx.recv_timeout(std::time::Duration::from_secs(5)) {
                                        let mut s = reader.into_inner();
                                        let _ = writeln!(s, "{reply}");
                                        let _ = s.flush();
                                    }
                                }
                            }
                        }
                    });
                }
            });
        }
    }

    let start_minimized = std::env::args().any(|a| a.eq_ignore_ascii_case("--minimized"));
    let mut wb = WindowBuilder::new()
        .with_title("VPS3Drive")
        .with_visible(false)
        .with_inner_size(tao::dpi::LogicalSize::new(1020.0, 680.0))
        .with_min_inner_size(tao::dpi::LogicalSize::new(780.0, 520.0));
    if let Some(icon) = create_window_icon() {
        wb = wb.with_window_icon(Some(icon));
    }
    let window = wb.build(&event_loop).expect("Failed to create window");
    log_debug("Window created");

    let webview_dir = app_data_dir().join("webview2");
    let _ = std::fs::create_dir_all(&webview_dir);
    let mut web_context = WebContext::new(Some(webview_dir));

    let ipc_proxy = proxy.clone();
    let webview = match WebViewBuilder::with_web_context(&mut web_context)
        .with_custom_protocol("app".into(), |_id, req| {
            if req.uri().path() == "/logo.png" {
                Response::builder()
                    .header("Content-Type", "image/png")
                    .body(LOGO_PNG.to_vec().into())
                    .unwrap()
            } else {
                Response::builder()
                    .header("Content-Type", "text/html; charset=utf-8")
                    .body(HTML_UI.as_bytes().to_vec().into())
                    .unwrap()
            }
        })
        .with_url("http://app.localhost/")
        .with_background_color((243, 243, 243, 255))
        .with_ipc_handler(move |req| {
            let body = req.body().to_string();
            let cmd_name = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| {
                    v.get("type")
                        .or_else(|| v.get("cmd"))
                        .and_then(|c| c.as_str())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "unknown".to_string());
            if cmd_name != "get_transfers" {
                log_debug(&format!("IPC recv: {cmd_name}"));
            }
            let _ = ipc_proxy.send_event(UserEvent::IpcMessage(body));
        })
        .build(&window)
    {
        Ok(wv) => {
            if !start_minimized {
                window.set_visible(true);
            }
            wv
        }
        Err(err) => {
            log_debug(&format!("Failed to create WebView2: {err}"));
            show_webview2_missing_dialog(&err.to_string());
            return;
        }
    };
    log_debug("WebView2 created");

    let menu = Menu::new();
    let open_item = MenuItem::new("Open VPS3Drive", true, None);
    let mount_all_item = MenuItem::new("Mount All Drives", true, None);
    let unmount_all_item = MenuItem::new("Unmount All Drives", true, None);
    let exit_item = MenuItem::new("Exit", true, None);
    let open_id = open_item.id().clone();
    let mount_all_id = mount_all_item.id().clone();
    let unmount_all_id = unmount_all_item.id().clone();
    let exit_id = exit_item.id().clone();
    let _ = menu.append(&open_item);
    let _ = menu.append(&mount_all_item);
    let _ = menu.append(&unmount_all_item);
    let _ = menu.append(&exit_item);

    let _tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("VPS3Drive (Rust)")
        .with_icon(create_tray_icon())
        .build()
        .ok();

    let menu_proxy = proxy.clone();
    std::thread::spawn(move || {
        while let Ok(ev) = MenuEvent::receiver().recv() {
            if ev.id == open_id {
                let _ = menu_proxy.send_event(UserEvent::ShowWindow);
            } else if ev.id == mount_all_id {
                let _ = menu_proxy.send_event(UserEvent::MountAll);
            } else if ev.id == unmount_all_id {
                let _ = menu_proxy.send_event(UserEvent::UnmountAll);
            } else if ev.id == exit_id {
                let _ = menu_proxy.send_event(UserEvent::ExitApp);
                break;
            }
        }
    });

    let tray_proxy = proxy.clone();
    std::thread::spawn(move || {
        while let Ok(ev) = TrayIconEvent::receiver().recv() {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } = ev
            {
                let _ = tray_proxy.send_event(UserEvent::ShowWindow);
            }
        }
    });

    let mut ctrl = AppController::new();
    if ctrl.persisted.context_menu_enabled {
        if let Ok(exe) = std::env::current_exe() {
            let _ = shell::register_context_menu(&exe.to_string_lossy());
        }
    }
    if ctrl.persisted.auto_mount_on_startup {
        let auto_ids: Vec<String> = ctrl
            .persisted
            .drives
            .iter()
            .filter(|d| d.auto_mount)
            .map(|d| d.id.clone())
            .collect();
        for id in auto_ids {
            ctrl.mount_drive(&id, proxy.clone());
        }
    }

    let update_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let update_running = Arc::new(std::sync::atomic::AtomicBool::new(false));

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                if ctrl.persisted.minimize_to_tray && !ctrl.mounts.is_empty() {
                    log_debug("CloseRequested -> hiding to tray");
                    window.set_visible(false);
                } else {
                    log_debug("CloseRequested -> exiting");
                    ctrl.unmount_all();
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::UserEvent(ue) => match ue {
                UserEvent::ShowWindow => {
                    window.set_visible(true);
                    window.set_focus();
                }
                UserEvent::MountAll => {
                    let ids: Vec<String> = ctrl.persisted.drives.iter().map(|d| d.id.clone()).collect();
                    for id in ids {
                        ctrl.mount_drive(&id, proxy.clone());
                    }
                    let _ = webview.evaluate_script(&ctrl.state_script());
                }
                UserEvent::UnmountAll => {
                    ctrl.unmount_all();
                    let _ = webview.evaluate_script(&ctrl.state_script());
                }
                UserEvent::ExitApp => {
                    ctrl.unmount_all();
                    *control_flow = ControlFlow::Exit;
                }
                UserEvent::MountStarted(id, msg) => {
                    if let Some(m) = ctrl.mounts.get_mut(&id) {
                        m.status = "Mounted".to_string();
                    }
                    ctrl.log(msg);
                    let _ = webview.evaluate_script(&ctrl.state_script());
                }
                UserEvent::MountFailed(id, err) => {
                    ctrl.mounts.remove(&id);
                    ctrl.log(format!("Error: {err}"));
                    let _ = webview.evaluate_script(&ctrl.state_script());
                }
                UserEvent::MountStopped(msg) => {
                    ctrl.log(msg);
                    let _ = webview.evaluate_script(&ctrl.state_script());
                }
                UserEvent::BucketsLoaded(res) => {
                    let js = match res {
                        Ok(buckets) => {
                            let b_json = serde_json::to_string(&buckets).unwrap_or_else(|_| "[]".to_string());
                            format!("window.onBucketsLoaded({{ok:true,buckets:{b_json}}});")
                        }
                        Err(e) => {
                            let e_json = serde_json::to_string(&e).unwrap_or_else(|_| "\"error\"".to_string());
                            format!("window.onBucketsLoaded({{ok:false,error:{e_json}}});")
                        }
                    };
                    let _ = webview.evaluate_script(&js);
                }
                UserEvent::AccountTested(res) => {
                    let js = match res {
                        Ok(msg) => {
                            let m_json = serde_json::to_string(&msg).unwrap_or_else(|_| "\"OK\"".to_string());
                            format!("window.onAccountTested({{ok:true,message:{m_json}}});")
                        }
                        Err(e) => {
                            let e_json = serde_json::to_string(&e).unwrap_or_else(|_| "\"error\"".to_string());
                            format!("window.onAccountTested({{ok:false,error:{e_json}}});")
                        }
                    };
                    let _ = webview.evaluate_script(&js);
                }
                UserEvent::PrefixBrowsed(res) => {
                    let js = match res {
                        Ok(folders) => {
                            let f_json = serde_json::to_string(&folders).unwrap_or_else(|_| "[]".to_string());
                            format!("window.onPrefixBrowsed({{ok:true,folders:{f_json}}});")
                        }
                        Err(e) => {
                            let e_json = serde_json::to_string(&e).unwrap_or_else(|_| "\"error\"".to_string());
                            format!("window.onPrefixBrowsed({{ok:false,error:{e_json}}});")
                        }
                    };
                    let _ = webview.evaluate_script(&js);
                }
                UserEvent::UpdateChecked(manual, res) => {
                    let js = match res {
                        Ok(info) => {
                            let i_json = serde_json::to_string(&info).unwrap_or_else(|_| "{}".to_string());
                            format!("window.onUpdateChecked({manual}, true, {i_json});")
                        }
                        Err(e) => {
                            let e_json = serde_json::to_string(&e).unwrap_or_else(|_| "\"error\"".to_string());
                            format!("window.onUpdateChecked({manual}, false, {e_json});")
                        }
                    };
                    let _ = webview.evaluate_script(&js);
                }
                UserEvent::UpdateProgress(payload) => {
                    let p_json = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
                    let _ = webview.evaluate_script(&format!("window.onUpdateProgress({p_json});"));
                }
                UserEvent::LaunchInstaller {
                    path: installer_path,
                    is_portable_zip,
                } => {
                    let launch_res = if is_portable_zip {
                        launch_portable_updater(&installer_path)
                    } else {
                        launch_installer(&installer_path)
                    };
                    match launch_res {
                        Ok(()) => {
                            ctrl.log(format!(
                                "Applying update {} and restarting...",
                                installer_path.display()
                            ));
                            ctrl.unmount_all();
                            *control_flow = ControlFlow::Exit;
                        }
                        Err(err) => {
                            ctrl.log(format!("Update install failed: {err}"));
                            let payload = UpdateProgressPayload {
                                status: "error".to_string(),
                                version: String::new(),
                                downloaded_bytes: 0,
                                total_bytes: 0,
                                percent: 0.0,
                                error: Some(err),
                            };
                            if let Ok(p_json) = serde_json::to_string(&payload) {
                                let _ = webview.evaluate_script(&format!("window.onUpdateProgress({p_json});"));
                            }
                            let _ = webview.evaluate_script(&ctrl.state_script());
                        }
                    }
                }
                UserEvent::ShellContextCommand { action, path, reply_tx } => {
                    let reply = ctrl.handle_shell_context(&action, &path, &webview, &window);
                    let _ = reply_tx.send(reply);
                }
                UserEvent::VersionsLoaded(res) => {
                    let js = match res {
                        Ok(versions) => {
                            let v_json = serde_json::to_string(&versions).unwrap_or_else(|_| "[]".to_string());
                            format!("window.onVersionsLoaded({{ok:true,versions:{v_json}}});")
                        }
                        Err(e) => {
                            let e_json = serde_json::to_string(&e).unwrap_or_else(|_| "\"error\"".to_string());
                            format!("window.onVersionsLoaded({{ok:false,error:{e_json}}});")
                        }
                    };
                    let _ = webview.evaluate_script(&js);
                }
                UserEvent::VersionActionDone(res) => {
                    let js = match res {
                        Ok(msg) => {
                            ctrl.log(&msg);
                            let m_json = serde_json::to_string(&msg).unwrap_or_else(|_| "\"OK\"".to_string());
                            format!("window.onVersionActionDone({{ok:true,message:{m_json}}});")
                        }
                        Err(e) => {
                            ctrl.log(format!("Version action failed: {e}"));
                            let e_json = serde_json::to_string(&e).unwrap_or_else(|_| "\"error\"".to_string());
                            format!("window.onVersionActionDone({{ok:false,error:{e_json}}});")
                        }
                    };
                    let _ = webview.evaluate_script(&js);
                    let _ = webview.evaluate_script(&ctrl.state_script());
                }
                UserEvent::TrashLoaded(res) => {
                    let js = match res {
                        Ok(items) => {
                            let t_json = serde_json::to_string(&items).unwrap_or_else(|_| "[]".to_string());
                            format!("window.onTrashLoaded({{ok:true,items:{t_json}}});")
                        }
                        Err(e) => {
                            let e_json = serde_json::to_string(&e).unwrap_or_else(|_| "\"error\"".to_string());
                            format!("window.onTrashLoaded({{ok:false,error:{e_json}}});")
                        }
                    };
                    let _ = webview.evaluate_script(&js);
                }
                UserEvent::TrashActionDone(res) => {
                    let js = match res {
                        Ok(msg) => {
                            ctrl.log(&msg);
                            let m_json = serde_json::to_string(&msg).unwrap_or_else(|_| "\"OK\"".to_string());
                            format!("window.onTrashActionDone({{ok:true,message:{m_json}}});")
                        }
                        Err(e) => {
                            ctrl.log(format!("Trash action failed: {e}"));
                            let e_json = serde_json::to_string(&e).unwrap_or_else(|_| "\"error\"".to_string());
                            format!("window.onTrashActionDone({{ok:false,error:{e_json}}});")
                        }
                    };
                    let _ = webview.evaluate_script(&js);
                    let _ = webview.evaluate_script(&ctrl.state_script());
                }
                UserEvent::IpcMessage(raw) => {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                        let ty = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
                        match ty {
                            "ready" => {
                                let _ = webview.evaluate_script(&ctrl.state_script());
                                if ctrl.persisted.check_updates_on_startup {
                                    let p = proxy.clone();
                                    std::thread::spawn(move || {
                                        let _ = p.send_event(UserEvent::UpdateChecked(false, check_github_updates()));
                                    });
                                }
                            }
                            "check_updates" => {
                                let p = proxy.clone();
                                std::thread::spawn(move || {
                                    let _ = p.send_event(UserEvent::UpdateChecked(true, check_github_updates()));
                                });
                            }
                            "start_update" => {
                                use std::sync::atomic::Ordering;
                                let dl_url = val
                                    .get("url")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .trim()
                                    .to_string();
                                let ver = val
                                    .get("version")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("latest")
                                    .trim()
                                    .to_string();
                                let expected_size = val
                                    .get("size")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(0);

                                let lower_url = dl_url.to_ascii_lowercase();
                                let is_exe = lower_url.ends_with(".exe");
                                let is_zip = lower_url.ends_with(".zip");

                                if dl_url.is_empty() || (!is_exe && !is_zip) {
                                    if !dl_url.is_empty() {
                                        let _ = Command::new("cmd").args(["/c", "start", "", &dl_url]).spawn();
                                    }
                                } else if !update_running.swap(true, Ordering::SeqCst) {
                                    update_cancel.store(false, Ordering::SeqCst);
                                    let cancel_ref = Arc::clone(&update_cancel);
                                    let running_ref = Arc::clone(&update_running);
                                    let p = proxy.clone();
                                    ctrl.log(format!("Downloading update {ver}..."));
                                    let _ = webview.evaluate_script(&ctrl.state_script());

                                    std::thread::spawn(move || {
                                        let safe_ver: String = ver
                                            .chars()
                                            .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' })
                                            .collect();
                                        let ext = if is_zip { "zip" } else { "exe" };
                                        let dest = std::env::temp_dir()
                                            .join(format!("VPS3Drive-Rust-Update-{safe_ver}.{ext}"));

                                        let ver_cb = ver.clone();
                                        let p_cb = p.clone();
                                        let res = download_file_with_progress(
                                            &dl_url,
                                            &dest,
                                            expected_size,
                                            &cancel_ref,
                                            move |dl, tot, pct| {
                                                let _ = p_cb.send_event(UserEvent::UpdateProgress(
                                                    UpdateProgressPayload {
                                                        status: "downloading".to_string(),
                                                        version: ver_cb.clone(),
                                                        downloaded_bytes: dl,
                                                        total_bytes: tot,
                                                        percent: pct,
                                                        error: None,
                                                    },
                                                ));
                                            },
                                        );

                                        running_ref.store(false, Ordering::SeqCst);

                                        match res {
                                            Ok(bytes) => {
                                                let _ = p.send_event(UserEvent::UpdateProgress(
                                                    UpdateProgressPayload {
                                                        status: "installing".to_string(),
                                                        version: ver,
                                                        downloaded_bytes: bytes,
                                                        total_bytes: bytes,
                                                        percent: 100.0,
                                                        error: None,
                                                    },
                                                ));
                                                std::thread::sleep(std::time::Duration::from_millis(250));
                                                let _ = p.send_event(UserEvent::LaunchInstaller {
                                                    path: dest,
                                                    is_portable_zip: is_zip,
                                                });
                                            }
                                            Err(e) if e == "__CANCELLED__" => {
                                                let _ = p.send_event(UserEvent::UpdateProgress(
                                                    UpdateProgressPayload {
                                                        status: "cancelled".to_string(),
                                                        version: ver,
                                                        downloaded_bytes: 0,
                                                        total_bytes: 0,
                                                        percent: 0.0,
                                                        error: None,
                                                    },
                                                ));
                                            }
                                            Err(e) => {
                                                let _ = p.send_event(UserEvent::UpdateProgress(
                                                    UpdateProgressPayload {
                                                        status: "error".to_string(),
                                                        version: ver,
                                                        downloaded_bytes: 0,
                                                        total_bytes: 0,
                                                        percent: 0.0,
                                                        error: Some(e),
                                                    },
                                                ));
                                            }
                                        }
                                    });
                                }
                            }
                            "cancel_update" => {
                                update_cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                                ctrl.log("Update download cancelled by user.");
                                let _ = webview.evaluate_script(&ctrl.state_script());
                            }
                            "open_url" => {
                                if let Some(u) = val.get("url").and_then(|v| v.as_str()) {
                                    let _ = Command::new("cmd").args(["/c", "start", "", u]).spawn();
                                }
                            }
                            "hide_to_tray" => {
                                window.set_visible(false);
                            }
                            "clear_logs" => {
                                ctrl.logs.clear();
                                let _ = webview.evaluate_script(&ctrl.state_script());
                            }
                            "mount_drive" => {
                                if let Some(id) = val.get("id").and_then(|v| v.as_str()) {
                                    ctrl.mount_drive(id, proxy.clone());
                                    let _ = webview.evaluate_script(&ctrl.state_script());
                                }
                            }
                            "unmount_drive" => {
                                if let Some(id) = val.get("id").and_then(|v| v.as_str()) {
                                    ctrl.unmount_drive(id);
                                    let _ = webview.evaluate_script(&ctrl.state_script());
                                }
                            }
                            "open_drive" => {
                                if let Some(id) = val.get("id").and_then(|v| v.as_str()) {
                                    if let Some(d) = ctrl.persisted.drives.iter().find(|x| x.id == id) {
                                        let path = format!("{}\\", d.drive_letter.trim_end_matches('\\'));
                                        let _ = Command::new("explorer.exe").arg(path).spawn();
                                    }
                                }
                            }
                            "refresh_cache" => {
                                if let Some(id) = val.get("id").and_then(|v| v.as_str()) {
                                    if let Some(m) = ctrl.mounts.get(id) {
                                        m.fs.clear_cache();
                                        ctrl.log("Directory & metadata cache cleared.");
                                        let _ = webview.evaluate_script(&ctrl.state_script());
                                    }
                                }
                            }
                            "delete_drive" => {
                                if let Some(id) = val.get("id").and_then(|v| v.as_str()) {
                                    ctrl.unmount_drive(id);
                                    ctrl.persisted.drives.retain(|d| d.id != id);
                                    ctrl.save();
                                    let _ = webview.evaluate_script(&ctrl.state_script());
                                }
                            }
                            "save_drive" => {
                                if let Ok(mut d) = serde_json::from_value::<MappedDrive>(val["drive"].clone()) {
                                    if d.id.is_empty() {
                                        d.id = new_id();
                                        ctrl.persisted.drives.push(d);
                                    } else if let Some(existing) =
                                        ctrl.persisted.drives.iter_mut().find(|x| x.id == d.id)
                                    {
                                        *existing = d;
                                    }
                                    ctrl.save();
                                    let _ = webview.evaluate_script(&ctrl.state_script());
                                }
                            }
                            "save_account" => {
                                if let Ok(mut a) = serde_json::from_value::<StorageAccount>(val["account"].clone()) {
                                    if a.id.is_empty() {
                                        a.id = new_id();
                                        ctrl.persisted.accounts.push(a);
                                    } else if let Some(existing) =
                                        ctrl.persisted.accounts.iter_mut().find(|x| x.id == a.id)
                                    {
                                        *existing = a;
                                    }
                                    ctrl.save();
                                    let _ = webview.evaluate_script(&ctrl.state_script());
                                }
                            }
                            "delete_account" => {
                                if let Some(id) = val.get("id").and_then(|v| v.as_str()) {
                                    ctrl.persisted.accounts.retain(|a| a.id != id);
                                    ctrl.save();
                                    let _ = webview.evaluate_script(&ctrl.state_script());
                                }
                            }
                            "move_account" => {
                                if let (Some(id), Some(dir)) = (
                                    val.get("id").and_then(|v| v.as_str()),
                                    val.get("dir").and_then(|v| v.as_i64()),
                                ) {
                                    if let Some(idx) = ctrl.persisted.accounts.iter().position(|a| a.id == id) {
                                        let len = ctrl.persisted.accounts.len();
                                        if dir < 0 && idx > 0 {
                                            ctrl.persisted.accounts.swap(idx, idx - 1);
                                            ctrl.save();
                                        } else if dir > 0 && idx + 1 < len {
                                            ctrl.persisted.accounts.swap(idx, idx + 1);
                                            ctrl.save();
                                        }
                                        let _ = webview.evaluate_script(&ctrl.state_script());
                                    }
                                }
                            }
                            "mount_all" => {
                                let ids: Vec<String> = ctrl.persisted.drives.iter().map(|d| d.id.clone()).collect();
                                for id in ids {
                                    ctrl.mount_drive(&id, proxy.clone());
                                }
                                let _ = webview.evaluate_script(&ctrl.state_script());
                            }
                            "unmount_all" => {
                                ctrl.unmount_all();
                                let _ = webview.evaluate_script(&ctrl.state_script());
                            }
                            "exit_app" => {
                                shell::remove_ipc_port();
                                ctrl.unmount_all();
                                *control_flow = ControlFlow::Exit;
                            }
                            "save_headers" => {
                                if let Ok(hdrs) = serde_json::from_value::<Vec<CustomHeader>>(val["headers"].clone()) {
                                    ctrl.persisted.custom_headers = hdrs;
                                    ctrl.save();
                                    ctrl.log("Default HTTP headers saved.");
                                    let _ = webview.evaluate_script(&ctrl.state_script());
                                }
                            }
                            "save_options" => {
                                let sw = val["start_with_windows"].as_bool().unwrap_or(false);
                                let sm = val["start_minimized_on_windows_startup"].as_bool().unwrap_or(true);
                                ctrl.start_with_windows = sw;
                                ctrl.persisted.start_minimized_on_windows_startup = sm;
                                set_startup_enabled(sw, sm);
                                ctrl.persisted.auto_mount_on_startup = val["auto_mount_on_startup"].as_bool().unwrap_or(true);
                                ctrl.persisted.minimize_to_tray = val["minimize_to_tray"].as_bool().unwrap_or(false);
                                ctrl.persisted.check_updates_on_startup = val["check_updates_on_startup"].as_bool().unwrap_or(true);
                                ctrl.persisted.multipart_part_size_mb = (val["multipart_part_size_mb"].as_u64().unwrap_or(8) as usize).clamp(5, 128);
                                if let Some(v) = val["proxy_mode"].as_str() { ctrl.persisted.proxy_mode = v.to_string(); }
                                if let Some(v) = val["proxy_server"].as_str() { ctrl.persisted.proxy_server = v.to_string(); }
                                ctrl.persisted.proxy_port = val["proxy_port"].as_u64().unwrap_or(8080) as u16;
                                ctrl.persisted.proxy_requires_auth = val["proxy_requires_auth"].as_bool().unwrap_or(false);
                                if let Some(v) = val["proxy_username"].as_str() { ctrl.persisted.proxy_username = v.to_string(); }
                                ctrl.persisted.throttle_uploads = val["throttle_uploads"].as_bool().unwrap_or(false);
                                ctrl.persisted.max_upload_kbps = val["max_upload_kbps"].as_u64().unwrap_or(1024) as u32;
                                ctrl.persisted.throttle_downloads = val["throttle_downloads"].as_bool().unwrap_or(false);
                                ctrl.persisted.max_download_kbps = val["max_download_kbps"].as_u64().unwrap_or(2048) as u32;
                                ctrl.persisted.verify_upload_integrity = val["verify_upload_integrity"].as_bool().unwrap_or(true);
                                ctrl.persisted.verify_download_integrity = val["verify_download_integrity"].as_bool().unwrap_or(true);
                                ctrl.persisted.max_concurrent_uploads = val["max_concurrent_uploads"].as_u64().unwrap_or(4) as u32;
                                ctrl.persisted.max_concurrent_downloads = val["max_concurrent_downloads"].as_u64().unwrap_or(4) as u32;
                                ctrl.persisted.retry_count = val["retry_count"].as_u64().unwrap_or(3) as u32;
                                if let Some(v) = val["log_level"].as_str() { ctrl.persisted.log_level = v.to_string(); }
                                ctrl.persisted.log_retention_days = val["log_retention_days"].as_u64().unwrap_or(14) as u32;
                                ctrl.persisted.request_timeout_secs = val["request_timeout_secs"].as_u64().unwrap_or(60).clamp(5, 600);
                                ctrl.persisted.read_buffer_kb = val["read_buffer_kb"].as_u64().unwrap_or(256) as u32;
                                ctrl.persisted.disk_cache_enabled = val["disk_cache_enabled"].as_bool().unwrap_or(true);
                                ctrl.persisted.disk_cache_mb = val["disk_cache_mb"].as_u64().unwrap_or(2048).clamp(64, 65536);
                                ctrl.persisted.write_back_enabled = val["write_back_enabled"].as_bool().unwrap_or(true);
                                ctrl.persisted.prefetch_chunks = val["prefetch_chunks"].as_u64().unwrap_or(2).min(8);
                                let ctx_en = val["context_menu_enabled"].as_bool().unwrap_or(true);
                                if ctx_en != ctrl.persisted.context_menu_enabled {
                                    ctrl.persisted.context_menu_enabled = ctx_en;
                                    if ctx_en {
                                        if let Ok(exe) = std::env::current_exe() {
                                            let _ = shell::register_context_menu(&exe.to_string_lossy());
                                        }
                                    } else {
                                        let _ = shell::unregister_context_menu();
                                    }
                                }
                                ctrl.disk_cache.set_limits(ctrl.persisted.disk_cache_mb, ctrl.persisted.disk_cache_enabled);
                                ctrl.save();
                                ctrl.log("Options saved.");
                                let _ = webview.evaluate_script(&ctrl.state_script());
                            }
                            "get_transfers" => {
                                let snap = ctrl.transfer_tracker.snapshot();
                                let (bytes, chunks) = ctrl.disk_cache.stats();
                                let t_json = serde_json::to_string(&snap).unwrap_or_else(|_| "[]".to_string());
                                let _ = webview.evaluate_script(&format!(
                                    "window.onTransfersUpdate && window.onTransfersUpdate({t_json}, {bytes}, {chunks});"
                                ));
                            }
                            "clear_disk_cache" => {
                                ctrl.disk_cache.clear();
                                ctrl.log("Disk LRU read cache cleared.");
                                let _ = webview.evaluate_script(&ctrl.state_script());
                            }
                            "retry_transfer" => {
                                if let Some(tid) = val.get("id").and_then(|v| v.as_u64()) {
                                    if ctrl.write_back_queue.retry_failed(tid) {
                                        ctrl.log(format!("Retrying failed upload transfer #{tid}..."));
                                    } else {
                                        ctrl.log(format!("Cannot retry transfer #{tid}: staging file no longer available."));
                                    }
                                    let _ = webview.evaluate_script(&ctrl.state_script());
                                }
                            }
                            "toggle_context_menu" => {
                                let enable = val["enable"].as_bool().unwrap_or(false);
                                let res = if enable {
                                    let exe = std::env::current_exe()
                                        .map(|p| p.to_string_lossy().into_owned())
                                        .unwrap_or_default();
                                    shell::register_context_menu(&exe)
                                } else {
                                    shell::unregister_context_menu()
                                };
                                match res {
                                    Ok(()) => {
                                        ctrl.persisted.context_menu_enabled = enable;
                                        ctrl.save();
                                        ctrl.log(if enable {
                                            "Windows Explorer context menu registered."
                                        } else {
                                            "Windows Explorer context menu removed."
                                        });
                                    }
                                    Err(e) => ctrl.log(format!("Context menu error: {e}")),
                                }
                                let _ = webview.evaluate_script(&ctrl.state_script());
                            }
                            "list_versions" => {
                                if let Some(drive_id) = val.get("drive_id").and_then(|v| v.as_str()) {
                                    let prefix = val.get("prefix").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                    if let Some(drive) = ctrl.persisted.drives.iter().find(|d| d.id == drive_id).cloned() {
                                        if let Some(acct) = ctrl.persisted.accounts.iter().find(|a| a.id == drive.account_id).cloned() {
                                            let cfg = ctrl.build_s3_config(&acct);
                                            let bucket = drive.bucket.clone();
                                            let full_prefix = if prefix.is_empty() {
                                                drive.prefix.trim().trim_matches('/').to_string()
                                            } else {
                                                prefix
                                            };
                                            let p = proxy.clone();
                                            std::thread::spawn(move || {
                                                let res = S3Client::new(cfg)
                                                    .and_then(|c| c.list_object_versions(&bucket, &full_prefix));
                                                let _ = p.send_event(UserEvent::VersionsLoaded(res));
                                            });
                                        }
                                    }
                                }
                            }
                            "restore_version" => {
                                if let (Some(drive_id), Some(key), Some(vid)) = (
                                    val.get("drive_id").and_then(|v| v.as_str()),
                                    val.get("key").and_then(|v| v.as_str()),
                                    val.get("version_id").and_then(|v| v.as_str()),
                                ) {
                                    let is_dm = val.get("is_delete_marker").and_then(|v| v.as_bool()).unwrap_or(false);
                                    if let Some(drive) = ctrl.persisted.drives.iter().find(|d| d.id == drive_id).cloned() {
                                        if let Some(acct) = ctrl.persisted.accounts.iter().find(|a| a.id == drive.account_id).cloned() {
                                            if let Some(m) = ctrl.mounts.get(drive_id) {
                                                m.fs.purge_path_cache(key);
                                            }
                                            let cfg = ctrl.build_s3_config(&acct);
                                            let bucket = drive.bucket.clone();
                                            let k = key.to_string();
                                            let v = vid.to_string();
                                            let p = proxy.clone();
                                            std::thread::spawn(move || {
                                                let res = S3Client::new(cfg).and_then(|c| {
                                                    if is_dm {
                                                        c.delete_object_version(&bucket, &k, &v)?;
                                                        Ok(format!("Removed delete marker on {k}"))
                                                    } else {
                                                        c.restore_object_version(&bucket, &k, &v)?;
                                                        Ok(format!("Restored {k} to version {v}"))
                                                    }
                                                });
                                                let _ = p.send_event(UserEvent::VersionActionDone(res));
                                            });
                                        }
                                    }
                                }
                            }
                            "delete_version" => {
                                if let (Some(drive_id), Some(key), Some(vid)) = (
                                    val.get("drive_id").and_then(|v| v.as_str()),
                                    val.get("key").and_then(|v| v.as_str()),
                                    val.get("version_id").and_then(|v| v.as_str()),
                                ) {
                                    if let Some(drive) = ctrl.persisted.drives.iter().find(|d| d.id == drive_id).cloned() {
                                        if let Some(acct) = ctrl.persisted.accounts.iter().find(|a| a.id == drive.account_id).cloned() {
                                            if let Some(m) = ctrl.mounts.get(drive_id) {
                                                m.fs.purge_path_cache(key);
                                            }
                                            let cfg = ctrl.build_s3_config(&acct);
                                            let bucket = drive.bucket.clone();
                                            let k = key.to_string();
                                            let v = vid.to_string();
                                            let p = proxy.clone();
                                            std::thread::spawn(move || {
                                                let res = S3Client::new(cfg).and_then(|c| {
                                                    c.delete_object_version(&bucket, &k, &v)?;
                                                    Ok(format!("Deleted version {v} of {k}"))
                                                });
                                                let _ = p.send_event(UserEvent::VersionActionDone(res));
                                            });
                                        }
                                    }
                                }
                            }
                            "list_trash" => {
                                if let Some(drive_id) = val.get("drive_id").and_then(|v| v.as_str()) {
                                    if let Some(drive) = ctrl.persisted.drives.iter().find(|d| d.id == drive_id).cloned() {
                                        if let Some(acct) = ctrl.persisted.accounts.iter().find(|a| a.id == drive.account_id).cloned() {
                                            let cfg = ctrl.build_s3_config(&acct);
                                            let bucket = drive.bucket.clone();
                                            let clean_prefix = drive.prefix.trim().trim_matches('/').to_string();
                                            let trash_name = if drive.trash_prefix.trim().is_empty() {
                                                ".trash".to_string()
                                            } else {
                                                drive.trash_prefix.trim().trim_matches('/').to_string()
                                            };
                                            let trash_prefix = if clean_prefix.is_empty() {
                                                format!("{trash_name}/")
                                            } else {
                                                format!("{clean_prefix}/{trash_name}/")
                                            };
                                            let p = proxy.clone();
                                            std::thread::spawn(move || {
                                                let res = S3Client::new(cfg).and_then(|c| {
                                                    let mut all: Vec<S3Entry> = Vec::new();
                                                    let mut stack = vec![trash_prefix.clone()];
                                                    while let Some(pfx) = stack.pop() {
                                                        let (objs, folders) = c.list_objects(&bucket, &pfx)?;
                                                        all.extend(objs.into_iter().filter(|o| !o.is_dir));
                                                        stack.extend(folders);
                                                    }
                                                    let views = all
                                                        .into_iter()
                                                        .map(|o| {
                                                            let rel = o.key.strip_prefix(&trash_prefix).unwrap_or(&o.key);
                                                            // Format: <YYYYMMDDTHHMMSSZ>_<original_rel>
                                                            let orig_rel = if let Some(idx) = rel.find('_') {
                                                                &rel[idx + 1..]
                                                            } else {
                                                                rel
                                                            };
                                                            let original_key = if clean_prefix.is_empty() {
                                                                orig_rel.to_string()
                                                            } else {
                                                                format!("{clean_prefix}/{orig_rel}")
                                                            };
                                                            TrashEntryView {
                                                                key: o.key.clone(),
                                                                display_name: rel.to_string(),
                                                                original_key,
                                                                size: o.size,
                                                                last_modified_filetime: o.last_modified_filetime,
                                                            }
                                                        })
                                                        .collect::<Vec<_>>();
                                                    Ok(views)
                                                });
                                                let _ = p.send_event(UserEvent::TrashLoaded(res));
                                            });
                                        }
                                    }
                                }
                            }
                            "restore_trash_item" => {
                                if let (Some(drive_id), Some(trash_key), Some(orig_key)) = (
                                    val.get("drive_id").and_then(|v| v.as_str()),
                                    val.get("key").and_then(|v| v.as_str()),
                                    val.get("original_key").and_then(|v| v.as_str()),
                                ) {
                                    if let Some(drive) = ctrl.persisted.drives.iter().find(|d| d.id == drive_id).cloned() {
                                        if let Some(acct) = ctrl.persisted.accounts.iter().find(|a| a.id == drive.account_id).cloned() {
                                            if let Some(m) = ctrl.mounts.get(drive_id) {
                                                m.fs.purge_path_cache(orig_key);
                                                m.fs.purge_path_cache(trash_key);
                                            }
                                            let cfg = ctrl.build_s3_config(&acct);
                                            let bucket = drive.bucket.clone();
                                            let tk = trash_key.to_string();
                                            let ok = orig_key.to_string();
                                            let p = proxy.clone();
                                            std::thread::spawn(move || {
                                                let res = S3Client::new(cfg).and_then(|c| {
                                                    if c.copy_object(&bucket, &tk, &ok).is_err() {
                                                        let data = c.get_object(&bucket, &tk)?;
                                                        c.put_object(&bucket, &ok, &data)?;
                                                    }
                                                    c.delete_object(&bucket, &tk)?;
                                                    Ok(format!("Restored {ok} from Trash"))
                                                });
                                                let _ = p.send_event(UserEvent::TrashActionDone(res));
                                            });
                                        }
                                    }
                                }
                            }
                            "delete_trash_item" => {
                                if let (Some(drive_id), Some(trash_key)) = (
                                    val.get("drive_id").and_then(|v| v.as_str()),
                                    val.get("key").and_then(|v| v.as_str()),
                                ) {
                                    if let Some(drive) = ctrl.persisted.drives.iter().find(|d| d.id == drive_id).cloned() {
                                        if let Some(acct) = ctrl.persisted.accounts.iter().find(|a| a.id == drive.account_id).cloned() {
                                            if let Some(m) = ctrl.mounts.get(drive_id) {
                                                m.fs.purge_path_cache(trash_key);
                                            }
                                            let cfg = ctrl.build_s3_config(&acct);
                                            let bucket = drive.bucket.clone();
                                            let tk = trash_key.to_string();
                                            let p = proxy.clone();
                                            std::thread::spawn(move || {
                                                let res = S3Client::new(cfg).and_then(|c| {
                                                    c.delete_object(&bucket, &tk)?;
                                                    Ok(format!("Permanently deleted {tk}"))
                                                });
                                                let _ = p.send_event(UserEvent::TrashActionDone(res));
                                            });
                                        }
                                    }
                                }
                            }
                            "empty_trash" => {
                                if let Some(drive_id) = val.get("drive_id").and_then(|v| v.as_str()) {
                                    if let Some(drive) = ctrl.persisted.drives.iter().find(|d| d.id == drive_id).cloned() {
                                        if let Some(acct) = ctrl.persisted.accounts.iter().find(|a| a.id == drive.account_id).cloned() {
                                            let cfg = ctrl.build_s3_config(&acct);
                                            let bucket = drive.bucket.clone();
                                            let clean_prefix = drive.prefix.trim().trim_matches('/').to_string();
                                            let trash_name = if drive.trash_prefix.trim().is_empty() {
                                                ".trash".to_string()
                                            } else {
                                                drive.trash_prefix.trim().trim_matches('/').to_string()
                                            };
                                            let trash_prefix = if clean_prefix.is_empty() {
                                                format!("{trash_name}/")
                                            } else {
                                                format!("{clean_prefix}/{trash_name}/")
                                            };
                                            if let Some(m) = ctrl.mounts.get(drive_id) {
                                                m.fs.purge_path_cache(&trash_prefix);
                                            }
                                            let p = proxy.clone();
                                            std::thread::spawn(move || {
                                                let res = S3Client::new(cfg).and_then(|c| {
                                                    let mut stack = vec![trash_prefix];
                                                    let mut count = 0usize;
                                                    while let Some(pfx) = stack.pop() {
                                                        let (objs, folders) = c.list_objects(&bucket, &pfx)?;
                                                        for o in objs {
                                                            c.delete_object(&bucket, &o.key)?;
                                                            count += 1;
                                                        }
                                                        stack.extend(folders);
                                                    }
                                                    Ok(format!("Emptied Trash ({count} item(s) deleted)"))
                                                });
                                                let _ = p.send_event(UserEvent::TrashActionDone(res));
                                            });
                                        }
                                    }
                                }
                            }
                            "test_account" => {
                                if let Ok(acct) = serde_json::from_value::<StorageAccount>(val["account"].clone()) {
                                    let cfg = ctrl.build_s3_config(&acct);
                                    let p = proxy.clone();
                                    std::thread::spawn(move || {
                                        let t0 = std::time::Instant::now();
                                        let res = S3Client::new(cfg)
                                            .and_then(|c| c.list_buckets())
                                            .map(|b| format!("Connected ({} ms) Ã¢â‚¬â€ {} bucket(s) found", t0.elapsed().as_millis(), b.len()));
                                        let _ = p.send_event(UserEvent::AccountTested(res));
                                    });
                                }
                            }
                            "browse_prefix" => {
                                if let (Some(aid), Some(bucket)) = (
                                    val.get("account_id").and_then(|v| v.as_str()),
                                    val.get("bucket").and_then(|v| v.as_str()),
                                ) {
                                    let prefix = val.get("prefix").and_then(|v| v.as_str()).unwrap_or("").to_string();
                                    let bucket = bucket.to_string();
                                    if let Some(acct) = ctrl.persisted.accounts.iter().find(|a| a.id == aid).cloned() {
                                        let cfg = ctrl.build_s3_config(&acct);
                                        let p = proxy.clone();
                                        std::thread::spawn(move || {
                                            let res = S3Client::new(cfg).and_then(|c| {
                                                let (_, folders) = c.list_objects(&bucket, &prefix)?;
                                                Ok(folders)
                                            });
                                            let _ = p.send_event(UserEvent::PrefixBrowsed(res));
                                        });
                                    }
                                }
                            }
                            "load_buckets" => {
                                if let Some(aid) = val.get("account_id").and_then(|v| v.as_str()) {
                                    if let Some(acct) = ctrl.persisted.accounts.iter().find(|a| a.id == aid).cloned() {
                                        let cfg = ctrl.build_s3_config(&acct);
                                        let p = proxy.clone();
                                        std::thread::spawn(move || {
                                            let res = S3Client::new(cfg).and_then(|c| c.list_buckets());
                                            let _ = p.send_event(UserEvent::BucketsLoaded(res));
                                        });
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            },
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn test_parse_github_release_auto_detects_arch_edition_and_upload_time() {
        let sample = r#"{
            "tag_name": "v1.2.0",
            "published_at": "2026-12-03T10:00:00Z",
            "html_url": "https://github.com/vps3drive/vps3drive/releases/tag/v1.2.0",
            "assets": [
                {
                    "name": "VPS3Drive-Rust-Setup-v1.2.0_arm64.exe",
                    "size": 4900000,
                    "updated_at": "2026-12-03T10:01:00Z",
                    "browser_download_url": "https://example.com/VPS3Drive-Rust-Setup-v1.2.0_arm64.exe"
                },
                {
                    "name": "VPS3Drive-Rust-v1.2.0-win-arm64-portable.zip",
                    "size": 3400000,
                    "updated_at": "2026-12-03T10:01:00Z",
                    "browser_download_url": "https://example.com/VPS3Drive-Rust-v1.2.0-win-arm64-portable.zip"
                },
                {
                    "name": "VPS3Drive-Rust-v1.2.0-win-x64-portable.zip",
                    "size": 3534814,
                    "updated_at": "2026-12-03T10:01:00Z",
                    "browser_download_url": "https://example.com/VPS3Drive-Rust-v1.2.0-win-x64-portable.zip"
                },
                {
                    "name": "VPS3Drive-Rust-Setup-v1.2.0.exe",
                    "size": 5148465,
                    "updated_at": "2026-12-03T10:01:00Z",
                    "browser_download_url": "https://example.com/VPS3Drive-Rust-Setup-v1.2.0.exe"
                }
            ]
        }"#;

        let (asset_ts, _) = parse_rfc3339_ts("2026-12-03T10:01:00Z");

        // 1. x64 Setup
        let x64_setup =
            parse_github_release_for_target(sample, "1.1.2", asset_ts - 3600, "x64", false)
                .unwrap();
        assert!(x64_setup.update_available);
        assert!(!x64_setup.is_rebuild);
        assert_eq!(x64_setup.package_kind, "Setup (x64)");
        assert_eq!(
            x64_setup.download_url,
            "https://example.com/VPS3Drive-Rust-Setup-v1.2.0.exe"
        );
        assert_eq!(x64_setup.asset_size_bytes, 5_148_465);

        // 2. arm64 Setup
        let arm_setup =
            parse_github_release_for_target(sample, "1.1.2", asset_ts - 3600, "arm64", false)
                .unwrap();
        assert_eq!(arm_setup.package_kind, "Setup (arm64)");
        assert_eq!(
            arm_setup.download_url,
            "https://example.com/VPS3Drive-Rust-Setup-v1.2.0_arm64.exe"
        );

        // 3. x64 Portable
        let x64_port =
            parse_github_release_for_target(sample, "1.1.2", asset_ts - 3600, "x64", true)
                .unwrap();
        assert_eq!(x64_port.package_kind, "Portable (x64)");
        assert_eq!(
            x64_port.download_url,
            "https://example.com/VPS3Drive-Rust-v1.2.0-win-x64-portable.zip"
        );

        // 4. arm64 Portable
        let arm_port =
            parse_github_release_for_target(sample, "1.1.2", asset_ts - 3600, "arm64", true)
                .unwrap();
        assert_eq!(arm_port.package_kind, "Portable (arm64)");
        assert_eq!(
            arm_port.download_url,
            "https://example.com/VPS3Drive-Rust-v1.2.0-win-arm64-portable.zip"
        );

        // 5. Same version (1.2.0 == 1.2.0) built 60s before upload -> NO false-positive update
        let same_build =
            parse_github_release_for_target(sample, "1.2.0", asset_ts - 60, "x64", false).unwrap();
        assert!(!same_build.update_available);
        assert!(!same_build.is_rebuild);

        // 6. Same version (1.2.0 == 1.2.0), but release asset was re-uploaded 15 minutes AFTER local build -> triggers rebuild update!
        let reuploaded_hotfix =
            parse_github_release_for_target(sample, "1.2.0", asset_ts - 900, "x64", false).unwrap();
        assert!(reuploaded_hotfix.update_available);
        assert!(reuploaded_hotfix.is_rebuild);
        assert!(!reuploaded_hotfix.published_at.is_empty());
    }

    #[test]
    fn test_download_file_with_progress_streams_chunks_and_reports_mb_percent() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let port = listener.local_addr().unwrap().port();
        let total_size: usize = 3 * 1024 * 1024 + 250_000; // ~3.24 MB

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut req_buf = [0u8; 2048];
            let _ = stream.read(&mut req_buf);

            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {total_size}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(header.as_bytes()).unwrap();

            let chunk = vec![0x5Au8; 131_072];
            let mut sent = 0usize;
            while sent < total_size {
                let n = (total_size - sent).min(chunk.len());
                stream.write_all(&chunk[..n]).unwrap();
                sent += n;
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            stream.flush().unwrap();
        });

        let dest = std::env::temp_dir().join(format!(
            "vps3drive_test_dl_{}.exe",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&dest);
        let cancel = AtomicBool::new(false);
        let mut events: Vec<(u64, u64, f64)> = Vec::new();

        let bytes = download_file_with_progress(
            &format!("http://127.0.0.1:{port}/Setup.exe"),
            &dest,
            0,
            &cancel,
            |dl, tot, pct| {
                events.push((dl, tot, pct));
            },
        )
        .expect("download should succeed");

        server.join().unwrap();

        assert_eq!(bytes, total_size as u64);
        assert!(dest.exists(), "final .exe should exist");
        assert!(
            !dest.with_extension("exe.part").exists(),
            ".part file should be cleaned/renamed"
        );
        assert_eq!(std::fs::metadata(&dest).unwrap().len(), total_size as u64);

        assert!(
            events.len() >= 3,
            "expected initial, intermediate, and 100% progress callbacks, got {}",
            events.len()
        );
        assert_eq!(events.first().unwrap(), &(0, total_size as u64, 0.0));
        assert_eq!(
            events.last().unwrap(),
            &(total_size as u64, total_size as u64, 100.0)
        );
        for w in events.windows(2) {
            assert!(w[1].0 >= w[0].0, "downloaded bytes must be monotonic");
            assert!(w[1].2 >= w[0].2, "percentage must be monotonic");
        }

        let _ = std::fs::remove_file(&dest);
    }

    #[test]
    fn test_download_cancel_cleans_up_part_file() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let port = listener.local_addr().unwrap().port();
        let total_size: usize = 4 * 1024 * 1024;

        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf);
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {total_size}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(header.as_bytes());
                let chunk = vec![0xAAu8; 65_536];
                for _ in 0..32 {
                    if stream.write_all(&chunk).is_err() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
        });

        let dest = std::env::temp_dir().join(format!(
            "vps3drive_test_cancel_{}.exe",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&dest);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_cb = Arc::clone(&cancel);

        let res = download_file_with_progress(
            &format!("http://127.0.0.1:{port}/Setup.exe"),
            &dest,
            0,
            &cancel,
            move |dl, _, _| {
                if dl >= 131_072 {
                    cancel_cb.store(true, Ordering::SeqCst);
                }
            },
        );

        let _ = server.join();
        assert_eq!(res.unwrap_err(), "__CANCELLED__");
        assert!(!dest.exists());
        assert!(!dest.with_extension("exe.part").exists());
    }
}
