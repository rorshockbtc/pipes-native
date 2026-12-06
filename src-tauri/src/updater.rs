use serde::Serialize;
use tauri::{AppHandle, Emitter};
use tauri_plugin_updater::UpdaterExt;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckResult {
  pub available: bool,
  pub current_version: String,
  pub latest_version: Option<String>,
  pub notes: Option<String>,
  pub pub_date: Option<String>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProgressEvent {
  pub downloaded: u64,
  pub total: Option<u64>,
  pub percent: Option<u8>,
}

#[tauri::command]
pub async fn check_app_update(app: AppHandle) -> Result<UpdateCheckResult, String> {
  let current_version = app.package_info().version.to_string();
  let updater = app
    .updater()
    .map_err(|e| format!("Updater unavailable: {}", e))?;

  match updater.check().await {
    Ok(Some(update)) => Ok(UpdateCheckResult {
      available: true,
      current_version,
      latest_version: Some(update.version),
      notes: update.body,
      pub_date: update.date.map(|d| d.to_string()),
    }),
    Ok(None) => Ok(UpdateCheckResult {
      available: false,
      current_version,
      latest_version: None,
      notes: None,
      pub_date: None,
    }),
    Err(e) => Err(format!("Failed to check for updates: {}", e)),
  }
}

#[tauri::command]
pub async fn install_app_update(app: AppHandle) -> Result<bool, String> {
  let updater = app
    .updater()
    .map_err(|e| format!("Updater unavailable: {}", e))?;

  let update = updater
    .check()
    .await
    .map_err(|e| format!("Failed to check for updates: {}", e))?;

  let Some(update) = update else {
    return Ok(false);
  };

  let app_for_progress = app.clone();
  let mut downloaded: u64 = 0;

  update
    .download_and_install(
      move |chunk_length, content_length| {
        downloaded = downloaded.saturating_add(chunk_length as u64);
        let percent = content_length.and_then(|total| {
          if total > 0 {
            Some(((downloaded.saturating_mul(100)) / total).min(100) as u8)
          } else {
            None
          }
        });
        let _ = app_for_progress.emit(
          "app_update_progress",
          UpdateProgressEvent {
            downloaded,
            total: content_length,
            percent,
          },
        );
      },
      || {},
    )
    .await
    .map_err(|e| format!("Failed to install update: {}", e))?;

  app.restart();
}
