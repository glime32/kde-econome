# Lancé par essai-batterie.sh, sur des bus à part.
import os
import resource
import subprocess
import sys

import dbus
import dbus.service
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib

if not os.environ.get("ESSAI") or os.path.exists("/run/dbus/system_bus_socket") or os.stat("/dev/rfkill").st_rdev != os.stat("/dev/null").st_rdev:
    sys.exit("à lancer par essai-batterie.sh : ici, on voit encore le vrai Bluetooth")
DBusGMainLoop(set_as_default=True)
resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
systeme, session = dbus.SystemBus(), dbus.SessionBus()
fois, dossier = int(os.environ["FOIS"]), os.environ["ESSAI"]
PROPS = "org.freedesktop.DBus.Properties"
rates = 0


def verifie(quoi, bon, vu=""):
    global rates
    rates += not bon
    print("ok   " if bon else "RATÉ ", quoi, "" if bon else vu, flush=True)


def attendre(minutes):
    boucle = GLib.MainLoop()
    GLib.timeout_add(int(minutes * 60000 / fois), boucle.quit)
    boucle.run()


class Objet(dbus.service.Object):
    @dbus.service.signal(PROPS, signature="sa{sv}as")
    def PropertiesChanged(self, i, c, x):
        pass


class Racine(dbus.service.Object):
    allume, relie, demandes = True, False, 0

    @dbus.service.method("org.freedesktop.DBus.ObjectManager", out_signature="a{oa{sa{sv}}}")
    def GetManagedObjects(self):
        self.demandes += 1
        return {dbus.ObjectPath("/org/bluez/hci0"): {"org.bluez.Adapter1": {"Powered": self.allume}},
                dbus.ObjectPath("/org/bluez/hci0/dev_casque"): {"org.bluez.Device1": {"Connected": self.relie}}}


class Notifications(dbus.service.Object):
    @dbus.service.method("org.freedesktop.Notifications", in_signature="susssasa{sv}i", out_signature="u")
    def Notify(self, appli, remplace, icone, titre, texte, actions, options, duree):
        # econome ne prévient qu'après avoir coupé
        bluez.allume = False
        return 1


noms = [dbus.service.BusName("org.bluez", systeme), dbus.service.BusName("org.freedesktop.Notifications", session)]
bluez, casque = Racine(systeme, "/"), Objet(systeme, "/org/bluez/hci0/dev_casque")
notifs = Notifications(session, "/org/freedesktop/Notifications")


def casque_allume():
    """le casque se relie seul si le Bluetooth du PC est allumé"""
    bluez.relie = bluez.allume
    if bluez.relie:
        casque.PropertiesChanged("org.bluez.Device1", {"Connected": True}, [])
    return bluez.relie


def casque_eteint():
    bluez.relie = False
    casque.PropertiesChanged("org.bluez.Device1", {"Connected": False}, [])


def lancer(delai):
    bluez.allume, bluez.relie, bluez.demandes = True, False, 0
    env = {**os.environ, "LD_PRELOAD": f"{dossier}/temps.so"}
    env.pop("ECONOME_BT_DELAI", None)
    if delai:
        env["ECONOME_BT_DELAI"] = delai
    return subprocess.Popen([sys.argv[1]], env=env, stderr=subprocess.PIPE, text=True)


def finir(p):
    p.terminate()
    return p.communicate()[1].strip()


delai = sys.argv[2]
if delai != "aucun":
    p = lancer(delai)
    attendre(60)
    verifie(f"délai {delai} : 60 min sur batterie, Bluetooth libre, econome tourne", p.poll() is None, p.returncode)
    verifie("  il a bien regardé le Bluetooth, et l'a laissé allumé", bluez.demandes > 0 and bluez.allume, (bluez.demandes, bluez.allume))
    verifie("  le casque s'allume : il se relie", casque_allume())
    attendre(5)
    casque_eteint()
    attendre(30)
    verifie("  casque éteint 30 min puis rallumé : il se relie encore", casque_allume())
    attendre(1)
    verifie("  econome tourne encore", p.poll() is None, p.returncode)
    print("      journal :", finir(p) or "rien", flush=True)
else:
    p = lancer(None)
    attendre(8)
    verifie("sans réglage : encore allumé à 8 min", bluez.allume)
    attendre(5)
    verifie("sans réglage : coupé après 10 min, comme avant", not bluez.allume)
    verifie("  et le casque ne peut plus se relier (l'essai sait voir la panne)", not casque_allume())
    finir(p)
sys.exit(rates > 0)
