use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use tauri::{AppHandle, Emitter};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

use crate::hardware::get_pipes_local_dir;

const MIN_DISK_BUFFER_BYTES: u64 = 5 * 1_073_741_824; // 5 GB safety buffer

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModuleFileSpec {
    pub file_name: String,
    pub url: String,
    pub size_bytes: u64,
    pub sha256: Option<String>,
    pub subdir: String, // "models/text" | "models/image" | "models/audio" | "runtimes"
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModuleInstallManifest {
    pub module_id: String,
    pub title: String,
    pub category: String, // "text" | "image" | "audio" | "runtime"
    pub runtime_id: String,
    pub source_pipe: Option<String>,
    pub total_size_bytes: u64,
    pub files: Vec<ModuleFileSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadItemState {
    pub module_id: String,
    pub title: String,
    pub category: String,
    pub runtime_id: String,
    pub source_pipe: Option<String>,
    pub status: String, // "queued" | "downloading" | "verifying" | "ready" | "paused" | "error"
    pub bytes_downloaded: u64,
    pub total_bytes: u64,
    pub speed_mbps: f64,
    pub eta_seconds: Option<u64>,
    pub active_file: String,
    pub error: Option<String>,
    pub installed_paths: Vec<String>,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadsSnapshot {
    pub items: Vec<DownloadItemState>,
    pub vault_dir: String,
}

struct DownloadRegistry {
    items: Mutex<HashMap<String, DownloadItemState>>,
    cancel_flags: Mutex<HashMap<String, Arc<AtomicBool>>>,
    pause_flags: Mutex<HashMap<String, Arc<AtomicBool>>>,
}

static REGISTRY: OnceLock<DownloadRegistry> = OnceLock::new();

fn registry() -> &'static DownloadRegistry {
    REGISTRY.get_or_init(|| {
        let initial = load_persisted_state().unwrap_or_default();
        DownloadRegistry {
            items: Mutex::new(initial),
            cancel_flags: Mutex::new(HashMap::new()),
            pause_flags: Mutex::new(HashMap::new()),
        }
    })
}

fn state_file_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".pipes")
        .join("downloads.json")
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn load_persisted_state() -> Result<HashMap<String, DownloadItemState>, String> {
    let path = state_file_path();
    if !path.exists() {
        return Ok(HashMap::new());
    }
    let raw = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let mut map: HashMap<String, DownloadItemState> =
        serde_json::from_str(&raw).unwrap_or_default();

    // Any item that was mid-download when the app closed is marked paused so it can resume cleanly.
    for item in map.values_mut() {
        if item.status == "downloading" || item.status == "queued" || item.status == "verifying" {
            item.status = "paused".to_string();
            item.speed_mbps = 0.0;
            item.eta_seconds = None;
        }
    }
    Ok(map)
}

async fn persist_state(map: &HashMap<String, DownloadItemState>) {
    let path = state_file_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(map) {
        let _ = tokio::fs::write(&path, json).await;
    }
}

fn sanitize_relative_segment(seg: &str) -> Result<String, String> {
    let trimmed = seg.trim();
    if trimmed.is_empty()
        || trimmed.contains("..")
        || trimmed.contains('\0')
        || trimmed.contains(':')
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
    {
        return Err(format!("Unsafe path segment: {}", seg));
    }
    Ok(trimmed.replace('\\', "/"))
}

fn validate_download_url(raw_url: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(raw_url.trim())
        .map_err(|_| format!("Invalid download URL: {}", raw_url))?;
    if parsed.scheme() != "https" {
        return Err("Only HTTPS download URLs are permitted.".to_string());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "Download URL missing host.".to_string())?
        .to_lowercase();

    let allowed = host == "huggingface.co"
        || host.ends_with(".huggingface.co")
        || host == "hf.co"
        || host.ends_with(".hf.co")
        || host == "github.com"
        || host == "objects.githubusercontent.com"
        || host == "pipes.pink"
        || host.ends_with(".pipes.pink");

    if !allowed {
        return Err(format!(
            "Blocked untrusted download host '{}'. Only Hugging Face, GitHub Releases, and Pipes hosts are allowed.",
            host
        ));
    }
    Ok(())
}

fn resolve_target_path(subdir: &str, file_name: &str) -> Result<PathBuf, String> {
    let safe_sub = sanitize_relative_segment(subdir)?;
    let safe_name = sanitize_relative_segment(file_name)?;
    let root = get_pipes_local_dir();
    let candidate = root.join(safe_sub).join(safe_name);
    if !candidate.starts_with(&root) {
        return Err("Resolved path escapes Pipes_Local vault.".to_string());
    }
    Ok(candidate)
}

fn check_disk_space(required_bytes: u64) -> Result<(), String> {
    use sysinfo::Disks;
    let vault = get_pipes_local_dir();
    let disks = Disks::new_with_refreshed_list();
    let mut best_len = 0usize;
    let mut available = 0u64;

    for disk in disks.list() {
        let mount = disk.mount_point();
        if vault.starts_with(mount) && mount.as_os_str().len() >= best_len {
            best_len = mount.as_os_str().len();
            available = disk.available_space();
        }
    }

    if available == 0 {
        if let Some(first) = disks.list().first() {
            available = first.available_space();
        }
    }

    let needed = required_bytes.saturating_add(MIN_DISK_BUFFER_BYTES);
    if available > 0 && available < needed {
        let avail_gb = available as f64 / 1_073_741_824.0;
        let need_gb = needed as f64 / 1_073_741_824.0;
        return Err(format!(
            "Not enough free disk space ({:.1} GB free; need at least {:.1} GB including a 5 GB safety buffer).",
            avail_gb, need_gb
        ));
    }
    Ok(())
}

async fn verify_sha256_file(path: &Path, expected_hex: &str) -> Result<bool, String> {
    let expected = expected_hex.trim().to_lowercase();
    if expected.is_empty() {
        return Ok(true);
    }
    let path_owned = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<bool, String> {
        use std::io::Read;
        let mut file = std::fs::File::open(&path_owned).map_err(|e| e.to_string())?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 65536];
        loop {
            let n = file.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        let digest: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect();
        Ok(digest == expected)
    })
    .await
    .map_err(|e| e.to_string())?
}

