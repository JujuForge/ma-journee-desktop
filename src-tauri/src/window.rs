//! Fenetre principale : affichage au premier rendu, navigation, liens externes, barre de menu et
//! icone de la zone de notification.

use std::{
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use tauri::{
    Emitter, Manager,
    menu::{Menu, MenuItem, PredefinedMenuItem, Submenu},
    tray::TrayIconBuilder,
};

use crate::{
    lock,
    notifications::send_notification,
    offline,
    settings::{REPORT_APPEARANCE_JS, SharedAppSettings, save_app_settings},
};

/// Site charge dans la fenetre principale (hote, URL). En debug (cargo run / tauri dev), le
/// serveur local demarre par beforeDevCommand (tauri.conf.json) plutot que la prod : sans ce
/// branchement, la fenetre chargeait toujours https://majournee.com meme en dev, rendant
/// devUrl/beforeDevCommand inoperants malgre une config par ailleurs correcte.
#[cfg(debug_assertions)]
pub(crate) const FRONTEND: (&str, &str) = ("localhost", "http://localhost:1420");

#[cfg(not(debug_assertions))]
pub(crate) const FRONTEND: (&str, &str) = ("majournee.com", "https://majournee.com");

/// Sous GNOME (et derives : Ubuntu, Pop!_OS...), le module GTK `appmenu-gtk-module` est
/// charge par defaut via `GTK_MODULES` et tente de deporter la barre de menu vers le HUD
/// global de GNOME Shell, retire des versions recentes de GNOME. Resultat : le menu reste
/// pleinement fonctionnel (evenements, accelerateurs clavier) mais ne s'affiche nulle part,
/// y compris la barre classique sous le titre. On l'exclut explicitement pour forcer ce
/// rendu classique, sans toucher aux autres modules GTK eventuellement charges (ex: ibus).
#[cfg(target_os = "linux")]
pub(crate) fn disable_gtk_global_appmenu() {
    if let Ok(modules) = std::env::var("GTK_MODULES") {
        let filtered: Vec<&str> = modules.split(':').filter(|m| !m.contains("appmenu")).collect();
        // `set_var` est unsafe depuis l'edition 2024 (non thread-safe en general), mais sans
        // risque ici : appele en tout premier dans `run()`, avant que quoi que ce soit
        // (Tauri, GTK...) n'ait demarre le moindre thread susceptible de lire l'environnement.
        unsafe {
            std::env::set_var("GTK_MODULES", filtered.join(":"));
        }
    }
}

/// Instant du lancement, pour le temps d'affichage de la fenetre ecrit dans le journal.
static STARTED_AT: OnceLock<Instant> = OnceLock::new();

/// A appeler en tout premier dans `run()`.
pub(crate) fn mark_started() {
    let _ = STARTED_AT.set(Instant::now());
}

/// Fenetre principale a afficher des le premier rendu de l'app web (`frontend_ready`), et non a
/// sa creation : sinon une fenetre vide reste visible le temps du chargement de la page.
static REVEAL_PENDING: AtomicBool = AtomicBool::new(false);

/// Affichage de secours si l'app web ne se signale pas (connexion lente, page hors ligne).
const REVEAL_FALLBACK: Duration = Duration::from_secs(3);

pub(crate) fn reveal_main_window_when_ready(app: &tauri::AppHandle) {
    // Verrou actif : l'ecran de verrouillage (page locale) s'affiche tout de suite
    if lock::is_locked(app) {
        show_and_focus_main_window(app);
        return;
    }
    REVEAL_PENDING.store(true, Ordering::SeqCst);
    let app = app.clone();
    thread::spawn(move || {
        thread::sleep(REVEAL_FALLBACK);
        reveal_main_window_if_pending(&app, "delai de secours");
    });
}

/// Appelee au premier rendu de l'app web (offline::frontend_ready) et par le delai de secours :
/// la premiere des deux affiche la fenetre.
pub(crate) fn reveal_main_window_if_pending(app: &tauri::AppHandle, reason: &str) {
    if !REVEAL_PENDING.swap(false, Ordering::SeqCst) {
        return;
    }
    let elapsed = STARTED_AT.get().map(|t| t.elapsed().as_millis()).unwrap_or(0);
    log::info!("Fenetre principale affichee apres {} ms ({})", elapsed, reason);
    show_and_focus_main_window(app);
}

/// Fond de la fenetre (avant le premier rendu de la page) aux couleurs du theme de l'app web
/// (`--color-bg` de css/base.css) : pas d'eclair blanc au demarrage en theme sombre.
fn window_background(dark: bool) -> tauri::window::Color {
    if dark { tauri::window::Color(0x18, 0x19, 0x1a, 0xff) } else { tauri::window::Color(0xf5, 0xf5, 0xf7, 0xff) }
}

/// Applique le fond du dernier theme choisi sur le site (`set_appearance`) ; "system" : theme de l'OS.
pub(crate) fn apply_theme_background(win: &tauri::WebviewWindow, app_settings: &SharedAppSettings) {
    let theme = app_settings.lock().unwrap().appearance.theme.clone();
    let dark = match theme.as_str() {
        "dark" => true,
        "light" => false,
        _ => matches!(win.theme(), Ok(tauri::Theme::Dark)),
    };
    if let Err(e) = win.set_background_color(Some(window_background(dark))) {
        log::warn!("Echec application de la couleur de fond : {}", e);
    }
}

/// Reaffiche et donne le focus a la fenetre principale (utilise par le tray, le
/// second lancement en single-instance, et le clic sur une notification). App verrouillee :
/// affiche l'ecran de verrouillage a la place.
pub(crate) fn show_and_focus_main_window(app: &tauri::AppHandle) {
    if lock::is_locked(app) {
        lock::show_window(app, lock::Mode::Unlock);
        return;
    }
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.set_focus();
    }
}

