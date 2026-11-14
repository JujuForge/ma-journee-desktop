//! Notifications : rappels personnalises programmes par l'utilisateur (modele, validation,
//! persistance, boucle de declenchement) et envoi des notifications systeme.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use tauri::Manager;

use crate::{
    lock,
    storage::{self, LoadResult},
    window::show_and_focus_main_window,
};

/// Notification programmee par l'utilisateur (titre, message, heure, jours de la
/// semaine, periode de validite optionnelle). Equivalent bureau de
/// `CustomNotification.kt` cote Android, pour une parite de fonctionnalite.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct CustomNotification {
    pub id: String,
    pub label: String,
    pub message: String,
    pub time: String,   // "HH:MM"
    pub days: Vec<u32>, // 1=lundi..7=dimanche (convention ISO, identique a Android)
    pub enabled: bool,
    pub start_date: Option<String>, // "YYYY-MM-DD"
    pub end_date: Option<String>,   // "YYYY-MM-DD"
}

/// Format persiste avant l'introduction des notifications personnalisees,
/// conserve uniquement pour la migration automatique (voir `load_notifications`).
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
struct LegacyWeeklyNotifConfig {
    enabled: bool,
    day_of_week: u32, // 0=dimanche..6=samedi (convention JS)
    hour: u32,
    minute: u32,
}

pub type SharedNotifications = Arc<Mutex<Vec<CustomNotification>>>;

#[tauri::command]
pub fn get_custom_notifications(state: tauri::State<'_, SharedNotifications>) -> Vec<CustomNotification> {
    state.lock().unwrap().clone()
}

/// Valide puis sauvegarde la liste envoyee par le frontend. Rien n'est modifie (ni memoire, ni
/// disque) si la liste est invalide ou si l'ecriture echoue : l'erreur remonte au frontend.
#[tauri::command]
pub fn set_custom_notifications(
    state: tauri::State<'_, SharedNotifications>,
    app: tauri::AppHandle,
    notifications: Vec<CustomNotification>,
) -> Result<(), String> {
    validate_notifications(&notifications).inspect_err(|e| {
        log::warn!("Notifications personnalisees refusees : {}", e);
    })?;
    let dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    // Verrou pris avant l'ecriture : deux appels rapproches ecriraient sinon le meme `.tmp` en
    // parallele, et le disque pourrait finir different de la memoire.
    let mut current = state.lock().unwrap();
    save_notifications_in(&dir, &notifications).inspect_err(|e| {
        log::error!("Echec sauvegarde des notifications personnalisees : {}", e);
    })?;
    // Compte uniquement : titre/message sont du contenu utilisateur, jamais journalises.
    log::info!("Notifications personnalisees sauvegardees ({} entree(s))", notifications.len());
    *current = notifications;
    Ok(())
}

const NOTIFICATIONS_FILE: &str = "custom_notifications.json";

const LEGACY_NOTIFICATIONS_FILE: &str = "weekly_notif.json";

fn save_notifications_in(dir: &Path, notifications: &[CustomNotification]) -> Result<(), String> {
    storage::save_json(&dir.join(NOTIFICATIONS_FILE), notifications)
}

/// Convertit un jour de la convention JS (0=dimanche..6=samedi, utilisee par l'ancien
/// reglage "Bilan de la semaine") vers la convention ISO (1=lundi..7=dimanche, utilisee
/// par `CustomNotification` et par Android).
fn migrate_legacy_day(js_day: u32) -> u32 {
    if js_day == 0 { 7 } else { js_day }
}

pub(crate) fn load_notifications(app: &tauri::AppHandle) -> Vec<CustomNotification> {
    match app.path().app_config_dir() {
        Ok(dir) => load_notifications_from(&dir),
        Err(_) => Vec::new(),
    }
}

