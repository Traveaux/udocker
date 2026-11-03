# EarnApp en conteneur rudocker (hors VM QEMU)

Depuis le 2026-11-03, EarnApp ne tourne plus dans la VM Debian : il est
exécuté dans un conteneur **proot** géré par `rudocker`, avec autostart et
redémarrage toutes les 8 h. La VM QEMU est arrêtée ; son disque est conservé
pour rollback (`~/vm/work/debian.raw`).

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

Le client génère lui-même son UUID et se connecte. L'auto-upgrade
(`earnapp autoupgrade`) est un service séparé, désactivé dans la VM :
aucune mise à jour surprise.

## 2. Mise en place

Fichiers sur le téléphone :

```
~/earnapp/bin/earnapp      binaire aarch64 (47 Mo), issu de la VM
~/earnapp/bin/run.sh       boucle de supervision (voir § 3)
~/earnapp/etc/             bind-monté sur /etc/earnapp (uuid, logs, consent)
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

## 3. Supervision sans systemd

`~/earnapp/bin/run.sh` :

```sh
#!/bin/sh
set -u
APP=/opt/earnapp/earnapp
while :; do
  now=$(date +%s)
  next=0
  for h in 05 13 21; do
    t=$(date -d "today ${h}:00" +%s)
    [ "$t" -le "$now" ] && t=$(date -d "tomorrow ${h}:00" +%s)
    if [ "$next" -eq 0 ] || [ "$t" -lt "$next" ]; then next=$t; fi
  done
  wait_s=$((next - now))
  echo "[$(date -Is)] start (prochain restart planifie dans ${wait_s}s)"
  nice -n 19 timeout -k 30 "$wait_s" "$APP" run
  rc=$?
  echo "[$(date -Is)] arret rc=$rc, relance dans 10s"
  sleep 10
done
```

- redémarrage à **05:00, 13:00, 21:00** heure locale, comme l'ancien timer ;
- un crash code 1 est relancé après 10 s ;
- `-k 30` force le KILL si EarnApp ignore SIGTERM ;
- aucun cron ni systemd : la boucle est le processus supervisé.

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

Le conteneur a démarré avec un `/etc/earnapp` vierge : il a généré un
**nouvel UUID** (`sdk-node-<32 hex>`, lisible dans `~/earnapp/etc/uuid`).
C'est un nœud distinct de l'ancien.

L'enregistrement se fait dans le dashboard EarnApp : c'est le même flux que
`earnapp showid` → « Add device » → coller l'UUID. Tant que le nœud n'est pas
réclamé, `~/earnapp/etc/registered` reste vide ; les marqueurs
`perr_connected_*` et `perr_tun_ready_*` prouvent seulement que le client a
établi sa connexion sortante.

Ne pas lancer l'ancien nœud (VM) et le nouveau (conteneur) en même temps sur
la même IP publique : deux UUID différents, mais un seul compte.

## 5. Mesures

| | VM QEMU/TCG | Conteneur proot |
|---|---|---|
| RAM | QEMU 357 Mo + invité 226 Mo | **63 Mo** |
| CPU | QEMU 55 % d'un cœur + invité 32 % | **6,5 %** |
| Disque | 5 Gio | ~200 Mo (image + binaire) |

Après arrêt de la VM : mémoire utilisée 2552 → 2063 Mo, disponible
1181 → 1670 Mo, swap 1563 → 1136 Mo. La charge hôte baisse d'autant.

## 6. Mise à jour du binaire

Remplacer `~/earnapp/bin/earnapp` par la nouvelle version (même chemin),
vérifier le SHA256, puis :

```bash
rudocker service restart earnapp
```

Ne pas utiliser `earnapp autoupgrade` : il remplace `/usr/bin/earnapp`, qui
n'existe pas dans ce conteneur (le binaire est sur `/opt/earnapp`).

## 7. Rollback

```bash
rudocker service stop earnapp      # évite deux nœuds simultanés
bash ~/vm/launcher.sh boot
```

Dans l'invité :

```bash
sudo systemctl enable --now earnapp.service earnapp-restart.timer
```

Les deux unités ont été désactivées lors de la migration ; le disque et
l'ancien UUID sont intacts.

## 8. Limites

- **Pas de cgroups** : le proot backend ne peut pas appliquer `CPUQuota` /
  `MemoryMax`. Seul `nice -n 19` est utilisé, comme pour les autres services.
  La consommation réelle (63 Mo, 6,5 %) rend les quotas inutiles.
- **Android peut tuer Termux** : conserver le wake-lock et l'autostart
  Termux:Boot déjà utilisés par les autres services.
- **proot** : si une future version d'EarnApp utilise un appel système filtré
  par le seccomp Android, le test de démarrage le dira immédiatement.