async fn update_and_emit(app: &AppHandle, state: DownloadItemState) {
    let reg = registry();
    {
        let mut map = reg.items.lock().await;
        map.insert(state.module_id.clone(), state.clone());
        persist_state(&map).await;
    }
    let _ = app.emit("pipes:download-progress", &state);
    if state.status == "ready" {
        let _ = app.emit("pipes:module-ready", &state);
    }
}

#[tauri::command]
pub async fn list_downloads_and_modules() -> Result<DownloadsSnapshot, String> {
    let reg = registry();
    let map = reg.items.lock().await;
    let mut items: Vec<DownloadItemState> = map.values().cloned().collect();
    items.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms));
    Ok(DownloadsSnapshot {
        items,
        vault_dir: get_pipes_local_dir().to_string_lossy().to_string(),
    })
}

#[tauri::command]
pub async fn enqueue_module_install(
    app: AppHandle,
    manifest: ModuleInstallManifest,
) -> Result<DownloadItemState, String> {
    if manifest.files.is_empty() {
        return Err("Module manifest contains no files to download.".to_string());
    }

    for f in &manifest.files {
        validate_download_url(&f.url)?;
        resolve_target_path(&f.subdir, &f.file_name)?;
    }

    let total_bytes: u64 = if manifest.total_size_bytes > 0 {
        manifest.total_size_bytes
    } else {
        manifest.files.iter().map(|f| f.size_bytes).sum()
    };

    check_disk_space(total_bytes)?;

    let cancel_flag = Arc::new(AtomicBool::new(false));
    let pause_flag = Arc::new(AtomicBool::new(false));
    {
        let reg = registry();
        reg.cancel_flags
            .lock()
            .await
            .insert(manifest.module_id.clone(), cancel_flag.clone());
        reg.pause_flags
            .lock()
            .await
            .insert(manifest.module_id.clone(), pause_flag.clone());
    }

    let initial = DownloadItemState {
        module_id: manifest.module_id.clone(),
        title: manifest.title.clone(),
        category: manifest.category.clone(),
        runtime_id: manifest.runtime_id.clone(),
        source_pipe: manifest.source_pipe.clone(),
        status: "queued".to_string(),
        bytes_downloaded: 0,
        total_bytes,
        speed_mbps: 0.0,
        eta_seconds: None,
        active_file: manifest.files[0].file_name.clone(),
        error: None,
        installed_paths: Vec::new(),
        updated_at_ms: now_ms(),
    };

    update_and_emit(&app, initial.clone()).await;

    let app_bg = app.clone();
    tauri::async_runtime::spawn(async move {
        run_module_download(app_bg, manifest, cancel_flag, pause_flag).await;
    });

    Ok(initial)
}

