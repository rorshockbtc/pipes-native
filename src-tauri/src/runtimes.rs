use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use tokio::sync::Mutex;

use crate::hardware::get_pipes_local_dir;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeStatus {
    pub id: String,       // "ollama" | "llama_server" | "sd_cpp" | "whisper_cpp"
    pub name: String,     // Human-readable name
    pub category: String, // "text" | "image" | "audio"
    pub running: bool,
    pub installed: bool,
    pub endpoint: String,
    pub notes: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalImageRequest {
    pub prompt: String,
    pub negative_prompt: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub steps: Option<u32>,
    pub model_file_name: String,
    pub threads: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalImageResult {
    pub output_path: String,
    pub file_name: String,
    pub elapsed_ms: u64,
    pub engine: String,
}

struct RuntimeProcesses {
    children: Mutex<HashMap<String, Child>>,
}

static PROCESSES: OnceLock<RuntimeProcesses> = OnceLock::new();

fn processes() -> &'static RuntimeProcesses {
    PROCESSES.get_or_init(|| RuntimeProcesses {
        children: Mutex::new(HashMap::new()),
    })
}

async fn probe_http_ok(client: &reqwest::Client, url: &str) -> bool {
    match client.get(url).send().await {
        Ok(resp) => resp.status().is_success(),
        Err(_) => false,
    }
}

fn find_runtime_binary(candidates: &[&str]) -> Option<PathBuf> {
    let runtimes_dir = get_pipes_local_dir().join("runtimes");
    for name in candidates {
        let p = runtimes_dir.join(name);
        if p.exists() && p.is_file() {
            return Some(p);
        }
    }
    None
}

fn sanitize_model_filename(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains(':')
        || trimmed.contains('\0')
    {
        return Err(format!("Invalid model filename: {}", name));
    }
    Ok(trimmed.to_string())
}

#[tauri::command]
pub async fn get_runtime_statuses() -> Result<Vec<RuntimeStatus>, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(900))
        .build()
        .map_err(|e| e.to_string())?;

    let ollama_running = probe_http_ok(&client, "http://127.0.0.1:11434/api/tags").await;
    let llama_running = probe_http_ok(&client, "http://127.0.0.1:8081/health").await;
    let sd_running = probe_http_ok(&client, "http://127.0.0.1:8082/health").await;
    let whisper_running = probe_http_ok(&client, "http://127.0.0.1:8083/health").await;

    let llama_installed =
        llama_running || find_runtime_binary(&["llama-server", "llama-server.exe"]).is_some();
    let sd_installed =
        sd_running || find_runtime_binary(&["sd-cli", "sd-cli.exe", "sd-server", "sd-server.exe"]).is_some();
    let whisper_installed = whisper_running
        || find_runtime_binary(&["whisper-cli", "whisper-cli.exe", "whisper-server", "whisper-server.exe"]).is_some();

    Ok(vec![
        RuntimeStatus {
            id: "ollama".to_string(),
            name: "Ollama (Text & Code)".to_string(),
            category: "text".to_string(),
            running: ollama_running,
            installed: ollama_running,
            endpoint: "http://127.0.0.1:11434".to_string(),
            notes: if ollama_running {
                "Connected locally for writing, research, and Bang coding.".to_string()
            } else {
                "Not running. Pipes can also use its lightweight managed llama-server.".to_string()
            },
        },
        RuntimeStatus {
            id: "llama_server".to_string(),
            name: "Pipes Native Text Engine (llama.cpp)".to_string(),
            category: "text".to_string(),
            running: llama_running,
            installed: llama_installed,
            endpoint: "http://127.0.0.1:8081".to_string(),
            notes: "Single-binary GGUF engine with Metal/CUDA acceleration and conservative memory caps.".to_string(),
        },
        RuntimeStatus {
            id: "sd_cpp".to_string(),
            name: "Pipes Native Image Engine (stable-diffusion.cpp)".to_string(),
            category: "image".to_string(),
            running: sd_running,
            installed: sd_installed,
            endpoint: "http://127.0.0.1:8082".to_string(),
            notes: "Lightweight single-binary image generator (no Python or ComfyUI bloat).".to_string(),
        },
        RuntimeStatus {
            id: "whisper_cpp".to_string(),
            name: "Pipes Native Audio Engine (whisper.cpp / Kokoro)".to_string(),
            category: "audio".to_string(),
            running: whisper_running,
            installed: whisper_installed,
            endpoint: "http://127.0.0.1:8083".to_string(),
            notes: "Fast offline voice transcription and natural read-aloud.".to_string(),
        },
    ])
}

