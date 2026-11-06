# VM Debian sous QEMU/TCG sur Termux — optimisation

Retour d'expérience : optimisation d'une VM Debian 13 (arm64) tournant sous
QEMU **TCG** sur un Redmi 12C (Termux, aarch64, 4 Go de RAM, 8 cœurs), avec
un unique service (`earnapp`) à faire tourner en continu.

Objectifs : **1 Go de RAM maximum**, **disque 5 Gio**, CPU le plus faible
possible, pas de surcharge permanente, et un redémarrage d'EarnApp toutes
les 8 h (05:00, 13:00, 21:00).

> **Note (2026-11-03)** : EarnApp a été déplacé dans un conteneur `rudocker`
> ([earnapp-rudocker.md](earnapp-rudocker.md)). La VM a été supprimée après
> liaison du nouveau nœud ; ce document reste l'historique de l'optimisation
> QEMU/TCG, mais il n'y a plus de VM ni de rollback.

---

## 1. Diagnostic : pourquoi la VM saturait le téléphone

| Symptôme | Cause | Correctif |
|---|---|---|
| Charge hôte 18-20 pour 8 cœurs | 6 threads vCPU TCG, dont 4 « hors ligne » qui **continuent de tourner** | `-smp 1` : un seul thread TCG |
| 2 Go de RAM pour la VM | `RAM_MB=2048` | `RAM_MB=1024` |
| 450 Mo de RSS pour QEMU | cache TB de 192 Mo **par vCPU** | `tb-size=64` (et 1 vCPU) |
| Boot qui n'aboutit pas | `/boot/efi` monté par UUID, **timeout 90 s dépassé** sous TCG → mode emergency | `nofail,x-systemd.device-timeout=5min` dans le fstab |
| zram 2 Go dans une VM de 1 Go | `ZRAM_SIZE_MB=2048` | 384 Mo (limite 256) |
| `swappiness=100` | `/etc/sysctl.d/99-tcg.conf` (fichier existant) | 10, appliqué en dernier via `/usr/local/lib/sysctl.d` |
| 251 Mo de caches APT + docs | installation cloud | `apt clean`, `/usr/lib/apt/lists`, `/usr/share/doc` vidés |
| EarnApp prioritaire | pas de nice/quotas | `Nice=19`, `CPUQuota=50%`, `MemoryMax=300M`, `IOWeight=1` |

## 2. Côté hôte (Termux)

`~/vm/vm.conf` :

```bash
RAM_MB=1024                       # 1 Go max (demandé)
TB_SIZE=64                        # cache TCG par vCPU (Mo)
CPU_MODEL="max,pauth=off,sve=off" # SVE : coûteux à émuler
ACCEL="tcg,thread=multi,tb-size=64"
VCPUS=2                           # 2 vCPU : boot fluide (udev-trigger)
LITTLE_VCPUS=0                    # pas de vCPU « à la demande »
```

`~/vm/launcher.sh` :

- `-rtc base=utc,clock=host` : l'horloge de l'invité = celle du téléphone
  (indispensable pour des redémarrages à heure fixe) ;
- `nice -n 5 ionice -c2 -n7` devant QEMU : la VM passe derrière les
  applications du téléphone. **Ne pas descendre plus bas** : à `nice 10` le
  boot de l'invité était starvelé (timeout systemd) ;
- `-device virtio-balloon-pci` **sans** `free-page-reporting=on` : cette
  option fait planter le noyau invité à « Free page reporting enabled » ;
- format du disque déduit de l'extension (`.raw` / `.qcow2`).

> ⚠️ `-smp` : un vCPU hors ligne dans TCG ne dort pas — son thread continue
> de consommer du CPU hôte. D'où les 5 threads TCG à 30-60 % chacun.
>
> ⚠️ Le hotplug CPU (cpuscale) est **interdit** sous TCG : cpuscale déconnecte
> CPU1, le noyau le remonte, cpuscale recommence… chaque cycle coûte une
> minute de CPU et le boot n'aboutit jamais. `BASE_CPUS` doit être **égal**
> au nombre de vCPU : aucun hotplug, aucune boucle.

