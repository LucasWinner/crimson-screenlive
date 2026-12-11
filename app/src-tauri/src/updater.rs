//! Lists signed previous GitHub Releases and installs a chosen version via
//! `tauri-plugin-updater` (preserving Ed25519 signature verification).

use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_updater::UpdaterExt;
use url::Url;

use crate::room::AppState;
use crate::settings;

const RELEASES_API: &str = "https://api.github.com/repos/LucasWinner/crimson-screenlive/releases?per_page=10";
const DOWNLOAD_BASE: &str = "https://github.com/LucasWinner/crimson-screenlive/releases/download";

#[derive(Deserialize)]
struct GhAsset {
    name: String,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    published_at: Option<String>,
    assets: Vec<GhAsset>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseOption {
    pub tag: String,
    pub version: String,
    pub published_at: String,
}

fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let clean = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    let mut parts = clean.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch_part = parts.next()?.split('-').next()?;
    let patch = patch_part.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

#[tauri::command]
pub async fn list_previous_releases(app: AppHandle) -> Result<Vec<ReleaseOption>, String> {
    let current_ver = app.package_info().version.to_string();
    let current_tuple = parse_semver(&current_ver);

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent("crimson-screenlive")
        .build()
        .map_err(|e| format!("falha ao preparar cliente HTTP: {e}"))?;

    let releases: Vec<GhRelease> = client
        .get(RELEASES_API)
        .send()
        .await
        .map_err(|e| format!("não foi possível consultar versões no GitHub: {e}"))?
        .error_for_status()
        .map_err(|e| format!("erro ao consultar GitHub Releases: {e}"))?
        .json()
        .await
        .map_err(|e| format!("resposta inválida do GitHub: {e}"))?;

    let mut out: Vec<ReleaseOption> = releases
        .into_iter()
        .filter(|r| !r.draft && !r.prerelease)
        .filter(|r| r.assets.iter().any(|a| a.name == "latest.json"))
        .filter_map(|r| {
            let parsed = parse_semver(&r.tag_name)?;
            if let Some(cur) = current_tuple {
                if parsed >= cur {
                    return None;
                }
            }
            let version = format!("{}.{}.{}", parsed.0, parsed.1, parsed.2);
            Some(ReleaseOption {
                tag: r.tag_name,
                version,
                published_at: r.published_at.unwrap_or_default(),
            })
        })
        .collect();

    out.sort_by_key(|a| std::cmp::Reverse(parse_semver(&a.version)));
    Ok(out)
}

#[tauri::command]
pub async fn install_release(app: AppHandle, tag: String) -> Result<(), String> {
    let trimmed = tag.trim().strip_prefix('v').unwrap_or(tag.trim());
    let parsed = parse_semver(trimmed).ok_or_else(|| "tag de versão inválida".to_string())?;
    let expected = format!("{}.{}.{}", parsed.0, parsed.1, parsed.2);
    if trimmed != expected {
        return Err("tag de versão inválida".to_string());
    }
    let normalized_tag = format!("v{expected}");
    let manifest_url = Url::parse(&format!("{DOWNLOAD_BASE}/{normalized_tag}/latest.json"))
        .map_err(|e| format!("URL inválida: {e}"))?;

    let update = app
        .updater_builder()
        .endpoints(vec![manifest_url])
        .map_err(|e| format!("falha ao configurar endpoint: {e}"))?
        .version_comparator(|current, remote| remote.version != current)
        .build()
        .map_err(|e| format!("falha ao inicializar updater: {e}"))?
        .check()
        .await
        .map_err(|e| format!("não foi possível verificar a versão {normalized_tag}: {e}"))?
        .ok_or_else(|| format!("a versão {normalized_tag} não possui pacote compatível"))?;

    let app_ev = app.clone();
    let app_fin = app.clone();
    let mut downloaded: u64 = 0;
    update
        .download_and_install(
            move |chunk, total| {
                downloaded += chunk as u64;
                let pct = total.and_then(|t| (t > 0).then(|| ((downloaded * 100) / t).min(100) as u32));
                let _ = app_ev.emit(
                    "rollback-progress",
                    serde_json::json!({ "stage": "progress", "pct": pct }),
                );
            },
            move || {
                let _ = app_fin.emit(
                    "rollback-progress",
                    serde_json::json!({ "stage": "installing", "pct": 100 }),
                );
            },
        )
        .await
        .map_err(|e| format!("falha ao instalar {normalized_tag}: {e}"))?;

    // Skip the current version on automatic startup checks only after install succeeded.
    let mut saved = settings::load(&app);
    saved.skip_version = Some(app.package_info().version.to_string());
    if let Err(e) = settings::save_json(&app, &saved) {
        log::warn!("could not persist skipVersion after rollback: {e}");
    }

    app.state::<AppState>().shutdown();
    app.restart();
}

#[cfg(test)]
mod tests {
    use super::parse_semver;

    #[test]
    fn parses_release_tags() {
        assert_eq!(parse_semver("v1.0.4"), Some((1, 0, 4)));
        assert_eq!(parse_semver("1.0.0"), Some((1, 0, 0)));
        assert_eq!(parse_semver("v2.1.3-rc1"), Some((2, 1, 3)));
        assert_eq!(parse_semver("invalid"), None);
        assert_eq!(parse_semver("v1.0"), None);
    }
}