/// N'autorise que http/https/mailto. Sans ce garde, une chaine arbitraire (issue du
/// frontend distant) passee a `start`/`xdg-open` pourrait lancer un executable local
/// ou un chemin UNC (ex: `start "" \\host\evil.exe`).
fn is_allowed_url_scheme(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://") || url.starts_with("mailto:")
}

enum NavigationAction {
    /// Page du site de l'app ou page hors ligne locale : navigation normale dans la fenetre.
    Stay,
    /// Autre site http(s) ou mailto : ouvert dans l'application par defaut du systeme.
    OpenExternally,
    /// Tout le reste (file:, javascript:, data:...) : bloque, jamais transmis a l'OS.
    Block,
}

fn navigation_action(url: &tauri::Url, frontend_host: &str) -> NavigationAction {
    if url.host_str() == Some(frontend_host) || offline::is_offline_page(url) {
        NavigationAction::Stay
    } else if is_allowed_url_scheme(url.as_str()) {
        NavigationAction::OpenExternally
    } else {
        NavigationAction::Block
    }
}

#[tauri::command]
pub fn open_url(url: String) -> Result<(), String> {
    if is_allowed_url_scheme(&url) {
        open_in_browser(&url)
    } else {
        log::warn!("open_url refuse : schema non autorise");
        Err("Schema non autorise".to_string())
    }
}

