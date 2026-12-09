//! Mises a jour : verification periodique, verification manuelle et installation avec progression.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use tauri::Emitter;

use crate::{notifications::send_notification, settings::SharedAppSettings};

pub type PendingUpdateVersion = Arc<Mutex<Option<String>>>;

#[tauri::command]
pub fn get_pending_update(state: tauri::State<'_, PendingUpdateVersion>) -> Option<String> {
    state.lock().unwrap().clone()
}

/// Empeche deux installations simultanees (ex: double clic sur "Installer").
static UPDATE_INSTALLING: AtomicBool = AtomicBool::new(false);

/// Libere `UPDATE_INSTALLING` si l'installation echoue (sortie anticipee par `?`).
struct UpdateInstallGuard;

impl Drop for UpdateInstallGuard {
    fn drop(&mut self) {
        UPDATE_INSTALLING.store(false, Ordering::SeqCst);
    }
}

/// Palier de progression du telechargement : le pourcentage si la taille totale est connue,
/// sinon le nombre de Mo recus. Un evenement n'est emis qu'a chaque changement de palier.
fn progress_step(downloaded: u64, total: Option<u64>) -> u64 {
    match total {
        Some(total) if total > 0 => downloaded.min(total) * 100 / total,
        _ => downloaded / 1_000_000,
    }
}

#[derive(Clone, serde::Serialize)]
struct UpdateDownloadProgress {
    downloaded: u64,
    total: Option<u64>,
}

#[tauri::command]
pub async fn install_update(app: tauri::AppHandle) -> Result<(), String> {
    use tauri_plugin_updater::UpdaterExt;
    if UPDATE_INSTALLING.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        log::warn!("Installation de mise a jour deja en cours, demande ignoree");
        return Err("Installation deja en cours".to_string());
    }
    let _guard = UpdateInstallGuard;
    let update = app
        .updater()
        .map_err(|e| e.to_string())?
        .check()
        .await
        .map_err(|e| {
            log::error!("Echec check() pendant install_update: {}", e);
            e.to_string()
        })?
        .ok_or_else(|| "Aucune mise a jour disponible".to_string())?;
    log::info!("Installation de la mise a jour v{}", update.version);
    // Progression relayee au frontend (evenement "update-download-progress"), comme "native-menu".
    let downloaded = AtomicU64::new(0);
    let total = Mutex::new(None);
    let last_step = AtomicU64::new(u64::MAX);
    let emit_progress = |downloaded, total| {
        let _ = app.emit("update-download-progress", UpdateDownloadProgress { downloaded, total });
    };
    update
        .download_and_install(
            |chunk, content_length| {
                let now = downloaded.fetch_add(chunk as u64, Ordering::Relaxed) + chunk as u64;
                *total.lock().unwrap() = content_length;
                let step = progress_step(now, content_length);
                if last_step.swap(step, Ordering::Relaxed) != step {
                    emit_progress(now, content_length);
                }
            },
            // Dernier evenement, utile surtout quand la taille totale est inconnue.
            || emit_progress(downloaded.load(Ordering::Relaxed), *total.lock().unwrap()),
        )
        .await
        .map_err(|e| {
            log::error!("Echec telechargement/installation: {}", e);
            e.to_string()
        })?;
    app.restart();
}

const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(6 * 3600);

const UPDATE_RETRY_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Apres un echec (ex: reseau indisponible juste apres le demarrage), nouvel essai rapide
/// plutot que d'attendre l'intervalle normal de 6 h.
fn next_update_check_delay(succeeded: bool) -> Duration {
    if succeeded { UPDATE_CHECK_INTERVAL } else { UPDATE_RETRY_INTERVAL }
}

async fn check_for_update(
    app: &tauri::AppHandle,
    pending_update: &PendingUpdateVersion,
    app_settings: &SharedAppSettings,
) -> Result<Option<String>, String> {
    use tauri_plugin_updater::UpdaterExt;
    let already_known = pending_update.lock().unwrap().clone();
    let updater = app.updater().map_err(|e| {
        log::error!("Updater indisponible: {}", e);
        e.to_string()
    })?;
    match updater.check().await {
        Ok(Some(update)) => {
            let version = update.version.clone();
            log::info!("Mise a jour disponible: v{}", version);
            *pending_update.lock().unwrap() = Some(version.clone());
            // N'avertit qu'une seule fois par version detectee, meme si le check tourne en boucle
            if already_known.as_deref() != Some(version.as_str()) && app_settings.lock().unwrap().update_notif_enabled {
                send_notification(
                    app,
                    "Mise à jour disponible",
                    &format!("Version {} disponible. Ouvrez Ma Journée pour l'installer.", version),
                );
            }
            Ok(Some(version))
        }
        Ok(None) => {
            log::info!("Aucune mise a jour disponible");
            Ok(None)
        }
        Err(e) => {
            log::error!("Echec verification mise a jour: {}", e);
            Err(e.to_string())
        }
    }
}