/// Starts a whitelisted local runtime binary from `~/Pipes_Local/runtimes` with conservative thread limits.
#[tauri::command]
pub async fn start_local_runtime(
    runtime_id: String,
    model_file_name: Option<String>,
    threads: Option<usize>,
) -> Result<String, String> {
    let safe_threads = threads.unwrap_or(4).clamp(1, 12).to_string();

    let (bin_path, args): (PathBuf, Vec<String>) = match runtime_id.as_str() {
        "llama_server" => {
            let bin = find_runtime_binary(&["llama-server", "llama-server.exe"])
                .ok_or("llama-server binary not found in Pipes_Local/runtimes.")?;
            let model_name = sanitize_model_filename(
                model_file_name
                    .as_deref()
                    .ok_or("Select an installed text GGUF model to start llama-server.")?,
            )?;
            let model_path = get_pipes_local_dir().join("models").join("text").join(&model_name);
            if !model_path.exists() {
                return Err(format!("Text model not found: {}", model_name));
            }
            (
                bin,
                vec![
                    "--host".into(),
                    "127.0.0.1".into(),
                    "--port".into(),
                    "8081".into(),
                    "--threads".into(),
                    safe_threads,
                    "--model".into(),
                    model_path.to_string_lossy().to_string(),
                ],
            )
        }
        "sd_cpp" => {
            let bin = find_runtime_binary(&["sd-server", "sd-server.exe"])
                .ok_or("sd-server binary not found in Pipes_Local/runtimes (sd-cli runs on demand).")?;
            (
                bin,
                vec![
                    "--listen-ip".into(),
                    "127.0.0.1".into(),
                    "--listen-port".into(),
                    "8082".into(),
                    "--threads".into(),
                    safe_threads,
                ],
            )
        }
        _ => return Err(format!("Unsupported managed runtime: {}", runtime_id)),
    };

    let mut map = processes().children.lock().await;
    if let Some(mut existing) = map.remove(&runtime_id) {
        let _ = existing.kill();
    }

    // Direct exec (no shell) prevents command injection.
    let child = Command::new(&bin_path)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed to launch {}: {}", runtime_id, e))?;

    map.insert(runtime_id.clone(), child);
    Ok(format!("Started {} on localhost", runtime_id))
}

#[tauri::command]
pub async fn stop_local_runtime(runtime_id: String) -> Result<String, String> {
    let mut map = processes().children.lock().await;
    if let Some(mut child) = map.remove(&runtime_id) {
        let _ = child.kill();
        let _ = child.wait();
        return Ok(format!("Stopped {}", runtime_id));
    }
    Ok(format!("{} was not running under Pipes", runtime_id))
}

/// Runs lightweight on-demand local image generation via `sd-cli` (stable-diffusion.cpp),
/// saving output directly to `Pipes_Local/outputs/` with conservative memory & thread caps.
#[tauri::command]
pub async fn generate_local_image(req: LocalImageRequest) -> Result<LocalImageResult, String> {
    let prompt = req.prompt.trim();
    if prompt.is_empty() {
        return Err("Prompt cannot be empty.".to_string());
    }
    if prompt.len() > 2000 {
        return Err("Prompt is too long (max 2000 characters).".to_string());
    }

    let safe_model = sanitize_model_filename(&req.model_file_name)?;
    let vault = get_pipes_local_dir();
    let model_path = vault.join("models").join("image").join(&safe_model);
    if !model_path.exists() {
        return Err(format!(
            "Image model '{}' is not installed yet. Install it from Local AI & Mods first.",
            safe_model
        ));
    }

    let sd_bin = find_runtime_binary(&["sd-cli", "sd-cli.exe"]).ok_or(
        "Pipes Native Image Engine (sd-cli) is not installed yet in Pipes_Local/runtimes.",
    )?;

    let out_dir = vault.join("outputs");
    std::fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let file_name = format!("pipes-img-{}.png", ts);
    let out_path = out_dir.join(&file_name);

    let width = req.width.unwrap_or(768).clamp(256, 1536);
    let height = req.height.unwrap_or(768).clamp(256, 1536);
    let steps = req.steps.unwrap_or(4).clamp(1, 30);
    let threads = req.threads.unwrap_or(4).clamp(1, 12);

    let mut args = vec![
        "-m".to_string(),
        model_path.to_string_lossy().to_string(),
        "-p".to_string(),
        prompt.to_string(),
        "-W".to_string(),
        width.to_string(),
        "-H".to_string(),
        height.to_string(),
        "--steps".to_string(),
        steps.to_string(),
        "-t".to_string(),
        threads.to_string(),
        "-o".to_string(),
        out_path.to_string_lossy().to_string(),
    ];

    if let Some(neg) = req.negative_prompt.as_deref() {
        let trimmed = neg.trim();
        if !trimmed.is_empty() && trimmed.len() <= 1000 {
            args.push("-n".to_string());
            args.push(trimmed.to_string());
        }
    }

    let started = std::time::Instant::now();
    let out_path_clone = out_path.clone();

    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let output = Command::new(&sd_bin)
            .args(&args)
            .output()
            .map_err(|e| format!("Failed to run sd-cli: {}", e))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "Local image engine exited with error: {}",
                stderr.chars().take(300).collect::<String>()
            ));
        }
        if !out_path_clone.exists() {
            return Err("Image engine completed but no output PNG was written.".to_string());
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())??;

    Ok(LocalImageResult {
        output_path: out_path.to_string_lossy().to_string(),
        file_name,
        elapsed_ms: started.elapsed().as_millis() as u64,
        engine: "stable-diffusion.cpp".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsafe_model_filenames() {
        assert!(sanitize_model_filename("../evil.gguf").is_err());
        assert!(sanitize_model_filename("C:\\evil.gguf").is_err());
        assert!(sanitize_model_filename("dir/model.gguf").is_err());
        assert_eq!(
            sanitize_model_filename("flux1-schnell-Q4_K_S.gguf").unwrap(),
            "flux1-schnell-Q4_K_S.gguf"
        );
    }
}