/// Ouvre une URL (ou un chemin de fichier/dossier) avec l'application par defaut, via l'API
/// native de chaque OS (`opener` -> ShellExecuteW sous Windows, xdg-open sous Linux). L'URL est
/// transmise telle quelle a l'API systeme, sans jamais passer par un shell : contrairement a
/// l'ancien `cmd /C start "" <url>`, aucun metacaractere (`&`, `"`, `^`...) n'est reinterprete,
/// ce qui ferme le risque d'injection de commande sous Windows. Le schema reste par ailleurs
/// filtre en amont par [is_allowed_url_scheme] pour les appels issus du frontend.
/// Retourne une erreur si aucune application n'a pu etre lancee (ex: aucun client mail
/// associe a mailto: sous Windows), pour que l'appelant JS (invoke) puisse le detecter
/// au lieu de supposer un succes silencieux (voir open_url et feedback.js).
pub(crate) fn open_in_browser(url: &str) -> Result<(), String> {
    opener::open(url).map_err(|e| {
        log::warn!("Echec ouverture externe: {}", e);
        e.to_string()
    })
}

/// Barre de menu native (Fichier / Affichage). Les accelerateurs utilisent tous au moins un
/// modificateur (Ctrl/Cmd) : contrairement aux raccourcis lettre-seule de shortcuts.js (cote web),
/// un accelerateur de menu natif est intercepte au niveau fenetre/OS quel que soit le focus DOM, y
/// compris dans un champ de texte. Un accelerateur sans modificateur interromprait donc la frappe
/// normale.
pub(crate) fn build_app_menu(app: &tauri::App) -> tauri::Result<Menu<tauri::Wry>> {
    let new_task = MenuItem::with_id(app, "newTask", "Nouvelle tâche", true, Some("CmdOrCtrl+N"))?;
    let new_note = MenuItem::with_id(app, "newNote", "Nouvelle note", true, Some("CmdOrCtrl+Shift+N"))?;
    let new_deadline = MenuItem::with_id(app, "newDeadline", "Nouvelle échéance", true, Some("CmdOrCtrl+D"))?;
    let lock_settings = MenuItem::with_id(app, "menu-lock", "Verrouillage…", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "menu-quit", "Quitter", true, Some("CmdOrCtrl+Q"))?;
    let file_menu = Submenu::with_items(
        app,
        "Fichier",
        true,
        &[
            &new_task,
            &new_note,
            &new_deadline,
            &PredefinedMenuItem::separator(app)?,
            &lock_settings,
            &PredefinedMenuItem::separator(app)?,
            &quit,
        ],
    )?;

    let search = MenuItem::with_id(app, "search", "Rechercher", true, Some("CmdOrCtrl+F"))?;
    let today = MenuItem::with_id(app, "today", "Aujourd'hui", true, Some("CmdOrCtrl+Home"))?;
    let weekly = MenuItem::with_id(app, "weekly", "Ma semaine", true, None::<&str>)?;
    let weekly_prep = MenuItem::with_id(app, "weeklyPrep", "Préparation de la semaine", true, None::<&str>)?;
    let refresh = MenuItem::with_id(app, "refresh", "Actualiser", true, Some("CmdOrCtrl+R"))?;
    let settings = MenuItem::with_id(app, "settings", "Réglages", true, Some("CmdOrCtrl+,"))?;
    let help = MenuItem::with_id(app, "help", "Afficher les raccourcis", true, Some("F1"))?;
    let view_menu = Submenu::with_items(
        app,
        "Affichage",
        true,
        &[&search, &today, &weekly, &weekly_prep, &refresh, &PredefinedMenuItem::separator(app)?, &settings, &help],
    )?;

    Menu::with_items(app, &[&file_menu, &view_menu])
}

/// "menu-quit" et "menu-lock" sont traites directement ici (sans aller-retour JS) ; tout autre id
/// est relaye au frontend qui reutilise les memes handlers que les raccourcis clavier web
/// (buildShortcutHandlers()).
pub(crate) fn handle_app_menu_events(app: &tauri::App) {
    app.on_menu_event(|app, event| {
        let id = event.id.as_ref();
        if id == "menu-quit" {
            log::info!("Fermeture demandee via le menu Fichier");
            app.exit(0);
            return;
        }
        if id == "menu-lock" {
            lock::open_settings(app);
            return;
        }
        let _ = app.emit("native-menu", id.to_string());
    });
}