async fn run_module_download(
    app: AppHandle,
    manifest: ModuleInstallManifest,
    cancel_flag: Arc<AtomicBool>,
    pause_flag: Arc<AtomicBool>,
) {
    let client = match reqwest::Client::builder()
        .user_agent("PipesDesktop/0.2.0")
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            let err_state = DownloadItemState {
                module_id: manifest.module_id,
                title: manifest.title,
                category: manifest.category,
                runtime_id: manifest.runtime_id,
                source_pipe: manifest.source_pipe,
                status: "error".to_string(),
                bytes_downloaded: 0,
                total_bytes: manifest.total_size_bytes,
                speed_mbps: 0.0,
                eta_seconds: None,
                active_file: String::new(),
                error: Some(e.to_string()),
                installed_paths: Vec::new(),
                updated_at_ms: now_ms(),
            };
            update_and_emit(&app, err_state).await;
            return;
        }
    };

    let total_bytes: u64 = if manifest.total_size_bytes > 0 {
        manifest.total_size_bytes
    } else {
        manifest.files.iter().map(|f| f.size_bytes).sum()
    };

    let mut completed_bytes: u64 = 0;
    let mut installed_paths: Vec<String> = Vec::new();
    let started_at = std::time::Instant::now();
    let mut bytes_this_session: u64 = 0;

    for file_spec in &manifest.files {
        let final_path = match resolve_target_path(&file_spec.subdir, &file_spec.file_name) {
            Ok(p) => p,
            Err(e) => {
                emit_error(&app, &manifest, completed_bytes, total_bytes, &file_spec.file_name, e).await;
                return;
            }
        };

        if let Some(parent) = final_path.parent() {
            if let Err(e) = tokio::fs::create_dir_all(parent).await {
                emit_error(&app, &manifest, completed_bytes, total_bytes, &file_spec.file_name, e.to_string()).await;
                return;
            }
        }

        // Skip if final file already exists and matches expected size/hash
        if final_path.exists() {
            if let Ok(meta) = tokio::fs::metadata(&final_path).await {
                if file_spec.size_bytes == 0 || meta.len() == file_spec.size_bytes {
                    completed_bytes = completed_bytes.saturating_add(meta.len());
                    installed_paths.push(final_path.to_string_lossy().to_string());
                    continue;
                }
            }
        }

        let part_path = PathBuf::from(format!("{}.part", final_path.to_string_lossy()));
        let existing_len = tokio::fs::metadata(&part_path)
            .await
            .map(|m| m.len())
            .unwrap_or(0);

        let mut req = client.get(&file_spec.url);
        if existing_len > 0 {
            req = req.header("Range", format!("bytes={}-", existing_len));
        }

        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                emit_error(&app, &manifest, completed_bytes + existing_len, total_bytes, &file_spec.file_name, format!("Network error: {}", e)).await;
                return;
            }
        };

        if !resp.status().is_success() && resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            emit_error(
                &app,
                &manifest,
                completed_bytes + existing_len,
                total_bytes,
                &file_spec.file_name,
                format!("Download server returned HTTP {}", resp.status()),
            )
            .await;
            return;
        }

        let is_resumed = resp.status() == reqwest::StatusCode::PARTIAL_CONTENT && existing_len > 0;
        let mut file_downloaded = if is_resumed { existing_len } else { 0 };

        let mut out_file = match if is_resumed {
            tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&part_path)
                .await
        } else {
            tokio::fs::File::create(&part_path).await
        } {
            Ok(f) => f,
            Err(e) => {
                emit_error(&app, &manifest, completed_bytes, total_bytes, &file_spec.file_name, e.to_string()).await;
                return;
            }
        };

        let mut stream = resp.bytes_stream();
        let mut last_emit = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(1))
            .unwrap_or_else(std::time::Instant::now);

        while let Some(chunk_res) = stream.next().await {
            if cancel_flag.load(Ordering::Relaxed) {
                let _ = out_file.flush().await;
                drop(out_file);
                let _ = tokio::fs::remove_file(&part_path).await;
                let mut map = registry().items.lock().await;
                map.remove(&manifest.module_id);
                persist_state(&map).await;
                return;
            }
            if pause_flag.load(Ordering::Relaxed) {
                let _ = out_file.flush().await;
                let paused_state = DownloadItemState {
                    module_id: manifest.module_id.clone(),
                    title: manifest.title.clone(),
                    category: manifest.category.clone(),
                    runtime_id: manifest.runtime_id.clone(),
                    source_pipe: manifest.source_pipe.clone(),
                    status: "paused".to_string(),
                    bytes_downloaded: completed_bytes + file_downloaded,
                    total_bytes,
                    speed_mbps: 0.0,
                    eta_seconds: None,
                    active_file: file_spec.file_name.clone(),
                    error: None,
                    installed_paths: installed_paths.clone(),
                    updated_at_ms: now_ms(),
                };
                update_and_emit(&app, paused_state).await;
                return;
            }

            let chunk = match chunk_res {
                Ok(c) => c,
                Err(e) => {
                    let _ = out_file.flush().await;
                    emit_error(&app, &manifest, completed_bytes + file_downloaded, total_bytes, &file_spec.file_name, format!("Stream interrupted (resumable): {}", e)).await;
                    return;
                }
            };

            if let Err(e) = out_file.write_all(&chunk).await {
                emit_error(&app, &manifest, completed_bytes + file_downloaded, total_bytes, &file_spec.file_name, e.to_string()).await;
                return;
            }

            let n = chunk.len() as u64;
            file_downloaded += n;
            bytes_this_session += n;

            // Throttle UI events to ~4 Hz
            if last_emit.elapsed() >= std::time::Duration::from_millis(250) {
                last_emit = std::time::Instant::now();
                let elapsed = started_at.elapsed().as_secs_f64().max(0.1);
                let bytes_per_sec = bytes_this_session as f64 / elapsed;
                let speed_mbps = ((bytes_per_sec * 8.0 / 1_000_000.0) * 10.0).round() / 10.0;
                let current_total = completed_bytes + file_downloaded;
                let remaining = total_bytes.saturating_sub(current_total);
                let eta_seconds = if bytes_per_sec > 1000.0 {
                    Some((remaining as f64 / bytes_per_sec).ceil() as u64)
                } else {
                    None
                };

                let progress = DownloadItemState {
                    module_id: manifest.module_id.clone(),
                    title: manifest.title.clone(),
                    category: manifest.category.clone(),
                    runtime_id: manifest.runtime_id.clone(),
                    source_pipe: manifest.source_pipe.clone(),
                    status: "downloading".to_string(),
                    bytes_downloaded: current_total,
                    total_bytes,
                    speed_mbps,
                    eta_seconds,
                    active_file: file_spec.file_name.clone(),
                    error: None,
                    installed_paths: installed_paths.clone(),
                    updated_at_ms: now_ms(),
                };
                update_and_emit(&app, progress).await;
            }
        }

        if let Err(e) = out_file.flush().await {
            emit_error(&app, &manifest, completed_bytes + file_downloaded, total_bytes, &file_spec.file_name, e.to_string()).await;
            return;
        }
        drop(out_file);

        // Optional SHA-256 verification
        if let Some(ref expected_hash) = file_spec.sha256 {
            if !expected_hash.trim().is_empty() {
                let verifying = DownloadItemState {
                    module_id: manifest.module_id.clone(),
                    title: manifest.title.clone(),
                    category: manifest.category.clone(),
                    runtime_id: manifest.runtime_id.clone(),
                    source_pipe: manifest.source_pipe.clone(),
                    status: "verifying".to_string(),
                    bytes_downloaded: completed_bytes + file_downloaded,
                    total_bytes,
                    speed_mbps: 0.0,
                    eta_seconds: None,
                    active_file: file_spec.file_name.clone(),
                    error: None,
                    installed_paths: installed_paths.clone(),
                    updated_at_ms: now_ms(),
                };
                update_and_emit(&app, verifying).await;

                match verify_sha256_file(&part_path, expected_hash).await {
                    Ok(true) => {}
                    Ok(false) => {
                        let _ = tokio::fs::remove_file(&part_path).await;
                        emit_error(
                            &app,
                            &manifest,
                            completed_bytes,
                            total_bytes,
                            &file_spec.file_name,
                            "Checksum verification failed. Partial file removed; please retry.".to_string(),
                        )
                        .await;
                        return;
                    }
                    Err(e) => {
                        emit_error(&app, &manifest, completed_bytes, total_bytes, &file_spec.file_name, e).await;
                        return;
                    }
                }
            }
        }

        if let Err(e) = tokio::fs::rename(&part_path, &final_path).await {
            emit_error(&app, &manifest, completed_bytes + file_downloaded, total_bytes, &file_spec.file_name, e.to_string()).await;
            return;
        }

        #[cfg(unix)]
        if file_spec.subdir.starts_with("runtimes") {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(&final_path) {
                let mut perms = meta.permissions();
                perms.set_mode(0o755);
                let _ = std::fs::set_permissions(&final_path, perms);
            }
        }

        completed_bytes += file_downloaded;
        installed_paths.push(final_path.to_string_lossy().to_string());
    }

    let done = DownloadItemState {
        module_id: manifest.module_id,
        title: manifest.title,
        category: manifest.category,
        runtime_id: manifest.runtime_id,
        source_pipe: manifest.source_pipe,
        status: "ready".to_string(),
        bytes_downloaded: total_bytes.max(completed_bytes),
        total_bytes: total_bytes.max(completed_bytes),
        speed_mbps: 0.0,
        eta_seconds: Some(0),
        active_file: String::new(),
        error: None,
        installed_paths,
        updated_at_ms: now_ms(),
    };
    update_and_emit(&app, done).await;
}

