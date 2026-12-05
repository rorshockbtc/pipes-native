use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use sysinfo::{Disks, System};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuInfo {
    pub name: String,
    pub vendor: String, // "apple" | "nvidia" | "amd" | "intel" | "unknown"
    pub vram_gb: f64,
    pub unified_memory: bool,
    pub compute_backend: String, // "metal" | "cuda" | "directml" | "rocm" | "vulkan" | "cpu"
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineProfile {
    pub os: String,   // "macos" | "windows" | "linux"
    pub arch: String, // "aarch64" | "x86_64"
    pub os_version: String,
    pub cpu_brand: String,
    pub cpu_cores_physical: usize,
    pub cpu_cores_logical: usize,
    pub total_ram_gb: f64,
    pub available_ram_gb: f64,
    pub gpu: GpuInfo,
    pub free_disk_gb: f64,
    pub local_vault_dir: String,
    pub tier: String, // "tier_s" | "tier_a" | "tier_b" | "tier_c"
    pub recommended_threads: usize,
    pub plain_english_summary: String,
}

/// Returns the default local AI vault directory (`~/Pipes_Local` on macOS/Linux, `%USERPROFILE%\Pipes_Local` on Windows).
pub fn get_pipes_local_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Pipes_Local")
}

/// Compute hardware tier and plain-English summary from RAM, GPU, and free disk space.
pub fn classify_hardware_tier(
    total_ram_gb: f64,
    gpu: &GpuInfo,
) -> &'static str {
    if gpu.unified_memory {
        if total_ram_gb >= 48.0 {
            "tier_s"
        } else if total_ram_gb >= 24.0 {
            "tier_a"
        } else if total_ram_gb >= 16.0 {
            "tier_b"
        } else {
            "tier_c"
        }
    } else if gpu.compute_backend == "cuda" || gpu.compute_backend == "rocm" || gpu.compute_backend == "vulkan" || gpu.compute_backend == "directml" {
        if gpu.vram_gb >= 20.0 {
            "tier_s"
        } else if gpu.vram_gb >= 12.0 {
            "tier_a"
        } else if gpu.vram_gb >= 7.5 {
            "tier_b"
        } else {
            "tier_c"
        }
    } else if total_ram_gb >= 32.0 {
        "tier_b"
    } else {
        "tier_c"
    }
}

pub fn build_plain_english_summary(
    os: &str,
    cpu_brand: &str,
    total_ram_gb: f64,
    gpu: &GpuInfo,
    free_disk_gb: f64,
    tier: &str,
) -> String {
    let ram_rounded = total_ram_gb.round() as u64;
    let disk_rounded = free_disk_gb.round() as u64;

    let machine_label = if os == "macos" && gpu.unified_memory {
        format!("{} ({} GB unified memory)", cpu_brand.trim(), ram_rounded)
    } else if gpu.vram_gb >= 4.0 && gpu.vendor != "unknown" {
        format!(
            "{} with {} ({} GB VRAM, {} GB RAM)",
            match os {
                "windows" => "Windows PC",
                "macos" => "Mac",
                _ => "Linux PC",
            },
            gpu.name.trim(),
            gpu.vram_gb.round() as u64,
            ram_rounded
        )
    } else {
        format!(
            "{} ({} GB RAM, CPU acceleration)",
            match os {
                "windows" => "Windows PC",
                "macos" => "Mac",
                _ => "Linux PC",
            },
            ram_rounded
        )
    };

    let capability = match tier {
        "tier_s" => "Great for large local writing/coding models, crisp fast image generation, and local audio without slowing down other apps.",
        "tier_a" => "Strong fit for fast 7B–14B writing/coding models and responsive 4-step image generation while keeping your machine usable.",
        "tier_b" => "Well suited for snappy 7B writing/coding models, voice tools, and fast quantized image generation (~15–35s per image).",
        _ => "Best paired with lightweight 3B writing models, fast voice/transcription tools, and compact distilled image models.",
    };

    format!("{} · {} GB free disk. {}", machine_label, disk_rounded, capability)
}