## 2 bis. Les deux pièges qui ruinaient le boot

### a) La boucle de hotplug CPU

```
[  962 s] psci: CPU1 killed          ← cpuscale déconnecte CPU1
[  979 s] CPU1: Booted secondary…     ← le noyau le remonte
[  979 s] cpuscale: 2/2 vCPU          ← cpuscale est content
[ 1098 s] psci: CPU1 killed          ← et ça recommence…
```

Symptôme perçu : « le boot est bloqué, il faut appuyer sur Entrer dans la
console ». En réalité la console n'attend rien : le guest brûlait son temps
en hotplug. Correctif : `BASE_CPUS=2` (= `-smp 2`), le service cpuscale
sort alors immédiatement (« rien à faire »).

### b) Le balloon `free-page-reporting`

Le noyau invité s'arrêtait sur « Free page reporting enabled » (le pilote
virtio-balloon avec `free-page-reporting=on` a un bug connu). Correctif :
retirer l'option côté hôte — l'invité n'a pas besoin du balloon.

### c) Le device `/boot/efi` (mode emergency)

Détallé en §5 : le device ESP apparaît après ~4 min sous TCG, au-delà du
timeout de 90 s de systemd → `local-fs.target` échoue → mode emergency, et
comme `root` est verrouillé (cloud-init `disable_root: true`) et que la
console série est un *fichier*, **aucun shell n'est accessible**.

## 3. Côté invité (Debian)

```bash
# zram adapté à 1 Go
ZRAM_ALGO=lz4 / ZRAM_SIZE_MB=384 / ZRAM_LIMIT_MB=256

# swap : le swap ne sert qu'en filet
vm.swappiness=10            # /usr/local/lib/sysctl.d/99-low-swappiness.conf
vm.vfs_cache_pressure=50

# journald borné (RAM)
SystemMaxUse=32M

# timers inutiles désactivés
systemctl disable --now dpkg-db-backup.timer fstrim.timer

# boot rapide : cloud-init (python3) et wait-online neutralisés
systemctl mask cloud-init.target cloud-init-local.service cloud-config.service \
                 cloud-final.service systemd-networkd-wait-online.service
# + SEED="" côté hôte : le seed n'est plus monté

# cpuscale : 1 vCPU de base, boucle à 5 s (pas de fork)
BASE_CPUS=1 / INTERVAL=5

# noyau (GRUB) : mitigations off + audit off
GRUB_CMDLINE_LINUX_DEFAULT="maxcpus=2 mitigations=off audit=0"
```

### EarnApp : limites et priorités

`/etc/systemd/system/earnapp.service.d/limits.conf` :

```ini
[Service]
CPUQuota=50%
MemoryMax=300M
MemorySwapMax=0
Nice=19
CPUWeight=1
IOWeight=1
IOSchedulingClass=idle
RestartSec=30
```

## 4. Redémarrage d'EarnApp toutes les 8 h