async fn emit_error(
    app: &AppHandle,
    manifest: &ModuleInstallManifest,
    bytes_downloaded: u64,
    total_bytes: u64,
    active_file: &str,
    error: String,
) {
    let err_state = DownloadItemState {
        module_id: manifest.module_id.clone(),
        title: manifest.title.clone(),
        category: manifest.category.clone(),
        runtime_id: manifest.runtime_id.clone(),
        source_pipe: manifest.source_pipe.clone(),
        status: "error".to_string(),
        bytes_downloaded,
        total_bytes,
        speed_mbps: 0.0,
        eta_seconds: None,
        active_file: active_file.to_string(),
        error: Some(error),
        installed_paths: Vec::new(),
        updated_at_ms: now_ms(),
    };
    update_and_emit(app, err_state).await;
}

#[tauri::command]
pub async fn pause_download(module_id: String) -> Result<String, String> {
    let reg = registry();
    if let Some(flag) = reg.pause_flags.lock().await.get(&module_id) {
        flag.store(true, Ordering::Relaxed);
    }
    Ok(format!("Paused {}", module_id))
}

#[tauri::command]
pub async fn cancel_download(module_id: String) -> Result<String, String> {
    let reg = registry();
    if let Some(flag) = reg.cancel_flags.lock().await.get(&module_id) {
        flag.store(true, Ordering::Relaxed);
    }
    let mut map = reg.items.lock().await;
    map.remove(&module_id);
    persist_state(&map).await;
    Ok(format!("Cancelled {}", module_id))
}