/// Charge les notifications personnalisees depuis `dir`. Si aucun fichier n'existe mais que
/// l'ancien reglage "Bilan de la semaine" (mono-creneau) est present, le convertit
/// en une entree unique de la nouvelle liste puis la persiste, afin de ne perdre
/// aucune configuration existante de l'utilisateur lors de la mise a jour.
/// Un fichier existant mais illisible n'est pas migre : l'ancien reglage pourrait ressusciter
/// une notification que l'utilisateur avait supprimee depuis. Le fichier illisible est conserve
/// en `.corrupt` (voir `storage::load_json`).
fn load_notifications_from(dir: &Path) -> Vec<CustomNotification> {
    match storage::load_json::<Vec<CustomNotification>>(&dir.join(NOTIFICATIONS_FILE)) {
        LoadResult::Loaded(loaded) => return loaded,
        LoadResult::Corrupt => return Vec::new(),
        LoadResult::Missing => {}
    }

    let LoadResult::Loaded(cfg) = storage::load_json::<LegacyWeeklyNotifConfig>(&dir.join(LEGACY_NOTIFICATIONS_FILE))
    else {
        return Vec::new();
    };

    let iso_day = migrate_legacy_day(cfg.day_of_week);
    let migrated = vec![CustomNotification {
        id: "migrated-weekly-notif".to_string(),
        label: "Bilan de la semaine".to_string(),
        message: "C'est le moment de faire votre bilan hebdomadaire dans Ma Journée.".to_string(),
        time: format!("{:02}:{:02}", cfg.hour, cfg.minute),
        days: vec![iso_day],
        enabled: cfg.enabled,
        start_date: None,
        end_date: None,
    }];
    if let Err(e) = save_notifications_in(dir, &migrated) {
        log::warn!("Echec sauvegarde de la notification migree : {}", e);
    }
    migrated
}

/// Determine si `notif` doit se declencher a l'instant precis decrit par
/// `today`/`day`/`hour`/`minute`. Logique pure (aucun acces horloge/IO) pour rester
/// testable independamment du thread de la boucle de notification.
fn should_fire_now(notif: &CustomNotification, today: &str, day: u32, hour: u32, minute: u32) -> bool {
    if !notif.enabled || !notif.days.contains(&day) {
        return false;
    }
    if let Some(start) = &notif.start_date
        && today < start.as_str()
    {
        return false;
    }
    if let Some(end) = &notif.end_date
        && today > end.as_str()
    {
        return false;
    }
    notif.time == format!("{:02}:{:02}", hour, minute)
}

const MAX_LABEL_CHARS: usize = 200;

const MAX_MESSAGE_CHARS: usize = 2000;

/// `HH:MM` strict (deux chiffres partout) : `should_fire_now` compare des chaines, donc "8:00"
/// ne correspondrait jamais a "08:00".
fn is_valid_time(s: &str) -> bool {
    let Some((h, m)) = s.split_once(':') else { return false };
    let two_digits = |p: &str| p.len() == 2 && p.bytes().all(|b| b.is_ascii_digit());
    two_digits(h) && two_digits(m) && h.parse::<u32>().is_ok_and(|h| h < 24) && m.parse::<u32>().is_ok_and(|m| m < 60)
}