Timer systemd (pas de cron à installer). Trois passages par jour :
**05:00, 13:00 et 21:00** (l'ancre de 5 h demandée est conservée).

`/etc/systemd/system/earnapp-restart.timer`
```ini
[Unit]
Description=Redémarrage d'EarnApp toutes les 8 h (05:00, 13:00, 21:00)

[Timer]
OnCalendar=*-*-* 05,13,21:00:00
Persistent=false
AccuracySec=1min
Unit=earnapp-restart.service
```

`Persistent=false` : au démarrage de la VM, `earnapp.service` démarre déjà
(il est `enabled`). Un rattrapage `Persistent=true` provoquerait un
arrêt/démarrage inutile juste après chaque boot, pour un service qui vient
de démarrer. Le prochain créneau planifié suffit — et cela évite de payer
un cycle de plus sous TCG.

`/etc/systemd/system/earnapp-restart.service`
```ini
[Unit]
Description=Redémarrage d'EarnApp toutes les 8 h (arrêt + démarrage)
After=network-online.target
Wants=network-online.target

[Service]
Type=oneshot
ExecStart=/usr/local/sbin/earnapp-restart
```

`/usr/local/sbin/earnapp-restart` :
```sh
systemctl stop earnapp.service
sleep 2
systemctl start earnapp.service
```

> On passe par `systemctl` et non par `earnapp stop && earnapp start` : le
> service systemd est déjà le propriétaire du processus, un `earnapp start`
> parallèle créerait un **doublon** (2 workers, 2× CPU) et contournerait les
> quotas CPU/mémoire ainsi que le `nice 19`. Le résultat observable est
> identique : arrêt puis démarrage.

Vérification :
```bash
systemctl list-timers earnapp-restart.timer
systemd-analyze calendar --iterations=3 "*-*-* 05,13,21:00:00"
```

> **Changement d'horaire** : un `daemon-reload` peut déclencher un rattrapage
> unique si des créneaux de la nouvelle grille sont déjà passés dans la
> journée (c'est arrivé lors du passage de 05:00 à 05/13/21). Sans
> conséquence — un redémarrage de plus — mais il ne faut pas s'étonner de
> voir une exécution immédiate dans `list-timers`.

### 4 bis. Diagnostic des sorties code 1

EarnApp quitte parfois seul en **code 1** ; `Restart=always` +
`RestartSec=30` le relance. Les logs applicatifs (`/etc/earnapp/brd_sdk3.log`)
sont **binaires** et n'aident pas. Le service étant livré avec
`StandardError=null`, la sortie d'erreur était perdue ; un drop-in la
redirige vers le journal (plafonné à 32 Mio) :

`/etc/systemd/system/earnapp.service.d/10-diagnostics.conf`
```ini
[Service]
StandardError=journal
```

Le réglage s'applique au prochain démarrage du processus : inutile de
l'interrompre. Lecture : `journalctl -u earnapp.service -n 50`.

> Ne pas ajouter `StandardOutput=journal` sans raison : le binaire écrit déjà
> son propre log applicatif (~3 Mio/4 h) et dupliquer sa sortie standard dans
> le journal coûterait de l'I/O sous TCG. `stderr` suffit pour les erreurs et
> les paniques.

## 5. Le piège de fond : `/boot/efi` en mode emergency

L'ESP est une partition GPT (`vda15`) montée par son UUID dans le fstab :

```
PARTUUID=2a86046b-16e0-4803-8df5-cb2c24a6c8a0 /boot/efi vfat defaults,umask=077 0 2
```

Sous TCG, le device apparaît **après** le timeout de 90 s de systemd →
`local-fs.target` échoue → **mode emergency**, et comme `root` est verrouillé
(cloud-init `disable_root: true`) et que la console série est un *fichier*,
**aucun shell n'est accessible** : la VM est inutilisable.

Correctif (appliqué hors ligne, voir §6) :

```
... /boot/efi vfat defaults,umask=077,nofail,x-systemd.device-timeout=5min 0 2
```

`nofail` : le boot ne dépend plus de l'ESP (qui ne sert qu'aux mises à jour
du bootloader).

## 6. Réparer l'invité sans console (procédure hors ligne)

Quand la VM est bloquée en emergency et injoignable par SSH :

```bash
# 1. arrêt de QEMU
pkill -f qemu-system            # (attention au motif : ne pas s'auto-tuer)

# 2. sauvegarde de l'image
cp --sparse=always debian.qcow2 debian.qcow2.bak-$(date +%H%M%S)

# 3. image brute (sparse) pour/work/debian.raw
qemu-img convert -O raw -S 4k debian.qcow2 work/debian.raw

# 4. extraction de la partition racine (début de partition lu dans la GPT)
dd if=work/debian.raw of=work/vda1.img bs=512 skip=$FIRST count=$COUNT conv=sparse

# 5. édition du fstab, sans monter le système de fichiers
printf 'PARTUUID=... /boot/efi vfat defaults,umask=077,nofail,x-systemd.device-timeout=5min 0 2\n' > work/fstab.new
debugfs -w -R "rm /etc/fstab" work/vda1.img
debugfs -w -R "write work/fstab.new /etc/fstab" work/vda1.img
debugfs -R "cat /etc/fstab" work/vda1.img      # vérification

# 6. réinjection
dd if=work/vda1.img of=work/debian.raw bs=1M seek=$((FIRST/2048)) conv=notrunc,sparse

# 7. QEMU peut démarrer directement sur l'image brute (format=raw)
```

Outils requis : `e2fsprogs` (debugfs) — `pkg install e2fsprogs`.

## 7. Conflit de ports côté hôte

Le forward `8080:80` de la VM (panel Coolify) entre en conflit avec le panel
Mindustry (service rudocker) qui occupe le 8080 de l'hôte (proot ne
namespace pas le réseau).

