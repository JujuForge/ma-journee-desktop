//! Reglages de l'app bureau (`app_settings.json`) : notification de mise a jour, astuce du tray,
//! apparence reprise du site, et petites commandes d'information (version, plateforme, demarrage
//! automatique).

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use tauri::Manager;

use crate::storage::{self, LoadResult};

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct DesktopAppSettings {
    pub update_notif_enabled: bool,
    #[serde(default)]
    pub tray_hint_shown: bool,
    #[serde(default)]
    pub appearance: Appearance,
}

impl Default for DesktopAppSettings {
    fn default() -> Self {
        Self { update_notif_enabled: true, tray_hint_shown: false, appearance: Appearance::default() }
    }
}

/// Theme ("system", "light", "dark") et couleur d'accent ("amber", "violet"...) choisis sur le
/// site, stockes dans son localStorage (`mj_theme`, `mj_accent`). Memorises ici pour que l'ecran
/// de verrouillage, page locale d'une autre origine, reprenne l'apparence de l'app.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct Appearance {
    pub theme: String,
    pub accent: String,
}

impl Default for Appearance {
    fn default() -> Self {
        Self { theme: "system".to_string(), accent: "amber".to_string() }
    }
}

pub type SharedAppSettings = Arc<Mutex<DesktopAppSettings>>;

#[tauri::command]
pub fn get_update_notif_enabled(state: tauri::State<'_, SharedAppSettings>) -> bool {
    state.lock().unwrap().update_notif_enabled
}

#[tauri::command]
pub fn set_update_notif_enabled(
    state: tauri::State<'_, SharedAppSettings>,
    app: tauri::AppHandle,
    enabled: bool,
) -> Result<(), String> {
    let mut settings = state.lock().unwrap();
    let updated = DesktopAppSettings { update_notif_enabled: enabled, ..settings.clone() };
    save_app_settings(&app, &updated).inspect_err(|e| {
        log::error!("Echec sauvegarde des reglages de l'app : {}", e);
    })?;
    *settings = updated;
    log::info!("Notification de mise a jour {}", if enabled { "activee" } else { "desactivee" });
    Ok(())
}

/// Script execute dans la fenetre principale pour relever l'apparence choisie sur le site.
pub(crate) const REPORT_APPEARANCE_JS: &str = "try{window.__TAURI__.core.invoke('set_appearance',{theme:localStorage.getItem('mj_theme')||'system',accent:localStorage.getItem('mj_accent')||'amber'}).catch(function(){});}catch(e){}";

/// Valeurs inconnues ignorees cote ecran de verrouillage (accent par defaut) ; le format reste
/// borne car il vient de la page distante.
fn is_valid_appearance(appearance: &Appearance) -> bool {
    matches!(appearance.theme.as_str(), "system" | "light" | "dark")
        && (1..=16).contains(&appearance.accent.len())
        && appearance.accent.bytes().all(|b| b.is_ascii_lowercase())
}

#[tauri::command]
pub fn set_appearance(
    state: tauri::State<'_, SharedAppSettings>,
    app: tauri::AppHandle,
    theme: String,
    accent: String,
) -> Result<(), String> {
    let appearance = Appearance { theme, accent };
    if !is_valid_appearance(&appearance) {
        return Err("Apparence invalide".to_string());
    }
    let mut settings = state.lock().unwrap();
    // Appele a chaque chargement de page : n'ecrit sur disque qu'en cas de changement.
    if settings.appearance == appearance {
        return Ok(());
    }
    let updated = DesktopAppSettings { appearance, ..settings.clone() };
    save_app_settings(&app, &updated).inspect_err(|e| {
        log::error!("Echec sauvegarde des reglages de l'app : {}", e);
    })?;
    *settings = updated;
    Ok(())
}

const APP_SETTINGS_FILE: &str = "app_settings.json";

fn config_file(app: &tauri::AppHandle, name: &str) -> Option<PathBuf> {
    app.path().app_config_dir().ok().map(|d| d.join(name))
}

pub(crate) fn save_app_settings(app: &tauri::AppHandle, settings: &DesktopAppSettings) -> Result<(), String> {
    let path = config_file(app, APP_SETTINGS_FILE).ok_or("dossier de configuration introuvable")?;
    storage::save_json(&path, settings)
}

pub(crate) fn load_app_settings(app: &tauri::AppHandle) -> DesktopAppSettings {
    match config_file(app, APP_SETTINGS_FILE).map(|p| storage::load_json(&p)) {
        Some(LoadResult::Loaded(settings)) => settings,
        _ => DesktopAppSettings::default(),
    }
}

#[tauri::command]
pub fn get_app_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[tauri::command]
pub fn get_platform() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        "linux"
    }
    #[cfg(target_os = "windows")]
    {
        "windows"
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        "other"
    }
}

#[tauri::command]
pub fn get_autostart(app: tauri::AppHandle) -> bool {
    use tauri_plugin_autostart::ManagerExt;
    app.autolaunch().is_enabled().unwrap_or(false)
}

#[tauri::command]
pub fn set_autostart(app: tauri::AppHandle, enabled: bool) -> Result<(), String> {
    use tauri_plugin_autostart::ManagerExt;
    let autolaunch = app.autolaunch();
    let result = if enabled { autolaunch.enable() } else { autolaunch.disable() };
    match &result {
        Ok(()) => log::info!("Autostart configure (enabled={})", enabled),
        Err(e) => log::error!("Echec configuration autostart (enabled={}): {}", enabled, e),
    }
    result.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── JSON persiste (contrat avec les versions precedentes) ─────────────────

    #[test]
    fn app_settings_without_tray_hint_loads_with_default() {
        let s: DesktopAppSettings = serde_json::from_str(r#"{"update_notif_enabled":false}"#).unwrap();
        assert!(!s.update_notif_enabled);
        assert!(!s.tray_hint_shown);
        assert_eq!(s.appearance, Appearance::default());
    }

    // ── is_valid_appearance() ─────────────────────────────────────────────────

    #[test]
    fn accepts_site_themes_and_accent_keys() {
        for theme in ["system", "light", "dark"] {
            assert!(is_valid_appearance(&Appearance { theme: theme.to_string(), accent: "violet".to_string() }));
        }
    }

    #[test]
    fn rejects_unknown_theme_or_malformed_accent() {
        let check = |theme: &str, accent: &str| {
            is_valid_appearance(&Appearance { theme: theme.to_string(), accent: accent.to_string() })
        };
        assert!(!check("sepia", "amber"));
        assert!(!check("dark", ""));
        assert!(!check("dark", "Amber"));
        assert!(!check("dark", "#cb4f00"));
        assert!(!check("dark", &"a".repeat(17)));
    }
}