/// `YYYY-MM-DD` strict, date calendaire reelle (jours du mois et annees bissextiles). Le format
/// fixe est ce qui rend valide la comparaison lexicographique de `should_fire_now`.
fn is_valid_date(s: &str) -> bool {
    let mut parts = s.split('-');
    let (Some(y), Some(m), Some(d), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let digits = |p: &str, n: usize| p.len() == n && p.bytes().all(|b| b.is_ascii_digit());
    if !(digits(y, 4) && digits(m, 2) && digits(d, 2)) {
        return false;
    }
    let (Ok(y), Ok(m), Ok(d)) = (y.parse::<i32>(), m.parse::<u8>(), d.parse::<u8>()) else {
        return false;
    };
    time::Month::try_from(m).ok().and_then(|month| time::Date::from_calendar_date(y, month, d).ok()).is_some()
}

/// Verifie la liste recue du frontend (distant) avant de la persister. Le message d'erreur
/// designe l'entree (rang a partir de 1) et le champ, sans jamais recopier le contenu utilisateur.
fn validate_notifications(list: &[CustomNotification]) -> Result<(), String> {
    let mut ids = HashSet::new();
    for (i, n) in list.iter().enumerate() {
        let err = |field: &str, problem: &str| Err(format!("notification {} : {} {}", i + 1, field, problem));

        if n.id.is_empty() {
            return err("id", "vide");
        }
        if !ids.insert(n.id.as_str()) {
            return err("id", "en double");
        }
        if n.label.chars().count() > MAX_LABEL_CHARS {
            return err("label", "trop long");
        }
        if n.message.chars().count() > MAX_MESSAGE_CHARS {
            return err("message", "trop long");
        }
        if !is_valid_time(&n.time) {
            return err("time", "doit etre au format HH:MM");
        }
        let mut seen_days = [false; 8];
        for &day in &n.days {
            if !(1..=7).contains(&day) {
                return err("days", "doit contenir des jours de 1 (lundi) a 7 (dimanche)");
            }
            if std::mem::replace(&mut seen_days[day as usize], true) {
                return err("days", "contient un jour en double");
            }
        }
        for (field, date) in [("start_date", &n.start_date), ("end_date", &n.end_date)] {
            if date.as_deref().is_some_and(|d| !is_valid_date(d)) {
                return err(field, "doit etre une date au format YYYY-MM-DD");
            }
        }
        if let (Some(start), Some(end)) = (&n.start_date, &n.end_date)
            && start > end
        {
            return err("start_date", "posterieure a end_date");
        }
    }
    Ok(())
}

/// Au-dela, une notification manquee (mise en veille...) n'est plus rattrapee : un rappel
/// arrivant avec des heures de retard serait hors contexte.
const CATCH_UP_WINDOW: time::Duration = time::Duration::minutes(60);

fn truncate_to_minute(dt: time::PrimitiveDateTime) -> time::PrimitiveDateTime {
    dt.replace_second(0).and_then(|d| d.replace_nanosecond(0)).unwrap_or(dt)
}

/// Minutes locales a evaluer depuis le passage precedent `prev` (exclu) jusqu'a `now` (inclus).
/// `thread::sleep` etant fige pendant la mise en veille, l'ecart constate au reveil couvre les
/// minutes manquees, limitees a `CATCH_UP_WINDOW`. Premier passage ou horloge reculee : `now` seul.
fn minutes_to_check(
    prev: Option<time::PrimitiveDateTime>,
    now: time::PrimitiveDateTime,
) -> Vec<time::PrimitiveDateTime> {
    let now = truncate_to_minute(now);
    let Some(prev) = prev.map(truncate_to_minute) else { return vec![now] };
    if prev > now {
        return vec![now];
    }
    let mut minute = (prev + time::Duration::MINUTE).max(now - CATCH_UP_WINDOW + time::Duration::MINUTE);
    let mut minutes = Vec::new();
    while minute <= now {
        minutes.push(minute);
        minute += time::Duration::MINUTE;
    }
    minutes
}

/// Notifications a envoyer pour `minutes`. `last_fired` retient, par id, la derniere minute
/// (date comprise) de declenchement : une heure rejouee au passage a l'heure d'hiver ne
/// redeclenche pas, mais le meme creneau la semaine suivante si.
fn due_notifications<'a>(
    list: &'a [CustomNotification],
    minutes: &[time::PrimitiveDateTime],
    last_fired: &mut HashMap<String, time::PrimitiveDateTime>,
) -> Vec<&'a CustomNotification> {
    let mut due = Vec::new();
    for &minute in minutes {
        let today = format!("{:04}-{:02}-{:02}", minute.year(), u8::from(minute.month()), minute.day());
        let day = minute.weekday().number_from_monday() as u32;
        for notif in list {
            if should_fire_now(notif, &today, day, minute.hour() as u32, minute.minute() as u32)
                && last_fired.get(&notif.id) != Some(&minute)
            {
                last_fired.insert(notif.id.clone(), minute);
                due.push(notif);
            }
        }
    }
    // Purge les entrees dont l'id n'existe plus (notification supprimee entre-temps).
    last_fired.retain(|id, _| list.iter().any(|n| &n.id == id));
    due
}