Solution retenue : la VM est passée sur `8081:80` (`~/vm/vm.conf`,
`FORWARDS="8000:8000 6001:6001 6002:6002 8081:80 8443:443"`).

## 7 bis. Réduire le disque de 85 Gio à 5 Gio

Le disque est une image *raw* sparse. La partition EFI (`vda15`) est **au
début** (secteur 2048) et la racine (`vda1`) juste après (secteur 262144) :
seule la fin de `vda1` change, donc la table GPT peut être conservée à
l'octet près. C'est indispensable ici : `fstab` et `root=PARTUUID=…`
référencent les **PARTUUID**, qui doivent rester identiques.

Procédure hors ligne (VM arrêtée, image non montée, ~3 min) :

```bash
cd ~/vm/work
mv debian.raw debian-85g.raw                  # sauvegarde instantanée
dd if=debian-85g.raw of=root.img bs=1M skip=128 conv=sparse
e2fsck -f -y root.img
resize2fs root.img 4608M                     # fs 4,5 Gio
truncate -s 4608M root.img

truncate -s 5G debian.raw.new
dd if=debian-85g.raw of=debian.raw.new bs=1M count=5120 conv=sparse,notrunc
dd if=root.img of=debian.raw.new bs=4M seek=32 count=1152 conv=sparse,notrunc

python3 gpt_shrink.py debian.raw.new 10485760   # p1.last=total-40 + GPT secours
parted -s debian.raw.new unit s print           # contrôle indépendant
mv debian.raw.new debian.raw
```

Le script de patch GPT est fourni dans le dépôt :
[`scripts/vm-gpt-shrink.py`](../scripts/vm-gpt-shrink.py) (copié dans `~/vm`
sur le téléphone). Outils : `e2fsprogs` (`e2fsck`, `resize2fs`) et `parted`
(`pkg install parted`).