/// Cree la fenetre principale, avec interception de navigation. Cachee a la creation : voir
/// `reveal_main_window_when_ready`.
pub(crate) fn build_main_window(app: &tauri::App, menu: Menu<tauri::Wry>) -> tauri::Result<tauri::WebviewWindow> {
    let (frontend_host, frontend_url) = FRONTEND;
    tauri::WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::External(frontend_url.parse().unwrap()))
        .title(if cfg!(debug_assertions) { "Ma Journée (DEV)" } else { "Ma Journée" })
        .menu(menu)
        .inner_size(1100.0, 750.0)
        .min_inner_size(380.0, 500.0)
        // Cachee a la creation : evite un flash a la taille par defaut avant que le plugin
        // window-state ne reapplique la taille/position memorisee.
        .visible(false)
        .initialization_script(
            r#"(function(){
        function openExt(url){if(window.__TAURI__)window.__TAURI__.core.invoke('open_url',{url:String(url)});}
        var _wo=window.open;
        window.open=function(url){if(url){openExt(url);return null;}return _wo.apply(this,arguments);};
        document.addEventListener('click',function(e){
            var a=e.target.closest('a');
            if(!a)return;
            if(a.target==='_blank'||a.protocol==='mailto:'){e.preventDefault();openExt(a.href);}
        },true);
    })();"#,
        )
        .initialization_script(format!(
            "document.addEventListener('DOMContentLoaded',function(){{{REPORT_APPEARANCE_JS}}});"
        ))
        .initialization_script(offline::READY_SCRIPT)
        .on_page_load(move |window, payload| {
            offline::on_page_load(window, payload.url(), payload.event(), frontend_url);
        })
        .on_navigation(move |url| match navigation_action(url, frontend_host) {
            NavigationAction::Stay => true,
            NavigationAction::OpenExternally => {
                let url_str = url.to_string();
                std::thread::spawn(move || {
                    let _ = open_in_browser(&url_str);
                });
                false
            }
            NavigationAction::Block => {
                log::warn!("Navigation refusee : schema non autorise");
                false
            }
        })
        .build()
}

/// Fermer la fenetre -> minimiser dans le tray. La toute premiere fois, une notification native
/// explique que l'app reste active en arriere-plan (sinon l'utilisateur pourrait croire qu'elle a
/// quitte).
pub(crate) fn hide_to_tray_on_close(win: &tauri::WebviewWindow, app_settings: SharedAppSettings) {
    let win_hide = win.clone();
    let close_app_handle = win.app_handle().clone();
    let close_app_settings = app_settings;
    win.on_window_event(move |event| {
        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            let _ = win_hide.hide();
            log::info!("Fenetre fermee, application conservee en arriere-plan");

            let mut settings = close_app_settings.lock().unwrap();
            if !settings.tray_hint_shown {
                settings.tray_hint_shown = true;
                if let Err(e) = save_app_settings(&close_app_handle, &settings) {
                    log::warn!("Echec sauvegarde des reglages de l'app : {}", e);
                }
                // Sous Linux (libayatana), le clic sur l'icone ouvre le menu au lieu de la
                // fenetre, et sans extension de tray (GNOME) l'icone n'apparait pas du tout :
                // relancer l'app rouvre alors la fenetre (single-instance).
                let body = if cfg!(target_os = "linux") {
                    "Fermer la fenêtre ne quitte pas l'application : elle reste active en arrière-plan. Pour la rouvrir, utilisez « Ouvrir Ma Journée » dans le menu de son icône, ou relancez l'application."
                } else {
                    "Fermer la fenêtre ne quitte pas l'application : elle reste active dans la zone de notification, un clic sur son icône la rouvre."
                };
                send_notification(&close_app_handle, "Ma Journée continue en arrière-plan", body);
            }
            // Apres l'astuce ci-dessus, qui ne doit pas etre masquee.
            lock::lock_now(&close_app_handle);
        }
    });
}

