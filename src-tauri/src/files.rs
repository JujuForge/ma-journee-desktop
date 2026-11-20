//! Fichiers telecharges par l'app web (export du compte, sauvegardes, preferences, capture) :
//! boite de dialogue « Enregistrer sous » native, au lieu du telechargement WebKit qui enregistre
//! sans demander ni prevenir. Le contenu arrive en binaire brut, le nom dans l'en-tete X-Filename
//! (encodeURIComponent cote web).

use tauri::Manager;
use tauri::ipc::{InvokeBody, Request};
use tauri_plugin_dialog::DialogExt;

const MAX_FILE_BYTES: usize = 64 * 1024 * 1024;
const MAX_NAME_CHARS: usize = 120;
const DEFAULT_NAME: &str = "majournee";

/// Chemin choisi par l'utilisateur, ou `None` s'il a annule.
#[tauri::command]
pub async fn save_file(app: tauri::AppHandle, request: Request<'_>) -> Result<Option<String>, String> {
    let InvokeBody::Raw(bytes) = request.body() else {
        return Err("contenu binaire attendu".into());
    };
    if bytes.len() > MAX_FILE_BYTES {
        return Err("fichier trop volumineux".into());
    }
    let name = request
        .headers()
        .get("x-filename")
        .and_then(|v| v.to_str().ok())
        .map(|v| safe_file_name(&percent_decode(v)))
        .unwrap_or_else(|| DEFAULT_NAME.to_string());

    let mut dialog = app.dialog().file().set_file_name(&name);
    if let Some(ext) = extension(&name) {
        dialog = dialog.add_filter(ext.to_uppercase(), &[ext]);
    }
    if let Ok(dir) = app.path().download_dir() {
        dialog = dialog.set_directory(dir);
    }
    // Commande asynchrone : hors du fil principal, la boite bloquante ne fige pas la fenetre
    let Some(choice) = dialog.blocking_save_file() else {
        return Ok(None);
    };
    let path = choice.into_path().map_err(|e| e.to_string())?;
    std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
    // Pas de chemin dans le journal (nom d'utilisateur, dossiers personnels)
    log::info!("Fichier enregistre ({} octets)", bytes.len());
    Ok(Some(path.to_string_lossy().into_owned()))
}

/// Inverse d'encodeURIComponent ; une sequence invalide est gardee telle quelle.
fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Some(Ok(b)) = raw
                .get(i + 1..i + 3)
                .filter(|h| h.bytes().all(|c| c.is_ascii_hexdigit()))
                .map(|h| u8::from_str_radix(h, 16))
            {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Nom propose dans la boite : dernier element seulement (aucun chemin impose par la page),
/// sans caracteres de controle, borne en longueur.
fn safe_file_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base.chars().filter(|c| !c.is_control()).take(MAX_NAME_CHARS).collect();
    let trimmed = cleaned.trim().trim_start_matches('.');
    if trimmed.is_empty() { DEFAULT_NAME.to_string() } else { trimmed.to_string() }
}

fn extension(name: &str) -> Option<&str> {
    let (stem, ext) = name.rsplit_once('.')?;
    (!stem.is_empty() && !ext.is_empty() && ext.len() <= 8 && ext.chars().all(|c| c.is_ascii_alphanumeric()))
        .then_some(ext)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── percent_decode() ─────────────────────────────────────────────────────

    #[test]
    fn decodes_encode_uri_component() {
        assert_eq!(percent_decode("export%20d%C3%A9c.json"), "export déc.json");
    }

    #[test]
    fn keeps_invalid_or_truncated_sequences() {
        assert_eq!(percent_decode("a%zzb%+5c%4"), "a%zzb%+5c%4");
    }

    // ── safe_file_name() ─────────────────────────────────────────────────────

    #[test]
    fn keeps_only_the_last_path_component() {
        assert_eq!(safe_file_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_file_name("C:\\Users\\x\\export.json"), "export.json");
    }

    #[test]
    fn strips_control_characters_and_leading_dots() {
        assert_eq!(safe_file_name("..\u{0}cache.json"), "cache.json");
    }

    #[test]
    fn empty_name_falls_back_to_default() {
        assert_eq!(safe_file_name(""), DEFAULT_NAME);
        assert_eq!(safe_file_name("dossier/"), DEFAULT_NAME);
    }

    #[test]
    fn name_is_bounded() {
        assert_eq!(safe_file_name(&"a".repeat(500)).chars().count(), MAX_NAME_CHARS);
    }

    // ── extension() ──────────────────────────────────────────────────────────

    #[test]
    fn extension_of_usual_names() {
        assert_eq!(extension("majournee-cloud-export-2026-11-20.json"), Some("json"));
        assert_eq!(extension("majournee-capture.png"), Some("png"));
        assert_eq!(extension("sans-extension"), None);
        assert_eq!(extension(".json"), None);
    }
}
