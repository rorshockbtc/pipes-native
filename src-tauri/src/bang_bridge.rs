use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalDocumentResult {
    pub path: String,
    pub file_name: String,
    pub content: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitStatusEntry {
    pub code: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitWorkspaceStatus {
    pub is_git_repo: bool,
    pub branch: String,
    pub entries: Vec<GitStatusEntry>,
}

fn is_sensitive_path(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_lowercase();
    lower.contains(".ssh")
        || lower.contains(".aws")
        || lower.contains(".gnupg")
        || lower.ends_with(".env")
        || lower.contains("/.env.")
        || lower.contains("\\.env.")
        || lower.contains("id_rsa")
        || lower.contains("id_ed25519")
}

fn sanitize_slug(slug: &str) -> String {
    let cleaned: String = slug
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "untitled-project".to_string()
    } else {
        trimmed
    }
}

fn project_dir_for_slug(slug: &str) -> Result<PathBuf, String> {
    let docs = dirs::document_dir().ok_or("Could not resolve Documents directory")?;
    Ok(docs.join("Pipes Projects").join(sanitize_slug(slug)))
}

/// Validates and authorizes a user-selected local folder (blocking sensitive credential directories).
#[tauri::command]
pub fn authorize_local_folder(path: String) -> Result<String, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("Folder path cannot be empty.".to_string());
    }
    let candidate = PathBuf::from(trimmed);
    if !candidate.exists() || !candidate.is_dir() {
        return Err(format!("Folder does not exist: {}", trimmed));
    }
    let canonical = candidate.canonicalize().map_err(|e| e.to_string())?;
    if is_sensitive_path(&canonical) {
        return Err("Access denied: sensitive credential directories cannot be mounted.".to_string());
    }
    Ok(canonical.to_string_lossy().to_string())
}

/// Safely reads a local UTF-8 document (Markdown, TXT, CSV, JSON, HTML) up to 4 MB.
#[tauri::command]
pub fn read_local_document(path: String) -> Result<LocalDocumentResult, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("File path cannot be empty.".to_string());
    }
    let candidate = PathBuf::from(trimmed);
    if !candidate.exists() || !candidate.is_file() {
        return Err(format!("Document not found: {}", trimmed));
    }
    let canonical = candidate.canonicalize().map_err(|e| e.to_string())?;
    if is_sensitive_path(&canonical) {
        return Err("Access denied: sensitive credential files cannot be read.".to_string());
    }
    let meta = std::fs::metadata(&canonical).map_err(|e| e.to_string())?;
    if meta.len() > 4 * 1024 * 1024 {
        return Err("Document exceeds 4 MB text reader limit.".to_string());
    }
    let content = std::fs::read_to_string(&canonical)
        .map_err(|e| format!("Could not read document as UTF-8 text: {}", e))?;
    let file_name = canonical
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "document".to_string());

    Ok(LocalDocumentResult {
        path: canonical.to_string_lossy().to_string(),
        file_name,
        content,
        size_bytes: meta.len(),
    })
}