/// Verification manuelle declenchee depuis les reglages (bouton "Verifier maintenant").
/// Utile quand la verification automatique en arriere-plan n'a pas encore tourne ou a
/// echoue silencieusement (ex: reseau indisponible juste apres le lancement), laissant
/// l'etat "A jour" affiche par defaut sans avoir jamais reellement verifie.
#[tauri::command]
pub async fn check_for_update_now(
    app: tauri::AppHandle,
    pending_update: tauri::State<'_, PendingUpdateVersion>,
    app_settings: tauri::State<'_, SharedAppSettings>,
) -> Result<Option<String>, String> {
    let pending_update = pending_update.inner().clone();
    let app_settings = app_settings.inner().clone();
    check_for_update(&app, &pending_update, &app_settings).await
}

pub(crate) fn start_update_check_loop(
    app: tauri::AppHandle,
    pending_update: PendingUpdateVersion,
    app_settings: SharedAppSettings,
) {
    thread::spawn(move || {
        loop {
            let result = tauri::async_runtime::block_on(check_for_update(&app, &pending_update, &app_settings));
            wait_for_next_check(next_update_check_delay(result.is_ok()));
        }
    });
}

/// Pas d'attente entre deux controles de l'echeance de la prochaine verification.
const UPDATE_WAIT_TICK: Duration = Duration::from_secs(60);

/// Attend `delay` en temps reel, mise en veille comprise. Un simple `thread::sleep(delay)` ne
/// suffit pas : son horloge s'arrete pendant la suspension (Linux), si bien qu'un portable mis en
/// veille chaque nuit verifiait bien moins souvent que toutes les 6 h. Ici, l'heure murale est
/// relue a chaque pas : au reveil, la verification part dans la minute si l'echeance est passee.
fn wait_for_next_check(delay: Duration) {
    let due = SystemTime::now() + delay;
    let started = Instant::now();
    while !is_update_check_due(SystemTime::now(), due, started.elapsed(), delay) {
        thread::sleep(UPDATE_WAIT_TICK);
    }
}

/// Echeance atteinte selon l'heure murale (couvre la mise en veille), ou selon l'horloge
/// monotone (garde-fou si l'heure systeme recule, ex: correction NTP ou reglage manuel).
fn is_update_check_due(wall_now: SystemTime, due: SystemTime, monotonic_elapsed: Duration, delay: Duration) -> bool {
    wall_now >= due || monotonic_elapsed >= delay
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── progress_step() ───────────────────────────────────────────────────────

    #[test]
    fn progress_step_is_a_percentage_when_total_is_known() {
        assert_eq!(progress_step(0, Some(200)), 0);
        assert_eq!(progress_step(99, Some(200)), 49);
        assert_eq!(progress_step(200, Some(200)), 100);
        assert_eq!(progress_step(250, Some(200)), 100); // borne a 100 %
    }

    #[test]
    fn progress_step_counts_megabytes_when_total_is_unknown() {
        assert_eq!(progress_step(999_999, None), 0);
        assert_eq!(progress_step(2_500_000, None), 2);
        assert_eq!(progress_step(2_500_000, Some(0)), 2);
    }

    // ── next_update_check_delay() ─────────────────────────────────────────────

    #[test]
    fn update_check_retries_sooner_after_a_failure() {
        assert_eq!(next_update_check_delay(true), UPDATE_CHECK_INTERVAL);
        assert_eq!(next_update_check_delay(false), UPDATE_RETRY_INTERVAL);
        assert!(UPDATE_RETRY_INTERVAL < UPDATE_CHECK_INTERVAL);
    }

    // ── is_update_check_due() ─────────────────────────────────────────────────

    const HOUR: Duration = Duration::from_secs(3600);

    #[test]
    fn update_check_is_not_due_before_the_delay() {
        let start = SystemTime::UNIX_EPOCH + 1000 * HOUR;
        assert!(!is_update_check_due(start + HOUR, start + 6 * HOUR, HOUR, 6 * HOUR));
    }

    #[test]
    fn update_check_is_due_after_sleep_even_if_the_monotonic_clock_stood_still() {
        // 8 h de veille : l'horloge monotone n'a avance que de 10 min.
        let start = SystemTime::UNIX_EPOCH + 1000 * HOUR;
        assert!(is_update_check_due(start + 8 * HOUR, start + 6 * HOUR, Duration::from_secs(600), 6 * HOUR));
    }

    #[test]
    fn update_check_is_due_when_the_system_clock_went_back() {
        // Heure systeme reculee de 2 h : l'horloge monotone prend le relais.
        let start = SystemTime::UNIX_EPOCH + 1000 * HOUR;
        assert!(is_update_check_due(start + 4 * HOUR, start + 6 * HOUR, 6 * HOUR, 6 * HOUR));
    }
}
