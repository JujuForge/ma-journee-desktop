//! Diagnostic et maintenance : trace d'un plantage, dossier des journaux, vidage du cache du moteur
//! web apres une mise a jour.

use tauri::Manager;

use crate::window::open_in_browser;

fn crash_log_path(app: &tauri::AppHandle) -> std::path::PathBuf {
    app.path().app_log_dir().unwrap_or_else(|_| std::env::temp_dir()).join("last_panic.log")
}

/// Si l'app a plante lors de la session precedente (cf. `install_panic_hook`), reverse
/// le detail dans le journal normal au demarrage suivant, pour qu'il soit inclus
/// automatiquement dans un futur "Signaler un probleme" comme le reste du journal
/// technique, sans plomberie supplementaire.
pub(crate) fn report_previous_crash_if_any(app: &tauri::AppHandle) {
    let path = crash_log_path(app);
    if let Ok(content) = std::fs::read_to_string(&path) {
        log::error!("Crash detecte au demarrage precedent :\n{}", content);
        let _ = std::fs::remove_file(&path);
    }
}

/// Installe un hook de panic qui ecrit le detail du crash sur disque avant l'abort.
/// En profil release, `panic = "abort"` (Cargo.toml) : un panic sur n'importe quel
/// thread, y compris les boucles de fond demarrees plus bas, tue tout le processus
/// instantanement sans laisser de trace visible. Le hook s'execute quand meme juste
/// avant l'abort (sur le thread qui panique). Ecriture disque directe plutot que via
/// `log`/tauri-plugin-log : ce dernier peut bufferiser, ce qui ne garantirait pas que
/// le message atteigne le disque avant la mort du processus. Le hook precedent (affichage sur
/// stderr) est rappele ensuite, pour que les panics restent visibles en developpement.
pub(crate) fn install_panic_hook(app: &tauri::AppHandle) {
    let path = crash_log_path(app);
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "emplacement inconnu".to_string());
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "message indisponible".to_string());
        let thread = std::thread::current().name().unwrap_or("inconnu").to_string();
        let backtrace = std::backtrace::Backtrace::force_capture();
        let content = format!(
            "Ma Journee v{} - panic sur le thread '{}' a {}\n{}\n\nPile d'appels :\n{}\n",
            env!("CARGO_PKG_VERSION"),
            thread,
            location,
            message,
            backtrace
        );
        let _ = std::fs::write(&path, content);
        previous_hook(info);
    }));
}

#[tauri::command]
pub fn open_log_folder(app: tauri::AppHandle) -> Result<(), String> {
    let dir = app.path().app_log_dir().map_err(|e| e.to_string())?;
    // `opener` signale un chemin inexistant sous Linux : on s'assure donc que le dossier existe.
    let _ = std::fs::create_dir_all(&dir);
    open_in_browser(&dir.to_string_lossy())
}

/// Logique pure (aucun acces disque) pour rester testable independamment de
/// `clear_webview_cache_if_updated`. `last` peut contenir un retour a la ligne final
/// (lu depuis un fichier ecrit par `std::fs::write`), d'ou le `trim()` cote uniquement.
fn has_version_changed(last: &str, current: &str) -> bool {
    last.trim() != current
}

pub(crate) fn clear_webview_cache_if_updated(app: &tauri::AppHandle) {
    let current = env!("CARGO_PKG_VERSION");
    let config_dir = match app.path().app_config_dir() {
        Ok(d) => d,
        Err(_) => return,
    };
    let marker = config_dir.join("last_version.txt");
    let last = std::fs::read_to_string(&marker).unwrap_or_default();
    if !has_version_changed(&last, current) {
        return;
    }
    if let Ok(data_dir) = app.path().app_data_dir() {
        // WebKitGTK (Linux) : cache HTTP seulement. Ne pas vider CacheStorage (cache du
        // Service Worker, qui gere deja ses versions) : sinon l'app ne demarre plus hors ligne.
        let _ = std::fs::remove_dir_all(data_dir.join("WebKitCache"));
    }
    // WebView2 (Windows) : profil dans app_local_data_dir (AppData\Local), pas dans
    // app_data_dir (Roaming). Ne vider que le cache HTTP et le cache de code JS : le reste
    // du profil contient le cache du Service Worker, localStorage et IndexedDB.
    #[cfg(windows)]
    if let Ok(local_dir) = app.path().app_local_data_dir() {
        let profile = local_dir.join("EBWebView").join("Default");
        let _ = std::fs::remove_dir_all(profile.join("Cache"));
        let _ = std::fs::remove_dir_all(profile.join("Code Cache"));
    }
    let _ = std::fs::create_dir_all(&config_dir);
    let _ = std::fs::write(&marker, current);
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── has_version_changed() ────────────────────────────────────────────────

    #[test]
    fn no_change_when_versions_are_equal() {
        assert!(!has_version_changed("0.18.0", "0.18.0"));
    }

    #[test]
    fn change_detected_on_different_versions() {
        assert!(has_version_changed("0.17.0", "0.18.0"));
    }

    #[test]
    fn trailing_whitespace_in_last_is_ignored() {
        assert!(!has_version_changed("0.18.0\n", "0.18.0"));
    }

    #[test]
    fn empty_last_counts_as_a_change_first_run() {
        assert!(has_version_changed("", "0.18.0"));
    }
}
