#!/bin/sh
# Installs Framebox for the current user (no root needed).
set -e
cd "$(dirname "$0")"
mkdir -p "$HOME/.local/bin" "$HOME/.local/share/applications" "$HOME/.local/share/icons/hicolor/256x256/apps"
install -m 755 framebox "$HOME/.local/bin/framebox"
install -m 644 framebox.png "$HOME/.local/share/icons/hicolor/256x256/apps/framebox.png"
sed "s|^Exec=.*|Exec=$HOME/.local/bin/framebox|" framebox.desktop > "$HOME/.local/share/applications/framebox.desktop"
command -v update-desktop-database >/dev/null && update-desktop-database "$HOME/.local/share/applications" || true
echo "Installed. Find \"Framebox\" in your app menu."