`gpt_shrink.py` ne touche qu'aux structures GPT : `p1.last_lba` ramené à
`total-40`, `last_usable_lba = total-34`, reconstruction du GPT de secours
(entrées + en-tête en fin d'image) et du MBR protecteur, CRC32 recalculés.
Les GUID du disque, de `p1` et de `p15` sont **conservés**.

| | Avant | Après |
|---|---|---|
| Disque (`vda`) | 85 Gio | **5 Gio** |
| Racine (`vda1`) | 84,9 Gio | 4,9 Gio (fs 4,8 Gio après growfs) |
| ESP (`vda15`) | 127 Mio | 127 Mio, au même endroit |
| PARTUUID | `d35a5af0…`, `2a86046b…` | **identiques** |
| Occupation réelle de l'image | 1,6 Gio | 1,7 Gio |
| Espace libre invité | 80 Gio | 3,8 Gio |

> L'image reste *sparse* : 5 Gio apparents, ~1,7 Gio réellement alloués.
> `x-systemd.growfs` (déjà dans le fstab) étend le fs à la partition au boot.
> Sauvegarde : `work/debian-85g.raw` (1,6 Gio) pour un retour arrière
> immédiat — renommer en `debian.raw` et démarrer. **Cette sauvegarde et
> toute la VM ont été supprimées le 2026-11-03** après migration d'EarnApp.

## 8. Mesures

| | Avant | Après |
|---|---|---|
| RAM VM | 2048 Mo | **1024 Mo** (961 Mo visibles) |
| RSS de QEMU (hôte) | 450 Mo | 667 Mo (1 Gio de RAM invité + cache TB) |
| Threads TCG actifs | 6 (dont 4 qui tournaient pour rien) | **2** (un par vCPU) |
| zram invité | 2048 Mo | 384 Mo |
| swappiness | 100 | 10 |
| Disque invité | 85 Gio (1,6 Gio réels) | **5 Gio** (4,8 Gio utiles, 812 Mo utilisés ; 1,7 Gio réels) |
| **CPU QEMU en régime établi** | 2 cœurs saturés (boucle de hotplug) | **63-73 % d'un cœur** (fenêtres de 60-90 s, mesurées depuis l'hôte) |
| CPU de l'earnapp dans l'invité | ~40 % d'un vCPU | ~40 % d'un vCPU (quota 50 %) |
| Boot complet | 9 à 15 min | **~90 s** (~3 min après un changement de disque : growfs + rescan udev) |

## 9. Pièges rencontrés (Termux + TCG)

- `pgrep -f "proot"` / `pkill -f "qemu-system"` **matchent le shell qui les
  lance** → auto-suicide de la session. Utiliser un motif absent de la
  commande, ou filtrer sur `argv[0]` via `/proc/*/cmdline`.
- `ps -A --sort=-pcpu` coûte **300 % de CPU** dans l'invité (chaque `sort`
  fork des dizaines de fois) : pour mesurer, lire `/proc/*/stat` directement
  — et noter qu'un script de mesure qui fork se pollue lui-même.
- `xxd` disparaît avec la toolchain (`binutils`) : utiliser `od -A d -v -t x1`.
  **`-v` est indispensable** : sans lui, `od` replie les lignes identiques
  (`*`) et les index d'octets sont fauxs.
- Le `dpkg` de Termux n'a pas `uninstall` : c'est `apt-get remove`.
- `apt-get -s` (simulation) est refusé avec d'autres options : raisonner avec
  `apt-cache rdepends --installed <paquet>` avant toute suppression.
- Un timeout SSH de 10-15 s est **insuffisant** sous TCG : l'invité peut
  mettre 40 s à répondre. Utiliser 60-90 s avant de conclure à un blocage.
- La console série du QEMU est un *fichier* : on peut y **écrire** pour
  injecter une touche, mais on ne lit pas ce que l'invité répond (seul QEMU
  lit le fichier). Utile pour débloquer, pas pour diagnostiquer.

## 10. Optimisations de boot (appliquées)

Les deux postes de la liste précédente ont été appliqués (via SSH, sans
redémarrage de QEMU) :

| Optimisation | Gain |
|---|---|
| `systemctl mask cloud-init.target cloud-init-local.service cloud-config.service cloud-final.service` | plus de python3 au boot (le plus gros poste) |
| `systemctl mask systemd-networkd-wait-online.service` | ~3 min de boot en moins |
| `SEED=""` côté hôte (le seed ISO n'est plus monté) | cloud-init n'a plus de datasource à chercher |

**Résultat : boot de 9-15 min → ~90 s** (21:21:05 reboot → 21:22:31
invité opérationnel, SSH disponible à 21:29 en tenant compte des ~40 s de
latence SSH sous TCG).

Reste possible, mais **déconseillé** : repasser sur 1 vCPU (`VCPUS=1` +
`BASE_CPUS=1`). Le boot serait encore plus long (udev-trigger) pour un gain
marginal : le vCPU inactif d'une VM TCG **dort** tant que le invité ne le
réveille pas — le problème n'était que le *hotplug*, pas le nombre de
vCPU. Avec 2 vCPU et aucun hotplug, un seul thread TCG travaille réellement.