pub(crate) fn start_notification_loop(notifications: SharedNotifications, app: tauri::AppHandle) {
    thread::spawn(move || {
        let mut last_fired = HashMap::new();
        let mut prev = None;
        loop {
            thread::sleep(Duration::from_secs(30));
            let list = notifications.lock().unwrap().clone();
            let now = time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
            let now = time::PrimitiveDateTime::new(now.date(), now.time());
            for notif in due_notifications(&list, &minutes_to_check(prev, now), &mut last_fired) {
                send_notification(&app, &notif.label, &notif.message);
            }
            prev = Some(now);
        }
    });
}

/// Envoie une notification systeme. Contrairement a `tauri_plugin_notification`, qui
/// n'expose aucun moyen de savoir si l'utilisateur clique dessus, on passe ici par
/// `notify_rust` directement (le plugin n'est donc pas embarque) afin de pouvoir
/// reafficher et mettre au premier plan la fenetre principale au clic, quelle que soit
/// la notification (mise a jour, mail UCA, changement de planning...).
pub(crate) fn send_notification(app: &tauri::AppHandle, title: &str, body: &str) {
    /// Threads en attente d'un clic sur une notification (un par notification affichee). Mesure
    /// ecrite dans le journal, pour verifier qu'ils ne s'accumulent pas sur une longue session.
    static NOTIFICATION_WAITERS: AtomicUsize = AtomicUsize::new(0);

    let (title, body) = lock::mask_notification(app, title, body);
    let mut notification = notify_rust::Notification::new();
    notification.summary(title);
    notification.body(body);
    notification.auto_icon();
    // Convention freedesktop : declarer explicitement l'action "default" pour que le
    // clic sur le corps soit remonte meme par les daemons qui ne l'invoquent que si
    // elle a ete annoncee (ex. KDE Plasma). Ignore sur Windows (pas de bouton d'action
    // possible via ce backend), mais un simple clic y declenche quand meme l'evenement.
    notification.action("default", "default");

    #[cfg(windows)]
    {
        // Reprend la logique de tauri-plugin-notification (desktop.rs) : ne fixer
        // l'AppUserModelID que pour le binaire installe, pas en dev (sinon l'icone
        // resolue est celle du terminal/cargo plutot que celle de l'app).
        if let Ok(exe) = tauri::utils::platform::current_exe()
            && let Some(exe_dir) = exe.parent()
        {
            let dir = exe_dir.display().to_string();
            let sep = std::path::MAIN_SEPARATOR;
            let is_dev_target_dir =
                dir.ends_with(&format!("{sep}target{sep}debug")) || dir.ends_with(&format!("{sep}target{sep}release"));
            if !is_dev_target_dir {
                notification.app_id(&app.config().identifier);
            }
        }
    }

    match notification.show() {
        Ok(handle) => {
            let waiting = NOTIFICATION_WAITERS.fetch_add(1, Ordering::Relaxed) + 1;
            log::info!("Notification envoyee ({} attente(s) de clic en cours)", waiting);
            let app = app.clone();
            thread::spawn(move || {
                handle.wait_for_action(|action| {
                    if action != "__closed" {
                        show_and_focus_main_window(&app);
                    }
                });
                NOTIFICATION_WAITERS.fetch_sub(1, Ordering::Relaxed);
            });
        }
        // Titre non journalise : c'est du contenu utilisateur (notifications personnalisees).
        Err(e) => log::error!("Echec envoi notification : {}", e),
    }
}