fn detect_gpu_info(total_ram_gb: f64, cpu_brand: &str) -> GpuInfo {
    #[cfg(target_os = "macos")]
    {
        let is_apple_silicon = std::env::consts::ARCH == "aarch64"
            || cpu_brand.to_lowercase().contains("apple");

        if is_apple_silicon {
            // Apple Silicon shares ~70% of unified memory with the Metal GPU.
            let usable_vram = (total_ram_gb * 0.70 * 10.0).round() / 10.0;
            let gpu_name = if !cpu_brand.trim().is_empty() {
                format!("{} GPU (Metal)", cpu_brand.trim())
            } else {
                "Apple Silicon GPU (Metal)".to_string()
            };
            return GpuInfo {
                name: gpu_name,
                vendor: "apple".to_string(),
                vram_gb: usable_vram,
                unified_memory: true,
                compute_backend: "metal".to_string(),
            };
        }

        // Intel Mac fallback via system_profiler
        if let Ok(output) = std::process::Command::new("system_profiler")
            .args(["SPDisplaysDataType", "-json"])
            .output()
        {
            if let Ok(text) = String::from_utf8(output.stdout) {
                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                    if let Some(arr) = json.get("SPDisplaysDataType").and_then(|v| v.as_array()) {
                        if let Some(first) = arr.first() {
                            let name = first
                                .get("sppci_model")
                                .and_then(|v| v.as_str())
                                .unwrap_or("Mac Display GPU")
                                .to_string();
                            let lower = name.to_lowercase();
                            let vendor = if lower.contains("amd") || lower.contains("radeon") {
                                "amd"
                            } else if lower.contains("intel") {
                                "intel"
                            } else {
                                "apple"
                            };
                            let vram_str = first
                                .get("spdisplays_vram")
                                .or_else(|| first.get("spdisplays_vram_shared"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            let vram_gb = parse_vram_string_gb(vram_str).unwrap_or(2.0);
                            return GpuInfo {
                                name,
                                vendor: vendor.to_string(),
                                vram_gb,
                                unified_memory: false,
                                compute_backend: if vendor == "amd" { "metal" } else { "cpu" }.to_string(),
                            };
                        }
                    }
                }
            }
        }

        return GpuInfo {
            name: "Integrated Mac Graphics".to_string(),
            vendor: "intel".to_string(),
            vram_gb: 2.0,
            unified_memory: false,
            compute_backend: "cpu".to_string(),
        };
    }

    #[cfg(target_os = "windows")]
    {
        let _ = (total_ram_gb, cpu_brand);
        // 1. Try nvidia-smi for exact NVIDIA GPU name and VRAM in MiB
        if let Ok(output) = std::process::Command::new("nvidia-smi")
            .args(["--query-gpu=name,memory.total", "--format=csv,noheader,nounits"])
            .output()
        {
            if output.status.success() {
                if let Ok(text) = String::from_utf8(output.stdout) {
                    if let Some(line) = text.lines().next() {
                        let parts: Vec<&str> = line.split(',').collect();
                        if parts.len() >= 2 {
                            let name = parts[0].trim().to_string();
                            if let Ok(mib) = parts[1].trim().parse::<f64>() {
                                return GpuInfo {
                                    name,
                                    vendor: "nvidia".to_string(),
                                    vram_gb: ((mib / 1024.0) * 10.0).round() / 10.0,
                                    unified_memory: false,
                                    compute_backend: "cuda".to_string(),
                                };
                            }
                        }
                    }
                }
            }
        }

        // 2. Fallback to PowerShell CIM query for AMD / Intel / DirectML GPUs
        if let Ok(output) = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "Get-CimInstance Win32_VideoController | Select-Object -First 1 Name,AdapterRAM | ConvertTo-Json",
            ])
            .output()
        {
            if output.status.success() {
                if let Ok(text) = String::from_utf8(output.stdout) {
                    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                        let name = json
                            .get("Name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("Windows Display Adapter")
                            .to_string();
                        let ram_bytes = json
                            .get("AdapterRAM")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let vram_gb = ((ram_bytes as f64 / 1_073_741_824.0) * 10.0).round() / 10.0;
                        let lower = name.to_lowercase();
                        let (vendor, backend) = if lower.contains("nvidia") {
                            ("nvidia", "cuda")
                        } else if lower.contains("amd") || lower.contains("radeon") {
                            ("amd", "vulkan")
                        } else if lower.contains("intel") {
                            ("intel", if vram_gb >= 4.0 { "directml" } else { "cpu" })
                        } else {
                            ("unknown", "cpu")
                        };
                        return GpuInfo {
                            name,
                            vendor: vendor.to_string(),
                            vram_gb,
                            unified_memory: false,
                            compute_backend: backend.to_string(),
                        };
                    }
                }
            }
        }

        return GpuInfo {
            name: "Standard Windows Graphics".to_string(),
            vendor: "unknown".to_string(),
            vram_gb: 0.0,
            unified_memory: false,
            compute_backend: "cpu".to_string(),
        };
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (total_ram_gb, cpu_brand);
        if let Ok(output) = std::process::Command::new("nvidia-smi")
            .args(["--query-gpu=name,memory.total", "--format=csv,noheader,nounits"])
            .output()
        {
            if output.status.success() {
                if let Ok(text) = String::from_utf8(output.stdout) {
                    if let Some(line) = text.lines().next() {
                        let parts: Vec<&str> = line.split(',').collect();
                        if parts.len() >= 2 {
                            let name = parts[0].trim().to_string();
                            if let Ok(mib) = parts[1].trim().parse::<f64>() {
                                return GpuInfo {
                                    name,
                                    vendor: "nvidia".to_string(),
                                    vram_gb: ((mib / 1024.0) * 10.0).round() / 10.0,
                                    unified_memory: false,
                                    compute_backend: "cuda".to_string(),
                                };
                            }
                        }
                    }
                }
            }
        }

        GpuInfo {
            name: "CPU / Integrated Graphics".to_string(),
            vendor: "unknown".to_string(),
            vram_gb: 0.0,
            unified_memory: false,
            compute_backend: "cpu".to_string(),
        }
    }
}

