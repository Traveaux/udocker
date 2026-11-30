# EarnApp en conteneur rudocker (hors VM QEMU)

Depuis le 2026-11-03, EarnApp ne tourne plus dans la VM Debian : il est
exécuté dans un conteneur **proot** géré par `rudocker`, avec autostart et
redémarrage toutes les 4 h (cron `crond` de Termux, lancé par Termux:Boot
avec les services rudocker). La VM QEMU a été supprimée le même jour, après
confirmation que le nouveau nœud était bien lié au compte EarnApp.

## 1. Pourquoi c'est possible

L'installation officielle impose systemd, mais l'unité ne fait qu'une chose :

```ini
ExecStart=/usr/bin/earnapp run
```

Pas de socket activation, pas de `Type=notify`, pas de timer dans l'unité.
Le binaire :

- est un ELF aarch64 glibc (Debian 13), lié à `libstdc++`, `libm`,
  `libgcc_s` ;
- n'ouvre ni `/dev/net/tun` ni aucun autre périphérique : uniquement des
  sockets TCP sortantes (443/80) ;
- ne contient aucune référence à `systemctl` ;
- n'a pas besoin de `--privileged`, contrairement à l'image Docker
  communautaire qui embarque systemd.

Le client génère lui-même son UUID et se connecte ; l'enregistrement du
nœud se fait par `earnapp install` (§ 2.1). L'auto-upgrade
(`earnapp autoupgrade`) est un service séparé, désactivé dans la VM :
aucune mise à jour surprise.

## 2. Mise en place

Fichiers sur le téléphone :

```
~/earnapp/bin/earnapp      binaire aarch64 (47 Mo), issu de la VM
~/earnapp/bin/run.sh       boucle de supervision (voir § 3)
~/earnapp/etc/             bind-monté sur /etc/earnapp (uuid, logs, consent)
~/earnapp/etc.old/         ancien nœud non enregistré (sdk-node-9201…)
```

Image et paquets :

```bash
rudocker pull --platform linux/arm64 debian:trixie-slim
rudocker create --name earnapp --platform linux/arm64 --backend proot \
  registry-1.docker.io/library/debian:trixie-slim

P=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
E=(-u root -e "PATH=$P" -e TMPDIR=/tmp -e DEBIAN_FRONTEND=noninteractive)
rudocker run "${E[@]}" earnapp /usr/bin/apt-get \
  -o APT::Sandbox::User=root update
rudocker run "${E[@]}" earnapp /usr/bin/apt-get \
  -o APT::Sandbox::User=root install -y --no-install-recommends \
  libstdc++6 ca-certificates tzdata
```

Pièges rencontrés :

| Symptôme | Cause | Correctif |
|---|---|---|
| `proot error: 'apt-get' not found` | proot hérite du `PATH` de Termux | commande en chemin absolu (`/usr/bin/apt-get`) |
| `dpkg: requested operation requires superuser` | uid hôte, pas de fake-root | `-u root` (ajoute `-0` à proot) |
| `ca-certificates` postinst échoue | `TMPDIR` de Termux fuit dans le conteneur | `-e TMPDIR=/tmp` |
| apt refuse de tourner | sandbox `_apt` | `-o APT::Sandbox::User=root` |
| heures de restart en UTC | pas de zoneinfo | paquet `tzdata` + `TZ=Europe/Paris` |

### 2.1 Enregistrer le nœud (`install --auto`)

`earnapp run` seul génère un UUID mais **ne crée pas** `registered` ; le lien
`https://earnapp.com/dashboard/link/<uuid>` répond alors
« The device is not found ». L'étape qui enregistre le nœud est
`earnapp install`, exactement ce que fait `install.sh`.

Avec un répertoire de configuration neuf, pour ne pas écraser un nœud
existant :

```bash
mkdir -p ~/earnapp/install-etc
rudocker run -u root \
  -e PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
  -e TMPDIR=/tmp -e HOME=/root -e TZ=Europe/Paris \
  -v "$HOME/earnapp/bin:/opt/earnapp" \
  -v "$HOME/earnapp/install-etc:/etc/earnapp" \
  earnapp /opt/earnapp/earnapp install --auto
```

Sortie attendue :

