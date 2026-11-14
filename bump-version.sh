#!/usr/bin/env bash
# Passe l'app bureau a une nouvelle version dans tous les fichiers qui la portent :
#   src-tauri/tauri.conf.json, src-tauri/Cargo.toml, src-tauri/Cargo.lock,
#   package.json, package-lock.json
#
# Usage : ./bump-version.sh X.Y.Z     (sans argument : affiche la version actuelle)
#
# Ne compile rien, ne commite rien. Les fichiers ne sont remplaces qu'une fois toutes les
# verifications passees : en cas d'erreur, aucun n'est modifie.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
TAURI_CONF="$SCRIPT_DIR/src-tauri/tauri.conf.json"
CARGO_TOML="$SCRIPT_DIR/src-tauri/Cargo.toml"
CARGO_LOCK="$SCRIPT_DIR/src-tauri/Cargo.lock"
PKG_JSON="$SCRIPT_DIR/package.json"
PKG_LOCK="$SCRIPT_DIR/package-lock.json"
CRATE="ma-journee-desktop"

die() {
    echo "ERREUR : $*" >&2
    exit 1
}

command -v jq > /dev/null || die "jq est requis (sudo apt install jq)"
for f in "$TAURI_CONF" "$CARGO_TOML" "$CARGO_LOCK" "$PKG_JSON" "$PKG_LOCK"; do
    [ -f "$f" ] || die "fichier introuvable : $f"
done

cargo_toml_version() { grep -m1 '^version = "' "$1" | sed -E 's/^version = "(.*)"$/\1/'; }
cargo_lock_version() { grep -A1 "^name = \"$CRATE\"\$" "$1" | sed -nE 's/^version = "(.*)"$/\1/p'; }

# Version de chaque fichier, dans l'ordre : tauri.conf.json (reference), Cargo.toml, Cargo.lock,
# package.json, package-lock.json (racine), package-lock.json (paquet racine).
read_versions() {
    jq -r .version "$1"
    cargo_toml_version "$2"
    cargo_lock_version "$3"
    jq -r .version "$4"
    jq -r .version "$5"
    jq -r '.packages[""].version' "$5"
}

mapfile -t BEFORE < <(read_versions "$TAURI_CONF" "$CARGO_TOML" "$CARGO_LOCK" "$PKG_JSON" "$PKG_LOCK")
CURRENT="${BEFORE[0]}"

if [ $# -eq 0 ]; then
    echo "Version actuelle : $CURRENT"
    echo "Usage : $(basename "$0") X.Y.Z"
    exit 0
fi
[ $# -eq 1 ] || die "un seul argument attendu (X.Y.Z)"
NEW="$1"

[[ "$NEW" =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]] || die "'$NEW' n'est pas au format X.Y.Z"

# Les fichiers doivent etre alignes avant le changement : sinon l'etat de depart est douteux.
LABELS=("tauri.conf.json" "Cargo.toml" "Cargo.lock" "package.json" "package-lock.json" "package-lock.json (paquet racine)")
for i in "${!LABELS[@]}"; do
    [ "${BEFORE[$i]:-}" = "$CURRENT" ] \
        || die "versions desynchronisees : ${LABELS[$i]}=${BEFORE[$i]:-absente}, tauri.conf.json=$CURRENT. Alignez les fichiers a la main."
done

[ "$NEW" != "$CURRENT" ] || die "la version est deja $CURRENT"
HIGHEST="$(printf '%s\n%s\n' "$CURRENT" "$NEW" | sort -V | tail -n1)"
[ "$HIGHEST" = "$NEW" ] || die "$NEW est inferieure a la version actuelle ($CURRENT)"

# Remplacements faits sur des copies, puis verifies, avant de toucher aux vrais fichiers.
# sed cible uniquement la ligne de version du projet : le reste de chaque fichier (mise en forme,
# versions des dependances) reste intact, ce qu'une reecriture complete par jq ne garantirait pas.
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
OLD_RE="${CURRENT//./\\.}"

sed -E "s/^(  \"version\": \")$OLD_RE(\",?)\$/\1$NEW\2/" "$TAURI_CONF" > "$TMP/tauri.conf.json"
sed -E "0,/^version = \"$OLD_RE\"\$/s//version = \"$NEW\"/" "$CARGO_TOML" > "$TMP/Cargo.toml"
sed -E "/^name = \"$CRATE\"\$/{n;s/^version = \"$OLD_RE\"\$/version = \"$NEW\"/}" "$CARGO_LOCK" > "$TMP/Cargo.lock"
sed -E "s/^(  \"version\": \")$OLD_RE(\",?)\$/\1$NEW\2/" "$PKG_JSON" > "$TMP/package.json"
sed -E -e "s/^(  \"version\": \")$OLD_RE(\",?)\$/\1$NEW\2/" \
    -e "/^    \"\": \{\$/,/^    \}/s/^(      \"version\": \")$OLD_RE(\",?)\$/\1$NEW\2/" "$PKG_LOCK" > "$TMP/package-lock.json"

mapfile -t AFTER < <(read_versions "$TMP/tauri.conf.json" "$TMP/Cargo.toml" "$TMP/Cargo.lock" "$TMP/package.json" "$TMP/package-lock.json")
for i in "${!LABELS[@]}"; do
    [ "${AFTER[$i]:-}" = "$NEW" ] || die "${LABELS[$i]} : version non remplacee (rien n'a ete modifie)"
done

# Une ligne changee par fichier, deux pour package-lock.json : tout autre ecart est une anomalie.
changed_lines() { diff "$1" "$2" | grep -c '^>' || true; }
check_changes() {
    local n
    n="$(changed_lines "$1" "$2")"
    [ "$n" = "$3" ] || die "$(basename "$1") : $n ligne(s) modifiee(s) au lieu de $3 (rien n'a ete modifie)"
}
check_changes "$TAURI_CONF" "$TMP/tauri.conf.json" 1
check_changes "$CARGO_TOML" "$TMP/Cargo.toml" 1
check_changes "$CARGO_LOCK" "$TMP/Cargo.lock" 1
check_changes "$PKG_JSON" "$TMP/package.json" 1
check_changes "$PKG_LOCK" "$TMP/package-lock.json" 2

# cat plutot que mv/cp : conserve les droits et le proprietaire des fichiers d'origine.
cat "$TMP/tauri.conf.json" > "$TAURI_CONF"
cat "$TMP/Cargo.toml" > "$CARGO_TOML"
cat "$TMP/Cargo.lock" > "$CARGO_LOCK"
cat "$TMP/package.json" > "$PKG_JSON"
cat "$TMP/package-lock.json" > "$PKG_LOCK"

echo "Version : $CURRENT -> $NEW"
echo "  src-tauri/tauri.conf.json"
echo "  src-tauri/Cargo.toml"
echo "  src-tauri/Cargo.lock"
echo "  package.json"
echo "  package-lock.json"
echo "Rien n'est commite. Suite : verifications (cargo test, clippy), puis ./release.sh"