#[allow(dead_code)]
fn parse_vram_string_gb(raw: &str) -> Option<f64> {
    let lower = raw.to_lowercase();
    let num_str: String = lower
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.' || c.is_whitespace())
        .filter(|c| !c.is_whitespace())
        .collect();
    let val = num_str.parse::<f64>().ok()?;
    if lower.contains("mb") {
        Some(((val / 1024.0) * 10.0).round() / 10.0)
    } else {
        Some(val)
    }
}

fn detect_free_disk_gb(target_dir: &PathBuf) -> f64 {
    let disks = Disks::new_with_refreshed_list();
    let mut best_match_len = 0usize;
    let mut best_available = 0u64;

    for disk in disks.list() {
        let mount = disk.mount_point();
        if target_dir.starts_with(mount) {
            let len = mount.as_os_str().len();
            if len >= best_match_len {
                best_match_len = len;
                best_available = disk.available_space();
            }
        }
    }

    if best_available == 0 {
        if let Some(first) = disks.list().first() {
            best_available = first.available_space();
        }
    }

    ((best_available as f64 / 1_073_741_824.0) * 10.0).round() / 10.0
}

#[tauri::command]
pub async fn get_machine_profile() -> Result<MachineProfile, String> {
    let mut sys = System::new_all();
    sys.refresh_memory();
    sys.refresh_cpu_all();

    let total_ram_gb = ((sys.total_memory() as f64 / 1_073_741_824.0) * 10.0).round() / 10.0;
    let available_ram_gb = ((sys.available_memory() as f64 / 1_073_741_824.0) * 10.0).round() / 10.0;

    let cpu_brand = sys
        .cpus()
        .first()
        .map(|c| c.brand().trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Unknown CPU".to_string());

    let cpu_cores_logical = sys.cpus().len().max(1);
    let cpu_cores_physical = System::physical_core_count().unwrap_or(cpu_cores_logical).max(1);

    // Cap background AI threads conservatively (~60% of physical cores, at least 2) so the user's machine stays responsive.
    let recommended_threads = ((cpu_cores_physical as f64 * 0.6).floor() as usize).max(2).min(12);

    let os = match std::env::consts::OS {
        "macos" => "macos",
        "windows" => "windows",
        _ => "linux",
    }
    .to_string();
    let arch = std::env::consts::ARCH.to_string();
    let os_version = System::long_os_version().unwrap_or_else(|| os.clone());

    let vault_dir = get_pipes_local_dir();
    let free_disk_gb = detect_free_disk_gb(&vault_dir);
    let gpu = detect_gpu_info(total_ram_gb, &cpu_brand);
    let tier = classify_hardware_tier(total_ram_gb, &gpu).to_string();
    let plain_english_summary =
        build_plain_english_summary(&os, &cpu_brand, total_ram_gb, &gpu, free_disk_gb, &tier);

    Ok(MachineProfile {
        os,
        arch,
        os_version,
        cpu_brand,
        cpu_cores_physical,
        cpu_cores_logical,
        total_ram_gb,
        available_ram_gb,
        gpu,
        free_disk_gb,
        local_vault_dir: vault_dir.to_string_lossy().to_string(),
        tier,
        recommended_threads,
        plain_english_summary,
    })
}

/// Lightweight 1 MB range probe to estimate realistic download speed in Mbps for honest ETAs.
#[tauri::command]
pub async fn probe_download_speed_mbps() -> Result<f64, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(6))
        .build()
        .map_err(|e| e.to_string())?;

    let start = std::time::Instant::now();
    // Small public test payload from Hugging Face (README / config range) or Cloudflare speed endpoint
    let resp = client
        .get("https://speed.cloudflare.com/__down?bytes=1048576")
        .send()
        .await
        .map_err(|e| format!("Speed probe failed: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!("Speed probe returned HTTP {}", resp.status()));
    }

    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    let elapsed_secs = start.elapsed().as_secs_f64().max(0.05);
    let mbps = ((bytes.len() as f64 * 8.0) / (elapsed_secs * 1_000_000.0) * 10.0).round() / 10.0;
    Ok(mbps.clamp(1.0, 2000.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_apple_silicon_tiers_correctly() {
        let gpu_64 = GpuInfo {
            name: "Apple M3 Max GPU".into(),
            vendor: "apple".into(),
            vram_gb: 44.8,
            unified_memory: true,
            compute_backend: "metal".into(),
        };
        assert_eq!(classify_hardware_tier(64.0, &gpu_64), "tier_s");

        let gpu_24 = GpuInfo {
            vram_gb: 16.8,
            ..gpu_64.clone()
        };
        assert_eq!(classify_hardware_tier(24.0, &gpu_24), "tier_a");

        let gpu_16 = GpuInfo {
            vram_gb: 11.2,
            ..gpu_64.clone()
        };
        assert_eq!(classify_hardware_tier(16.0, &gpu_16), "tier_b");

        let gpu_8 = GpuInfo {
            vram_gb: 5.6,
            ..gpu_64
        };
        assert_eq!(classify_hardware_tier(8.0, &gpu_8), "tier_c");
    }

    #[test]
    fn classifies_windows_nvidia_tiers_correctly() {
        let rtx_4070 = GpuInfo {
            name: "NVIDIA GeForce RTX 4070".into(),
            vendor: "nvidia".into(),
            vram_gb: 12.0,
            unified_memory: false,
            compute_backend: "cuda".into(),
        };
        assert_eq!(classify_hardware_tier(32.0, &rtx_4070), "tier_a");

        let rtx_3060_8gb = GpuInfo {
            vram_gb: 8.0,
            ..rtx_4070.clone()
        };
        assert_eq!(classify_hardware_tier(16.0, &rtx_3060_8gb), "tier_b");

        let cpu_only = GpuInfo {
            name: "Intel UHD".into(),
            vendor: "intel".into(),
            vram_gb: 0.0,
            unified_memory: false,
            compute_backend: "cpu".into(),
        };
        assert_eq!(classify_hardware_tier(16.0, &cpu_only), "tier_c");
    }

    #[test]
    fn parses_macos_vram_strings() {
        assert_eq!(parse_vram_string_gb("1536 MB"), Some(1.5));
        assert_eq!(parse_vram_string_gb("8 GB"), Some(8.0));
    }
}