```
✔ Moving /opt/earnapp/earnapp to /usr/bin
NOTICE: generated uuid: sdk-node-<32 hex>
✖ Command failed: systemctl daemon-reload   # normal : pas de systemd
✔ Registered
⚠ Open the following URL in the browser:
  https://earnapp.com/r/sdk-node-<32 hex>
```

Les erreurs `systemctl: not found` sont sans conséquence : l'installateur
écrit `registered`, `status`, `ver`, puis affiche le lien officiel `/r/`.
Il déplace aussi le binaire dans le rootfs (`/usr/bin/earnapp`) ; il faut le
remettre dans le bind host, puis basculer la configuration :

```bash
R=~/.rudocker/containers/<id>/ROOT
cp "$R/usr/bin/earnapp" ~/earnapp/bin/earnapp
chmod 755 ~/earnapp/bin/earnapp
mv ~/earnapp/etc ~/earnapp/etc.old       # ancien nœud, non enregistré
mv ~/earnapp/install-etc ~/earnapp/etc
rm -f "$R/usr/bin/earnapp"               # évite 47 Mo en double
```

Le service continue d'utiliser `/opt/earnapp/earnapp` (le bind host) ; le
binaire du rootfs n'est qu'un artefact de l'installateur.

## 3. Supervision sans systemd

`~/earnapp/bin/run.sh` (version simple, **sans sous-processus ni `wait`**) :

```sh
#!/bin/sh
# Supervision EarnApp simple : aucun process en arriere-plan, aucun
# redirection vers /dev/null (ENOSYS sous proot), pas de wait/pipe.
# Le cron rudocker redemarre le service toutes les 4 h ; ici on recupere
# les crashes de l'invite (libuv epoll sous proot) en 10 s.
APP=/opt/earnapp/earnapp
while :; do
  echo "[$(date -Is)] start earnapp"
  "$APP" run
  rc=$?
  echo "[$(date -Is)] arret rc=$rc, relance dans 10s"
  sleep 10
done
```

- le redémarrage planifié est désormais porté par **cron** (voir plus bas) ;
- un crash est relancé après 10 s, ce qui compense l'assertion libuv
  `uv__io_poll: Assertion 'no_epoll_wait == 0 || no_epoll_pwait == 0' failed`
  (errno `ENOSYS` sur `epoll_wait`/`epoll_pwait` sous proot) ;
- testé par `SIGTERM` sur l'invité : `arret rc=143`, puis `start earnapp`
  10 s plus tard, superviseur intact.

⚠️ **Ne pas réintroduire de sous-shell en arrière-plan** (`( sleep … ; kill … ) &`)
ni de redirection `2>/dev/null` dans ce script : sous proot ils échouent avec
`cannot create /dev/null: Function not implemented`, `Cannot fork` et
`Pipe call failed`. Le superviseur mourait alors juste après le crash de
l'invité, laissant le nœud **down pendant plusieurs heures** jusqu'au cron
suivant, alors que `rudocker ps` affichait encore `running`. C'est la cause
du « device down » signalé sur le dashboard officiel.

### Cron (redémarrage toutes les 4 h)

`cronie` installé via `pkg`, `crond -i` lancé au boot par
`~/.termux/boot/rudocker-services` (avant `rudocker service start-all
--autostart`) avec `termux-wake-lock`. Crontab :

```
0 */4 * * * /data/data/com.termux/files/home/earnapp-cron.sh >> /data/data/com.termux/files/home/earnapp-cron.log 2>&1
```

soit 00:00 / 04:00 / 08:00 / 12:00 / 16:00 / 20:00 heure locale.
`~/earnapp-cron.sh` appelle `rudocker service restart earnapp` et journalise
le PID dans `~/earnapp-cron.log`.

Déclaration dans `~/.rudocker/services.yaml` :

```yaml
  earnapp:
    container: "earnapp"
    command:
      - "/bin/sh"
      - "/opt/earnapp/run.sh"
    volumes:
      - "/data/data/com.termux/files/home/earnapp/bin:/opt/earnapp"
      - "/data/data/com.termux/files/home/earnapp/etc:/etc/earnapp"
    environment:
      - "HOME=/root"
      - "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
      - "TZ=Europe/Paris"
    workdir: "/"
    user: "root"
    log: "~/earnapp.log"
    backend: "proot"
    autostart: true
    restart: "unless-stopped"
```

Application :