#[tauri::command]
pub async fn uninstall_module(module_id: String) -> Result<String, String> {
    let reg = registry();
    let removed = {
        let mut map = reg.items.lock().await;
        let item = map.remove(&module_id);
        persist_state(&map).await;
        item
    };

    if let Some(item) = removed {
        let vault_root = get_pipes_local_dir();
        for p in item.installed_paths {
            let path = PathBuf::from(&p);
            if path.starts_with(&vault_root) && path.is_file() {
                let _ = tokio::fs::remove_file(&path).await;
            }
        }
    }
    Ok(format!("Uninstalled {}", module_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_path_traversal_segments() {
        assert!(sanitize_relative_segment("../etc/passwd").is_err());
        assert!(sanitize_relative_segment("/abs/path").is_err());
        assert!(sanitize_relative_segment("C:\\Windows\\System32").is_err());
        assert!(sanitize_relative_segment("").is_err());
        assert_eq!(sanitize_relative_segment("models/image").unwrap(), "models/image");
    }

    #[test]
    fn enforces_https_allowlist() {
        assert!(validate_download_url("https://huggingface.co/Qwen/model.gguf").is_ok());
        assert!(validate_download_url("https://pipes.pink/downloads/model.bin").is_ok());
        assert!(validate_download_url("http://huggingface.co/Qwen/model.gguf").is_err());
        assert!(validate_download_url("https://evil.example.com/payload.exe").is_err());
        assert!(validate_download_url("http://127.0.0.1:8080/internal").is_err());
    }

    #[tokio::test]
    async fn verifies_sha256_correctly() {
        let tmp = std::env::temp_dir().join("pipes_sha256_test.bin");
        std::fs::write(&tmp, b"pipes-local-test").unwrap();
        // sha256("pipes-local-test")
        let mut hasher = Sha256::new();
        hasher.update(b"pipes-local-test");
        let expected: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect();

        assert!(verify_sha256_file(&tmp, &expected).await.unwrap());
        assert!(!verify_sha256_file(&tmp, "0000000000000000").await.unwrap());
        let _ = std::fs::remove_file(&tmp);
    }
}
