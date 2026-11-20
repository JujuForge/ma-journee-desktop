//! App bureau Ma Journee : enveloppe Tauri autour de l'app web. Ce fichier assemble les modules.

use std::sync::{Arc, Mutex};

use tauri::Manager;

mod diagnostics;
mod files;
mod lock;
mod notifications;
mod offline;
mod settings;
mod storage;
mod updater;
mod window;

use notifications::SharedNotifications;
use settings::{DesktopAppSettings, SharedAppSettings};
use updater::PendingUpdateVersion;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    window::mark_started();
    #[cfg(target_os = "linux")]
    window::disable_gtk_global_appmenu();

    let custom_notifications: SharedNotifications = Arc::new(Mutex::new(Vec::new()));
    let pending_update: PendingUpdateVersion = Arc::new(Mutex::new(None));
    let app_settings: SharedAppSettings = Arc::new(Mutex::new(DesktopAppSettings::default()));

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            // Deuxieme lancement : reafficher la fenetre existante au lieu de creer un
            // nouveau processus (qui dupliquerait l'icone tray).
            log::info!("Deuxieme lancement detecte, fenetre existante reaffichee");
            window::show_and_focus_main_window(app);
        }))
        .plugin(
            tauri_plugin_log::Builder::new()
                .target(tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::LogDir {
                    file_name: Some("majournee-desktop".into()),
                }))
                .level(log::LevelFilter::Info)
                .max_file_size(2_000_000)
                .rotation_strategy(tauri_plugin_log::RotationStrategy::KeepOne)
                .build(),
        )
        // Boite « Enregistrer sous » des fichiers telecharges par l'app web (files.rs)
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--hidden"]),
        ))
        // Taille/position/etat maximise memorises, restaures automatiquement a la creation de la
        // fenetre. VISIBLE est volontairement exclu : sinon le plugin reaffichait la fenetre au
        // demarrage --hidden si l'app avait ete quittee fenetre ouverte (Ctrl+Q). La visibilite
        // reste geree par --hidden et par le masquage dans le tray a la fermeture.
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(
                    tauri_plugin_window_state::StateFlags::SIZE
                        | tauri_plugin_window_state::StateFlags::POSITION
                        | tauri_plugin_window_state::StateFlags::MAXIMIZED,
                )
                .build(),
        )
        // Page locale de l'ecran de verrouillage (fonctionne hors ligne, voir lock.rs)
        .register_uri_scheme_protocol(lock::PROTOCOL, |_ctx, request| lock::serve_asset(&request))
        // Page hors ligne de la fenetre principale (premier lancement sans reseau, voir offline.rs)
        .register_uri_scheme_protocol(offline::PROTOCOL, |_ctx, request| {
            offline::serve_asset(&request, window::FRONTEND.1)
        })
        .manage(custom_notifications.clone())
        .manage(pending_update.clone())
        .manage(app_settings.clone())
        .setup(move |app| {
            // En tout premier : reverse un eventuel crash de la session precedente dans
            // le journal, puis installe le hook qui capturera un panic de celle-ci.
            diagnostics::report_previous_crash_if_any(app.handle());
            diagnostics::install_panic_hook(app.handle());

            // Charger les notifications personnalisees persistees (avec migration
            // automatique depuis l'ancien reglage "Bilan de la semaine" si besoin)
            *custom_notifications.lock().unwrap() = notifications::load_notifications(app.handle());
            *app_settings.lock().unwrap() = settings::load_app_settings(app.handle());

            // Verrouillage : l'app demarre verrouillee si le verrou est actif
            app.manage(lock::load(app.handle()));

            // Vide le cache WebKit si la version du binaire a change
            diagnostics::clear_webview_cache_if_updated(app.handle());

            // Lancement via l'autostart : demarre minimise dans le tray
            let start_hidden = std::env::args().any(|a| a == "--hidden");

            let menu = window::build_app_menu(app)?;
            window::handle_app_menu_events(app);
            let win = window::build_main_window(app, menu)?;
            window::apply_theme_background(&win, &app_settings);
            if !start_hidden {
                window::reveal_main_window_when_ready(app.handle());
            }

            // Linux : le relay mcp.majournee.com est desormais un sous-domaine de majournee.com
            // (charge dans la fenetre), donc le cookie de session mj_session est same-site.
            // WebKitGTK bloque par defaut uniquement les cookies TIERS
            // (WEBKIT_COOKIE_POLICY_ACCEPT_NO_THIRD_PARTY) ; un cookie same-site passe sans
            // contournement. Avant la migration mcp.jujuforge.fr -> mcp.majournee.com, ce cookie
            // etait cross-site et necessitait de forcer CookieAcceptPolicy::Always.

            window::hide_to_tray_on_close(&win, app_settings.clone());
            window::build_tray(app)?;

            // Thread de declenchement des notifications personnalisees
            notifications::start_notification_loop(custom_notifications.clone(), app.handle().clone());

            // Verification de mise a jour au demarrage, puis en boucle toutes les 6h
            // (l'app reste residente dans le tray, une session peut durer des jours sans redemarrage)
            updater::start_update_check_loop(app.handle().clone(), pending_update.clone(), app_settings.clone());

            // Verrouillage au reveil apres une mise en veille
            lock::start_sleep_watchdog(app.handle().clone());

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            notifications::get_custom_notifications,
            notifications::set_custom_notifications,
            notifications::notify,
            updater::get_pending_update,
            updater::check_for_update_now,
            updater::install_update,
            settings::get_platform,
            settings::get_app_version,
            settings::get_autostart,
            settings::set_autostart,
            settings::get_update_notif_enabled,
            settings::set_update_notif_enabled,
            settings::set_appearance,
            window::open_url,
            window::update_tray_status,
            diagnostics::open_log_folder,
            files::save_file,
            offline::frontend_ready,
            lock::lock_status,
            lock::lock_unlock_with_code,
            lock::lock_unlock_with_hello,
            lock::lock_configure,
            lock::lock_reset,
            lock::open_lock_settings
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
