#!/bin/sh
# Installs NuviraHub for the current user, in ~/.local (no sudo needed).
# Run it again to update; run it with --uninstall to remove it.
set -e

here=$(cd "$(dirname "$0")" && pwd)
data=${XDG_DATA_HOME:-$HOME/.local/share}
prefix=$data/nuvira
bin=$HOME/.local/bin
apps=$data/applications
icons=$data/icons/hicolor
app_id=io.github.nuvira-hub.nuvira

# Installed for the whole computer by an administrator (nuvira service deploy).
managed=/etc/nuvira/managed.json
# Root's part of unattended access runs root's own copy of the program; the
# packages have their own (/usr/bin/nuvira), which is not this script's to remove.
root_program=/usr/local/lib/nuvira/nuvira
root_unit=/etc/systemd/system/nuvira-signin.service
backend=/usr/lib/cups/backend/nuvira

root_part_installed() {
    [ -e "$root_program" ] || grep -qsF "$root_program" "$root_unit" ||
        { [ -e "$backend" ] && [ ! -e /usr/lib/nuvira/nuvira-cups ]; }
}

as_root() {
    if [ "$(id -u)" = 0 ]; then
        "$@"
    elif [ -t 0 ] && command -v sudo >/dev/null; then
        sudo "$@"
    elif command -v pkexec >/dev/null; then
        pkexec "$@"
    else
        return 127
    fi
}

if [ "$1" = "--uninstall" ]; then
    # Unattended access first, with the program's own commands: once the program
    # is gone it would go on running with nothing left to remove it.
    unit=$HOME/.config/systemd/user/nuvira-agent.service
    program=$(readlink -f "$prefix/nuvira" || true)
    own_access=
    if grep -qsF -e "\"$prefix/nuvira\"" -e "\"${program:-$prefix/nuvira}\"" "$unit"; then
        own_access=1
        if [ ! -e "$managed" ]; then
            "$prefix/nuvira" service uninstall || true
            if [ -e "$unit" ] || systemctl --user -q is-active nuvira-agent.service 2>/dev/null; then
                echo "Unattended access could not be removed: nothing else was removed." >&2
                echo "Remove it in NuviraHub's settings, signed in to the desktop, then run this again." >&2
                exit 1
            fi
        fi
    fi
    root_left=
    if [ ! -e "$managed" ] && root_part_installed; then
        # Root's own copy when there is one: root should not run a program of ours.
        remover=$root_program
        [ -x "$remover" ] || remover=$prefix/nuvira
        if [ -n "$own_access" ]; then
            echo "Unattended access also has a part of the system's (sign-in screen, printer):"
            echo "an administrator's password is needed to remove it."
            as_root "$remover" service system --remove || true
        fi
        if root_part_installed; then
            root_left=1
        fi
    fi
    # The only program that can still remove root's part stays.
    if [ -n "$root_left" ] && [ "$remover" = "$prefix/nuvira" ]; then
        echo "NuviraHub was NOT removed: the system's part of unattended access is still there." >&2
        echo "Run this as an administrator, then this script again:" >&2
        echo "  sudo \"$remover\" service system --remove" >&2
        exit 1
    fi
    rm -rf "$prefix"
    rm -f "$bin/nuvira" "$apps/$app_id.desktop" "$apps/nuvira-viewer.desktop"
    for size in 32 128 256; do
        rm -f "$icons/${size}x${size}/apps/$app_id.png" "$icons/${size}x${size}/apps/nuvira-viewer.png"
    done
    # An icon cache there (written by older versions of this script) would
    # still list the icons just removed.
    if [ -f "$icons/icon-theme.cache" ] && command -v gtk-update-icon-cache >/dev/null; then
        gtk-update-icon-cache -q -f -t "$icons" || true
    fi
    kept="Your ID and address book are still in ${XDG_CONFIG_HOME:-$HOME/.config}/nuvira, if you want to delete them too."
    if [ -n "$root_left" ]; then
        echo "Your copy of NuviraHub was removed, but NOT the system's part of unattended access:" >&2
        echo "this computer can still be reached at its sign-in screen. An administrator removes it with:" >&2
        echo "  sudo $root_program service system --remove" >&2
        echo "$kept"
        exit 1
    fi
    if [ -e "$managed" ]; then
        echo "Your copy of NuviraHub was removed. The one installed for the whole computer by an"
        echo "administrator stays, with its unattended access. An administrator removes it with:"
        [ -x "$root_program" ] || root_program=nuvira
        echo "  sudo $root_program service deploy --remove"
        echo "$kept"
        exit 0
    fi
    echo "NuviraHub removed. $kept"
    exit 0
fi

mkdir -p "$prefix" "$bin" "$apps"
install -m 755 "$here/nuvira" "$prefix/nuvira"
# The CUPS backend of the NuviraHub printer, installed with unattended access.
install -m 755 "$here/nuvira-cups" "$prefix/nuvira-cups"
ln -sf "$prefix/nuvira" "$bin/nuvira"

for size in 32 128 256; do
    mkdir -p "$icons/${size}x${size}/apps"
    install -m 644 "$here/icons/app-$size.png" "$icons/${size}x${size}/apps/$app_id.png"
    install -m 644 "$here/icons/viewer-$size.png" "$icons/${size}x${size}/apps/nuvira-viewer.png"
done

# Absolute paths: GNOME keeps stale icons of a name in its cache, and
# ~/.local/bin is not always in the PATH of the desktop session.
sed -e "s|^Exec=.*|Exec=$prefix/nuvira|" \
    -e "s|^Icon=.*|Icon=$icons/256x256/apps/$app_id.png|" \
    "$here/$app_id.desktop" > "$apps/$app_id.desktop"
sed -e "s|^Exec=.*|Exec=$prefix/nuvira|" \
    -e "s|^Icon=.*|Icon=$icons/256x256/apps/nuvira-viewer.png|" \
    "$here/nuvira-viewer.desktop" > "$apps/nuvira-viewer.desktop"

# No icon cache of our own in ~/.local: once written it must be rebuilt at every
# change, or GTK keeps looking for icons that are no longer there.
command -v update-desktop-database >/dev/null && update-desktop-database -q "$apps" || true

echo "NuviraHub installed: open it from the applications menu, or run: $prefix/nuvira"