/// Handle vers l'item de menu (non cliquable) affichant le statut du jour dans le
/// menu clic droit du tray, pour pouvoir le mettre a jour depuis une commande
/// appelee bien apres sa creation dans `setup`.
pub(crate) struct TrayStatusItem(pub(crate) MenuItem<tauri::Wry>);

#[tauri::command]
pub fn update_tray_status(app: tauri::AppHandle, text: String) -> Result<(), String> {
    lock::set_tray_status(&app, text)
}

/// Icone de la zone de notification et son menu. L'item de statut, non cliquable, est mis a jour
/// en direct depuis le web via la commande `update_tray_status` (nombre de taches restantes, mails
/// non lus...).
pub(crate) fn build_tray(app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let status_item = MenuItem::with_id(app, "status", "Ma Journée", false, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    let show_item = MenuItem::with_id(app, "show", "Ouvrir Ma Journée", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quitter", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&status_item, &separator, &show_item, &quit_item])?;
    app.manage(TrayStatusItem(status_item.clone()));

    TrayIconBuilder::new()
        .icon(app.default_window_icon().cloned().ok_or("Icone par defaut introuvable pour le tray")?)
        .menu(&menu)
        .tooltip(if cfg!(debug_assertions) { "Ma Journée (DEV)" } else { "Ma Journée" })
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_and_focus_main_window(app),
            "quit" => {
                log::info!("Fermeture demandee via le menu de la zone de notification");
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            use tauri::tray::TrayIconEvent;
            if matches!(event, TrayIconEvent::Click { button: tauri::tray::MouseButton::Left, .. }) {
                show_and_focus_main_window(tray.app_handle());
            }
        })
        .build(app)?;
    log::info!("Icone tray creee");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── is_allowed_url_scheme() ─────────────────────────────────────────────

    #[test]
    fn allows_https_http_and_mailto() {
        assert!(is_allowed_url_scheme("https://majournee.com"));
        assert!(is_allowed_url_scheme("http://example.com"));
        assert!(is_allowed_url_scheme("mailto:foo@example.com"));
    }

    #[test]
    fn rejects_other_schemes_and_local_paths() {
        assert!(!is_allowed_url_scheme("file:///etc/passwd"));
        assert!(!is_allowed_url_scheme("javascript:alert(1)"));
        assert!(!is_allowed_url_scheme(r"\\host\evil.exe"));
        assert!(!is_allowed_url_scheme(""));
    }

    // ── navigation_action() ───────────────────────────────────────────────────

    fn action_for(url: &str) -> NavigationAction {
        navigation_action(&url.parse().unwrap(), "majournee.com")
    }

    #[test]
    fn stays_in_the_window_on_the_app_host() {
        assert!(matches!(action_for("https://majournee.com/taches?x=1"), NavigationAction::Stay));
    }

    #[test]
    fn stays_in_the_window_on_the_offline_page() {
        assert!(matches!(action_for(&offline::page_base()), NavigationAction::Stay));
    }

    #[test]
    fn opens_other_http_sites_and_mailto_externally() {
        assert!(matches!(action_for("https://example.com/"), NavigationAction::OpenExternally));
        assert!(matches!(action_for("http://example.com/"), NavigationAction::OpenExternally));
        assert!(matches!(action_for("mailto:a@example.com"), NavigationAction::OpenExternally));
        // Sous-domaine ou domaine voisin : ce n'est pas l'hote de l'app.
        assert!(matches!(action_for("https://evil-majournee.com/"), NavigationAction::OpenExternally));
    }

    #[test]
    fn blocks_other_schemes_instead_of_handing_them_to_the_os() {
        for url in ["file:///etc/passwd", "ftp://example.com/x", "data:text/html,hi", "javascript:alert(1)"] {
            assert!(matches!(action_for(url), NavigationAction::Block), "{url}");
        }
    }
}