```bash
rudocker service apply -f ~/.rudocker/services.yaml
rudocker service start earnapp
rudocker service logs earnapp -f
```

## 4. Nouveau nœud

Deux UUID se sont succédé :

| UUID | État |
|---|---|
| `sdk-node-9201d81661ed453bb1b308211f28bb32` | généré par `earnapp run`, **non enregistré** ; le lien dashboard répond « device not found ». Config conservée dans `~/earnapp/etc.old`. |
| `sdk-node-0e8787a375ec413091d0d2d3f998db16` | créé et enregistré par `earnapp install --auto` ; `~/earnapp/etc/registered` contient cet UUID. |

Lien d'enregistrement du nœud actif :

```
https://earnapp.com/r/sdk-node-0e8787a375ec413091d0d2d3f998db16
```

Il redirige vers
`https://earnapp.com/dashboard/link/sdk-node-0e8787a375ec413091d0d2d3f998db16`
(HTTP 200). Il faut être **connecté au compte EarnApp** dans le navigateur
pour que le nœud soit rattaché et apparaisse dans les devices.

Ne pas utiliser `/dashboard/link/<uuid>` seul pour un nœud qui n'a pas encore
été enregistré par `earnapp install` : c'est précisément ce qui produisait
« The device is not found ». Le lien `/r/<uuid>` est celui que l'installateur
officiel imprime.

Ne pas lancer l'ancien nœud (VM) et le nouveau (conteneur) en même temps sur
la même IP publique : deux UUID différents, mais un seul compte.

## 5. Mesures

| | VM QEMU/TCG | Conteneur proot |
|---|---|---|
| RAM | QEMU 357 Mo + invité 226 Mo | **64 Mo** |
| CPU | QEMU 55 % d'un cœur + invité 32 % | **~7 %** |
| Disque | 5 Gio | ~200 Mo (image + binaire) |

Après arrêt de la VM : mémoire utilisée 2552 → 2063 Mo, disponible
1181 → 1670 Mo, swap 1563 → 1136 Mo. La charge hôte baisse d'autant.

## 6. Mise à jour du binaire

Remplacer `~/earnapp/bin/earnapp` par la nouvelle version (même chemin),
vérifier le SHA256, puis :

```bash
rudocker service restart earnapp
```

Ne pas utiliser `earnapp autoupgrade` : il cible `/usr/bin/earnapp` et
suppose systemd. Le service lance `/opt/earnapp/earnapp`, qui est le bind
host `~/earnapp/bin/earnapp`. Après un `earnapp install` (voir § 2.1), le
binaire a été déplacé dans le rootfs : le recopier vers le bind host et
supprimer la copie du rootfs.

## 7. Rollback / VM supprimée

Le 2026-11-03, après confirmation que le nouveau nœud était lié au compte,
la VM et ses disques ont été supprimés (`~/vm`, 4,3 Gio réels) :

- `~/vm/work/debian.raw` (5 Gio) ;
- `~/vm/work/debian-85g.raw` (85 Gio apparent, 1,6 Gio réels) ;
- `~/vm/debian.qcow2.bak-191806` et les scripts de lancement.

Il n'y a donc plus de rollback vers l'ancien nœud. En cas de besoin, il
faudrait recréer une VM Debian et réinstaller EarnApp ; la procédure
d'optimisation reste dans [vm-tcg-optimization.md](vm-tcg-optimization.md).

L'ancien UUID de la VM (`sdk-node-c242b620199a457ca65b7e53b55cc86c`)
n'est plus utilisé. Le nœud actif est `sdk-node-0e8787a375ec413091d0d2d3f998db16`.
L'ancien nœud non enregistré `sdk-node-9201…` n'existe que dans
`~/earnapp/etc.old`.

## 8. Limites

- **Pas de cgroups** : le proot backend ne peut pas appliquer `CPUQuota` /
  `MemoryMax`. Seul `nice -n 19` est utilisé, comme pour les autres services.
  La consommation réelle (64 Mo, ~7 %) rend les quotas inutiles.
- **Android peut tuer Termux** : conserver le wake-lock et l'autostart
  Termux:Boot déjà utilisés par les autres services.
- **proot** : si une future version d'EarnApp utilise un appel système filtré
  par le seccomp Android, le test de démarrage le dira immédiatement.