const MAX_NOTIFY_TITLE_CHARS: usize = 200;

const MAX_NOTIFY_BODY_CHARS: usize = 500;

/// Coupe `text` a `max` caracteres, points de suspension compris. Le titre et le texte de `notify`
/// viennent de la page distante et reprennent du contenu externe (objet d'un mail, titre d'un
/// cours iCal) : sans borne, un texte demesure partirait tel quel au systeme.
fn truncate_chars(text: &str, max: usize) -> Cow<'_, str> {
    if text.chars().count() <= max {
        return Cow::Borrowed(text);
    }
    let kept: String = text.chars().take(max.saturating_sub(1)).collect();
    Cow::Owned(format!("{}…", kept.trim_end()))
}

#[tauri::command]
pub fn notify(app: tauri::AppHandle, title: String, body: String) {
    let title = truncate_chars(&title, MAX_NOTIFY_TITLE_CHARS);
    let body = truncate_chars(&body, MAX_NOTIFY_BODY_CHARS);
    send_notification(&app, &title, &body);
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── migrate_legacy_day() ─────────────────────────────────────────────────

    #[test]
    fn migrates_js_sunday_to_iso_seven() {
        assert_eq!(migrate_legacy_day(0), 7);
    }

    #[test]
    fn leaves_other_days_unchanged() {
        assert_eq!(migrate_legacy_day(1), 1);
        assert_eq!(migrate_legacy_day(6), 6);
    }

    // ── should_fire_now() ─────────────────────────────────────────────────────

    fn base_notif() -> CustomNotification {
        CustomNotification {
            id: "test".to_string(),
            label: "Titre".to_string(),
            message: "Message".to_string(),
            time: "08:00".to_string(),
            days: vec![1, 2, 3, 4, 5],
            enabled: true,
            start_date: None,
            end_date: None,
        }
    }

    #[test]
    fn fires_when_enabled_day_and_time_match() {
        let n = base_notif();
        assert!(should_fire_now(&n, "2026-08-24", 1, 8, 0));
    }

    #[test]
    fn does_not_fire_when_disabled() {
        let mut n = base_notif();
        n.enabled = false;
        assert!(!should_fire_now(&n, "2026-08-24", 1, 8, 0));
    }

    #[test]
    fn does_not_fire_on_a_day_not_selected() {
        let n = base_notif(); // lundi..vendredi
        assert!(!should_fire_now(&n, "2026-08-22", 6, 8, 0)); // samedi
    }

    #[test]
    fn does_not_fire_when_time_does_not_match() {
        let n = base_notif();
        assert!(!should_fire_now(&n, "2026-08-24", 1, 9, 0));
    }

    #[test]
    fn does_not_fire_before_start_date() {
        let mut n = base_notif();
        n.start_date = Some("2026-09-01".to_string());
        assert!(!should_fire_now(&n, "2026-08-24", 1, 8, 0));
    }

    #[test]
    fn does_not_fire_after_end_date() {
        let mut n = base_notif();
        n.end_date = Some("2026-08-01".to_string());
        assert!(!should_fire_now(&n, "2026-08-24", 1, 8, 0));
    }

    #[test]
    fn fires_on_start_and_end_date_boundaries_inclusive() {
        let mut n = base_notif();
        n.start_date = Some("2026-08-24".to_string());
        n.end_date = Some("2026-08-24".to_string());
        assert!(should_fire_now(&n, "2026-08-24", 1, 8, 0));
    }

    // ── JSON persiste (contrat avec le frontend et les versions precedentes) ───

    #[test]
    fn notification_json_uses_snake_case_keys() {
        let mut n = base_notif();
        n.start_date = Some("2026-09-01".to_string());
        let json = serde_json::to_value(&n).unwrap();
        assert_eq!(json["start_date"], "2026-09-01");
        assert!(json["end_date"].is_null());
        assert_eq!(json["days"], serde_json::json!([1, 2, 3, 4, 5]));
    }

    #[test]
    fn notification_json_without_date_keys_loads_as_none() {
        let n: CustomNotification =
            serde_json::from_str(r#"{"id":"x","label":"L","message":"M","time":"08:00","days":[1],"enabled":true}"#)
                .unwrap();
        assert_eq!(n.start_date, None);
        assert_eq!(n.end_date, None);
    }

    // ── load_notifications_from() / save_notifications_in() ───────────────────

    #[test]
    fn notifications_survive_a_save_and_reload() {
        let tmp = storage::TempDir::new("notif-roundtrip");
        let mut n = base_notif();
        n.end_date = Some("2026-12-31".to_string());
        save_notifications_in(&tmp.0, std::slice::from_ref(&n)).unwrap();
        let loaded = load_notifications_from(&tmp.0);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, "test");
        assert_eq!(loaded[0].end_date.as_deref(), Some("2026-12-31"));
    }

    #[test]
    fn no_files_gives_an_empty_list() {
        let tmp = storage::TempDir::new("notif-empty");
        assert!(load_notifications_from(&tmp.0).is_empty());
    }

    #[test]
    fn legacy_weekly_setting_is_migrated_and_persisted() {
        let tmp = storage::TempDir::new("notif-legacy");
        std::fs::write(
            tmp.0.join(LEGACY_NOTIFICATIONS_FILE),
            r#"{"enabled":true,"day_of_week":0,"hour":7,"minute":5}"#,
        )
        .unwrap();
        let migrated = load_notifications_from(&tmp.0);
        assert_eq!(migrated.len(), 1);
        assert_eq!(migrated[0].days, vec![7]); // dimanche JS (0) -> ISO (7)
        assert_eq!(migrated[0].time, "07:05");
        assert!(migrated[0].enabled);
        // Persiste : un second chargement lit le nouveau fichier.
        assert!(tmp.0.join(NOTIFICATIONS_FILE).exists());
        assert_eq!(load_notifications_from(&tmp.0)[0].id, "migrated-weekly-notif");
    }

    #[test]
    fn corrupt_notifications_file_is_kept_and_not_replaced_by_the_legacy_setting() {
        let tmp = storage::TempDir::new("notif-corrupt");
        std::fs::write(tmp.0.join(NOTIFICATIONS_FILE), r#"[{"id":"a","la"#).unwrap();
        std::fs::write(
            tmp.0.join(LEGACY_NOTIFICATIONS_FILE),
            r#"{"enabled":true,"day_of_week":1,"hour":8,"minute":0}"#,
        )
        .unwrap();
        assert!(load_notifications_from(&tmp.0).is_empty());
        assert!(tmp.0.join("custom_notifications.json.corrupt").exists());
    }

    // ── validate_notifications() ──────────────────────────────────────────────

    fn invalid(mutate: impl FnOnce(&mut CustomNotification)) -> String {
        let mut n = base_notif();
        mutate(&mut n);
        validate_notifications(&[n]).unwrap_err()
    }

    #[test]
    fn accepts_a_valid_list_including_empty_days_and_dates() {
        let mut n = base_notif();
        n.days = vec![];
        n.start_date = Some("2024-02-29".to_string()); // annee bissextile
        n.end_date = Some("2024-02-29".to_string());
        let mut other = base_notif();
        other.id = "other".to_string();
        assert!(validate_notifications(&[n, other]).is_ok());
        assert!(validate_notifications(&[]).is_ok());
    }

    #[test]
    fn rejects_malformed_times() {
        for t in ["8:00", "24:00", "12:60", "08:5", "0800", "ab:cd", "", "08:00:00", "+8:00"] {
            let e = invalid(|n| n.time = t.to_string());
            assert!(e.contains("time"), "{t:?} aurait du etre refuse : {e}");
        }
    }

    #[test]
    fn accepts_boundary_times() {
        for t in ["00:00", "23:59"] {
            let mut n = base_notif();
            n.time = t.to_string();
            assert!(validate_notifications(&[n]).is_ok(), "{t}");
        }
    }

    #[test]
    fn rejects_days_out_of_range_or_duplicated() {
        assert!(invalid(|n| n.days = vec![0]).contains("days"));
        assert!(invalid(|n| n.days = vec![8]).contains("days"));
        assert!(invalid(|n| n.days = vec![1, 1]).contains("en double"));
    }

    #[test]
    fn rejects_malformed_or_impossible_dates() {
        for d in ["2026-13-01", "2026-1-1", "2026-02-30", "2025-02-29", "26-01-01", "2026/01/01", ""] {
            let e = invalid(|n| n.start_date = Some(d.to_string()));
            assert!(e.contains("start_date"), "{d:?} aurait du etre refuse : {e}");
            let e = invalid(|n| n.end_date = Some(d.to_string()));
            assert!(e.contains("end_date"), "{d:?} aurait du etre refuse : {e}");
        }
    }

    #[test]
    fn rejects_start_date_after_end_date() {
        let e = invalid(|n| {
            n.start_date = Some("2026-09-02".to_string());
            n.end_date = Some("2026-09-01".to_string());
        });
        assert!(e.contains("posterieure"));
    }

    #[test]
    fn rejects_empty_or_duplicated_ids() {
        assert!(invalid(|n| n.id = String::new()).contains("id"));
        let a = base_notif();
        let b = base_notif();
        assert!(validate_notifications(&[a, b]).unwrap_err().contains("en double"));
    }

    #[test]
    fn rejects_oversized_label_and_message() {
        assert!(invalid(|n| n.label = "a".repeat(MAX_LABEL_CHARS + 1)).contains("label"));
        assert!(invalid(|n| n.message = "a".repeat(MAX_MESSAGE_CHARS + 1)).contains("message"));
        let mut ok = base_notif();
        ok.label = "é".repeat(MAX_LABEL_CHARS); // compte en caracteres, pas en octets
        assert!(validate_notifications(&[ok]).is_ok());
    }

    #[test]
    fn error_names_the_entry_but_never_echoes_user_content() {
        let mut first = base_notif();
        first.id = "first".to_string();
        let mut second = base_notif();
        second.id = "second".to_string();
        second.label = "Secret perso".to_string();
        second.time = "99:99".to_string();
        let e = validate_notifications(&[first, second]).unwrap_err();
        assert!(e.contains("notification 2"));
        assert!(!e.contains("Secret") && !e.contains("99:99"));
    }

    // ── minutes_to_check() ────────────────────────────────────────────────────

    fn at(year: i32, month: u8, day: u8, hour: u8, minute: u8, second: u8) -> time::PrimitiveDateTime {
        time::Date::from_calendar_date(year, time::Month::try_from(month).unwrap(), day)
            .unwrap()
            .with_hms(hour, minute, second)
            .unwrap()
    }

    #[test]
    fn first_pass_checks_only_the_current_minute() {
        assert_eq!(minutes_to_check(None, at(2026, 8, 24, 8, 0, 42)), vec![at(2026, 8, 24, 8, 0, 0)]);
    }

    #[test]
    fn regular_30s_ticks_check_each_minute_once() {
        let a = at(2026, 8, 24, 8, 0, 10);
        let b = at(2026, 8, 24, 8, 0, 40);
        let c = at(2026, 8, 24, 8, 1, 10);
        assert!(minutes_to_check(Some(a), b).is_empty());
        assert_eq!(minutes_to_check(Some(b), c), vec![at(2026, 8, 24, 8, 1, 0)]);
    }

    #[test]
    fn wake_up_after_sleep_catches_up_missed_minutes() {
        let minutes = minutes_to_check(Some(at(2026, 8, 24, 7, 59, 50)), at(2026, 8, 24, 8, 40, 5));
        assert_eq!(minutes.len(), 41);
        assert_eq!(minutes[0], at(2026, 8, 24, 8, 0, 0));
        assert_eq!(*minutes.last().unwrap(), at(2026, 8, 24, 8, 40, 0));
    }

    #[test]
    fn catch_up_is_limited_to_the_window() {
        let minutes = minutes_to_check(Some(at(2026, 8, 24, 5, 0, 0)), at(2026, 8, 24, 8, 0, 0));
        assert_eq!(minutes.len(), 60);
        assert_eq!(minutes[0], at(2026, 8, 24, 7, 1, 0));
    }

    #[test]
    fn clock_going_back_checks_only_the_current_minute() {
        let minutes = minutes_to_check(Some(at(2026, 10, 25, 2, 59, 0)), at(2026, 10, 25, 2, 0, 20));
        assert_eq!(minutes, vec![at(2026, 10, 25, 2, 0, 0)]);
    }

    #[test]
    fn catch_up_crosses_midnight() {
        let minutes = minutes_to_check(Some(at(2026, 8, 23, 23, 58, 0)), at(2026, 8, 24, 0, 1, 0));
        assert_eq!(minutes, vec![at(2026, 8, 23, 23, 59, 0), at(2026, 8, 24, 0, 0, 0), at(2026, 8, 24, 0, 1, 0)]);
    }

    // ── due_notifications() ───────────────────────────────────────────────────

    #[test]
    fn single_day_notification_fires_again_the_following_week() {
        let mut n = base_notif();
        n.days = vec![1]; // lundi seulement
        let list = [n];
        let mut last_fired = HashMap::new();
        let monday = [at(2026, 8, 24, 8, 0, 0)];
        let next_monday = [at(2026, 8, 31, 8, 0, 0)];
        assert_eq!(due_notifications(&list, &monday, &mut last_fired).len(), 1);
        assert!(due_notifications(&list, &monday, &mut last_fired).is_empty());
        assert_eq!(due_notifications(&list, &next_monday, &mut last_fired).len(), 1);
    }

    #[test]
    fn missed_notification_is_sent_on_catch_up() {
        let list = [base_notif()]; // 08:00 en semaine
        let mut last_fired = HashMap::new();
        let minutes = minutes_to_check(Some(at(2026, 8, 24, 7, 30, 0)), at(2026, 8, 24, 8, 20, 0));
        assert_eq!(due_notifications(&list, &minutes, &mut last_fired).len(), 1);
    }

    #[test]
    fn deleted_notifications_are_purged_from_last_fired() {
        let mut last_fired = HashMap::from([("gone".to_string(), at(2026, 8, 24, 8, 0, 0))]);
        due_notifications(&[base_notif()], &[], &mut last_fired);
        assert!(last_fired.is_empty());
    }

    // ── truncate_chars() ──────────────────────────────────────────────────────

    #[test]
    fn short_text_is_left_untouched() {
        assert_eq!(truncate_chars("", 5), "");
        assert_eq!(truncate_chars("abcde", 5), "abcde");
        assert!(matches!(truncate_chars("abcde", 5), Cow::Borrowed(_)));
    }

    #[test]
    fn long_text_is_cut_to_the_limit_with_an_ellipsis() {
        assert_eq!(truncate_chars("abcdef", 5), "abcd…");
        // Compte en caracteres, pas en octets : aucune coupure au milieu d'un caractere accentue.
        assert_eq!(truncate_chars("éééééé", 5), "éééé…");
        assert_eq!(truncate_chars(&"a".repeat(10_000), MAX_NOTIFY_BODY_CHARS).chars().count(), MAX_NOTIFY_BODY_CHARS);
    }

    #[test]
    fn trailing_space_before_the_ellipsis_is_dropped() {
        assert_eq!(truncate_chars("abc def", 5), "abc…");
    }
}
