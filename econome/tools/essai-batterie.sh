#!/bin/sh
# econome sur une fausse batterie, avec un faux Bluetooth allumé et libre, le temps passant 120 fois plus vite.
# Tout est à part (bwrap, bus neuf, /dev/rfkill sur /dev/null) : le vrai Bluetooth, le vrai casque et le vrai econome ne voient rien.
#   essai-batterie.sh [BINAIRE [DÉLAI…]]    DÉLAI : jamais, 999999999, aucun (tous en même temps, 50 s)
FOIS=120
ici=$(dirname "$(readlink -f "$0")")
binaire=$(readlink -f "${1:-$ici/../../target/release/econome}")
[ $# -gt 1 ] && shift || set -- jamais 999999999 aucun
t=$(mktemp -d)
mkdir -p "$t/alim/AC" "$t/alim/BAT0"
echo Mains > "$t/alim/AC/type"
echo 0 > "$t/alim/AC/online"
echo Battery > "$t/alim/BAT0/type"
echo 60 > "$t/alim/BAT0/capacity"
echo 'Fast Standard [Long_Life]' > "$t/alim/BAT0/charge_types"
cc -shared -fPIC -O1 -DFOIS=$FOIS -o "$t/temps.so" "$ici/temps-accelere.c" || exit 1
for d; do
    {
        timeout 70 bwrap --dev-bind / / --tmpfs /run/dbus --dev-bind /dev/null /dev/rfkill \
            --ro-bind /sys /sys --ro-bind "$t/alim" /sys/class/power_supply --unshare-pid --proc /proc --die-with-parent \
            --setenv ESSAI "$t" --setenv FOIS $FOIS -- \
            dbus-run-session -- sh -c 'DBUS_SYSTEM_BUS_ADDRESS=$DBUS_SESSION_BUS_ADDRESS exec python3 -I "$@"' - \
            "$ici/essai-batterie.py" "$binaire" "$d" > "$t/$d.txt" 2>&1 \
            && : > "$t/$d.bon"
    } &
done
wait
r=0
for d; do
    cat "$t/$d.txt"
    [ -e "$t/$d.bon" ] || r=1
done
rm -r "$t"
exit $r