/// Opens a project folder in a whitelisted external IDE / AI coding environment
/// (Antigravity, Cursor, VS Code, Windsurf, Zed) using direct exec with zero shell injection.
#[tauri::command]
pub fn open_in_external_editor(editor: String, path: String) -> Result<String, String> {
    let safe_dir = authorize_local_folder(path)?;
    let normalized = editor.trim().to_lowercase();

    let (cli_bin, mac_app): (&str, &str) = match normalized.as_str() {
        "antigravity" => ("agy", "Antigravity"),
        "cursor" => ("cursor", "Cursor"),
        "code" | "vscode" => ("code", "Visual Studio Code"),
        "windsurf" => ("windsurf", "Windsurf"),
        "zed" => ("zed", "Zed"),
        _ => return Err(format!("Unsupported external editor: {}", editor)),
    };

    // 1. Try direct CLI binary first (works on both macOS & Windows when on PATH)
    if Command::new(cli_bin).arg(&safe_dir).spawn().is_ok() {
        return Ok(format!("Opened {} in {}", safe_dir, mac_app));
    }

    // 2. macOS fallback via `open -a <AppName> <dir>`
    #[cfg(target_os = "macos")]
    {
        let status = Command::new("open")
            .args(["-a", mac_app, &safe_dir])
            .status()
            .map_err(|e| format!("Could not launch {}: {}", mac_app, e))?;
        if status.success() {
            return Ok(format!("Opened {} in {}", safe_dir, mac_app));
        }
    }

    Err(format!(
        "Could not find '{}' on PATH. Install {} or add its CLI command to PATH.",
        cli_bin, mac_app
    ))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeInfo {
    pub version: String,
    pub os: String,
    pub arch: String,
    pub commands: Vec<String>,
}

/// Version & capability handshake so the web-loaded UI knows which native commands
/// exist in the user's installed binary and can prompt an update cleanly instead of failing silently.
#[tauri::command]
pub fn get_native_info() -> NativeInfo {
    NativeInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        commands: vec![
            "get_machine_profile".into(),
            "probe_download_speed_mbps".into(),
            "enqueue_module_install".into(),
            "list_downloads_and_modules".into(),
            "get_runtime_statuses".into(),
            "start_local_runtime".into(),
            "stop_local_runtime".into(),
            "generate_local_image".into(),
            "authorize_local_folder".into(),
            "read_local_document".into(),
            "open_in_external_editor".into(),
            "git_workspace_status".into(),
            "git_workspace_diff".into(),
            "terminal_run".into(),
        ],
    }
}

fn resolve_git_dir(slug: &str, cwd: Option<String>) -> Result<PathBuf, String> {
    if let Some(raw) = cwd {
        if !raw.trim().is_empty() {
            let safe = authorize_local_folder(raw)?;
            return Ok(PathBuf::from(safe));
        }
    }
    project_dir_for_slug(slug)
}

#[tauri::command]
pub fn git_workspace_status(slug: String, cwd: Option<String>) -> Result<GitWorkspaceStatus, String> {
    let dir = resolve_git_dir(&slug, cwd)?;
    if !dir.exists() {
        return Ok(GitWorkspaceStatus {
            is_git_repo: false,
            branch: String::new(),
            entries: Vec::new(),
        });
    }

    let check = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(&dir)
        .output();

    let branch = match check {
        Ok(out) if out.status.success() => {
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }
        _ => {
            return Ok(GitWorkspaceStatus {
                is_git_repo: false,
                branch: String::new(),
                entries: Vec::new(),
            });
        }
    };

    let status_out = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&dir)
        .output()
        .map_err(|e| format!("Failed to run git status: {}", e))?;

    let mut entries = Vec::new();
    for line in String::from_utf8_lossy(&status_out.stdout).lines() {
        if line.len() >= 4 {
            entries.push(GitStatusEntry {
                code: line[..2].trim().to_string(),
                path: line[3..].trim().to_string(),
            });
        }
    }

    Ok(GitWorkspaceStatus {
        is_git_repo: true,
        branch,
        entries,
    })
}

#[tauri::command]
pub fn git_workspace_diff(slug: String, cwd: Option<String>) -> Result<String, String> {
    let dir = resolve_git_dir(&slug, cwd)?;
    if !dir.exists() {
        return Ok(String::new());
    }
    let out = Command::new("git")
        .args(["diff", "--no-color"])
        .current_dir(&dir)
        .output()
        .map_err(|e| format!("Failed to run git diff: {}", e))?;
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_sensitive_credential_paths() {
        assert!(is_sensitive_path(Path::new("/Users/test/.ssh/id_rsa")));
        assert!(is_sensitive_path(Path::new("/Users/test/.aws/credentials")));
        assert!(is_sensitive_path(Path::new("/Users/test/project/.env")));
        assert!(!is_sensitive_path(Path::new("/Users/test/Documents/Pipes Projects/bakery/index.html")));
    }

    #[test]
    fn sanitizes_project_slugs() {
        assert_eq!(sanitize_slug("../evil/path"), "evil-path");
        assert_eq!(sanitize_slug("My Bakery Site!"), "my-bakery-site");
        assert_eq!(sanitize_slug("   "), "untitled-project");
    }
}
