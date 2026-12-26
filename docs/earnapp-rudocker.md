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

`~/earnapp/bin/run.sh` (boucle **sans substitution de commandes**) :

```sh
#!/bin/sh
# Supervision EarnApp sous proot.
#
# Contraintes proot/Android : apres un crash du client, les appels pipe()
# et fork() du shell renvoient ENOSYS ("Pipe call failed", "Cannot fork").
# Toute substitution de commandes ($(date ...)) utilise un pipe : elle tue
# donc le superviseur au premier crash, et le noeud reste hors ligne
# jusqu'au cron suivant (plusieurs heures).
#
# D'ou une boucle minimaliste : pas de $( ), pas de redirection, pas de
# sous-processus. Au-dela de 3 tentatives, le conteneur s'arrete et le
# watchdog hote (cron, 1 min) reprend le relais avec un backoff.
n=0
while [ "$n" -lt 3 ]; do
  n=$((n + 1))
  date -Is
  echo "start earnapp (essai $n)"
  /opt/earnapp/earnapp run
  sleep 30
done
echo "3 tentatives echouees : abandon, watchdog hote"
```

- un crash est relancé après 30 s (chemin rapide, quand proot survit au
  crash de l'invité) ;
- après 3 échecs, le conteneur s'arrête proprement : c'est le **watchdog
  hôte** qui décide de la reprise (backoff exponentiel) ;
- testé par `kill -9` de l'invité : le superviseur reste vivant et l'invité
  est relancé (`essai 2`) ;
- l'assertion libuv `uv__io_poll: Assertion 'no_epoll_wait == 0 ||
  no_epoll_pwait == 0' failed` (errno `ENOSYS` sur `epoll_wait`/`epoll_pwait`
  sous proot) reste possible : c'est une incompatibilité proot/libuv, pas un
  bug du superviseur.

⚠️ **Ne pas réintroduire de `$( )`, de sous-shell en arrière-plan**
(`( sleep … ; kill … ) &`) ni de redirection `2>/dev/null` dans ce script :
sous proot ils échouent avec `cannot create /dev/null: Function not
implemented`, `Cannot fork` et `Pipe call failed`. Le superviseur mourait
alors juste après le crash de l'invité, laissant le nœud **down pendant
plusieurs heures** jusqu'au cron suivant, alors que `rudocker ps` affichait
encore `running`. C'est la cause du « device down » signalé sur le dashboard
officiel.

### Watchdog (cron, 1 min) — pas de redémarrage aveugle

❌ Un `rudocker service restart earnapp` toutes les 4 h est **contre-
productif** : il coupe une session saine, et le redémarrage peut tomber sur
l'assertion epoll, laissant le nœud hors ligne jusqu'au cron suivant (4 h
observées le 03/12 : 00:00, 04:00, 08:00 et 12:00, chaque fois
`Assertion … failed` puis `Pipe call failed`).

✅ À la place, le watchdog **ne relance que les services réellement morts**,
avec backoff exponentiel :

```
* * * * * $PREFIX/bin/rudocker service watchdog --once >> $HOME/rudocker-watchdog.log 2>&1
```

`cronie` est installé via `pkg`, `crond -i` est lancé au boot par
`~/.termux/boot/rudocker-services` (avant `rudocker service start-all
--autostart`) avec `termux-wake-lock`.

Le watchdog :
- détecte un crash via l'état **réel** (le proot a disparu) et non via le
  SQLite ;
- respecte la politique `restart: unless-stopped` : un service arrêté
  volontairement (`rudocker service stop`) n'est **jamais** relancé ;
- applique un backoff 60 s → 120 s → 240 s → 480 s → 900 s : un service en
  crash-loop n'est pas martelé (important quand le serveur distant est la
  cause du crash).

### Diagnostic : pourquoi le nœud était « peu connecté » (03–05/12)

Analyse du log `~/earnapp.log` (23 938 lignes) :

| Symptôme | occurrences | Cause |
|---|---|---|
| `Handshake timeout` | 679 | la connexion WebSocket au peer-node n'aboutit pas |
| `connect ETIMEDOUT 96.30.204.87:443` | 619 | le peer-node de secours (Vultr US) ne répond pas au SYN |
| `Assertion … no_epoll_wait …` | 42 | crash libuv/proot au démarrage du client |
| `Pipe call failed` | 44 | **le superviseur meurt** à chaque crash (cf. ci-dessus) |
| `connect ECONNREFUSED 142.93.170.194:443` | — | le peer-node principal refuse la connexion |

Les deux peer-nodes du client étaient **injoignables en même temps** depuis
la box (le principal à 15 ms, `*.lum-sdk.io`, en `ECONNREFUSED` ; le
secours à 110 ms, `96-30-204-87.choopa.net`, en `ETIMEDOUT`) : le client
crashait, le superviseur mourait, et le nœud restait hors ligne jusqu'au
cron suivant. Le 04/12, ce cycle s'est répété **886 fois** (~27 h de
crash-loop) — d'où un tableau de bord quasi hors ligne.

Quand la route est rétablie (TCP 443 en 200–500 ms, TLS 250 ms), le client
se connecte normalement : le problème n'est pas la configuration du nœud mais
la **robustesse de la supervision** face à un serveur distant indisponible.
D'où les trois garde-fous ci-dessus : superviseur sans `$( )`, watchdog hôte
avec backoff, et plus de redémarrage planifié aveugle.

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
    max_fds: 96
    restart_after: 3600
```

Application :

```bash
rudocker service apply -f ~/.rudocker/services.yaml
rudocker service start earnapp
rudocker service logs earnapp -f
```

### Diagnostic : « pas connecté toute la journée » (09/12) — vivant mais déconnecté

Le 09/12, le tableau de bord annonçait le nœud « pas connecté toute la
journée » alors que le processus tournait depuis 4 jours **sans le moindre
crash** (log `~/earnapp.log` figé au 05/12 18:26, watchdog jamais
déclenché). Le processus était vivant, mais le nœud ne l'était plus.

Deux mesures ont départagé les hypothèses :

| Mesure | Valeur | Lecture |
|---|---|---|
| `~/earnapp/etc/oldcid` (id de connexion) | figé au **08/12 15:33** | aucune nouvelle session depuis ~29 h |
| descripteurs ouverts (`/proc/<pid>/fd`) | **11 208** (limite 32 768) | fuite de sockets : le client accumule sans jamais fermer |
| Termux dans `top-app`, `oom_score_adj=0` | — | Android ne bridait pas le processus |
| peer-nodes TCP 443 + TLS | OK | le réseau n'était pas en cause |

Le client **fuyait ses descripteurs** : il restait en vie, le watchdog ne
voyait que des processus morts, donc rien ne le relançait. Le nœud est
resté hors ligne jusqu'au redémarrage manuel (09/12 20:52), après lequel
`oldcid` a changé (nouvelle session `ls6c7p443…`) et le compteur de
descripteurs est retombé à 28.

Deux corrections ont été apportées :

1. **Le watchdog détecte désormais les services dégradés** : un service
   vivant qui dépasse `max_fds` descripteurs ouverts est arrêté et
   redémarré (backoff exponentiel appliqué, comme pour un crash). Sans
   cela, le client redevenait « déconnecté » en quelques heures et le
   nœud restait hors ligne jusqu'à une intervention manuelle.

   ```yaml
     earnapp:
       max_fds: 96         # sain : 31-35 (pic 54) ; dégradé observé : 11 228
       restart_after: 3600 # filet : session rafraîchie au plus tard toutes les heures
   ```

   Le seuil est **par service** : Nextcloud (Apache, 12 processus) plafonne
   à 123 descripteurs.

2. **Le client crashait sur l'assertion epoll de libuv** au moment de
   l'arrêt (`uv__io_poll: Assertion no_epoll_wait == 0 || no_epoll_pwait
   == 0`) : c'est un problème connu libuv/proot sur Android, sans contournement
   côté superviseur. Le redémarrage reste nécessaire, d'où le watchdog.

> La cause racine de la fuite (bogue du client EarnApp 1.665.73) n'est pas
> corrigée : le watchdog limite les dégâts, il ne les empêche pas. Le
> 13/12, l'installateur officiel (`brightdata.com/static/earnapp/install.sh`)
> épinglait toujours la version **1.665.73** : aucune mise à jour n'est
> disponible. Le binaire du téléphone est la variante `-ssl3` (48 811 707
> octets), la seule proposée pour OpenSSL 3.

### 13/12 — le seuil de 256 était trop haut

Mesures sur 24 h (12-13/12) : **9 redémarrages**, tous déclenchés par
`fd_leak`, avec 258 à 292 descripteurs ouverts au moment de la reprise. Le
client restait donc dégradé pendant ~2 h 30 avant d'être relancé, et le
tableau de bord ne comptait qu'environ 10 h de connexion par jour.

Le 13/12 à 00:04, la mesure fine a montré la séquence réelle : le client
tourne à **31-35 descripteurs** (4 à 6 sockets) tant que le tunnel tient, puis
le compteur monte dès que la connexion se perd. Une rafale de trafic ouvre
brièvement jusqu'à **27 sockets (54 descripteurs)** : c'est un pic légitime,
pas une fuite. Le seuil a donc été fixé à **96** (marge ~2× sur le pic de
service, ~3× le repos), avec confirmation sur **deux passes consécutives** du
watchdog (une minute d'écart) pour ignorer ces pics :

```yaml
  earnapp:
    max_fds: 96
    restart_after: 3600
```

Le redémarrage intervient maintenant une dizaine de minutes après le début de
la fuite, au lieu de ~2 h 30. `restart_after: 3600` couvre en plus le cas
silencieux : une session est rafraîchie au bout d'une heure même si le client
paraît sain, car EarnApp ne se reconnecte jamais seul après une coupure sans
fuite. C'est ce cas qui explique le mieux les ~10 h comptées : les cycles de
2 h 30 observés avec l'ancien réglage n'ont jamais fait monter les
descripteurs au-delà de 54, donc la perte de connexion n'était pas visible
dans les descripteurs. Un rafraîchissement horaire borne cette zone aveugle à
une heure.

Mesures du 13/12 après passage à `restart_after: 3600` : deux rafraîchissements
planifiés espacés de **3600 s exactement** (`01:05:01Z` puis `02:05:01Z`), avec
un nouveau PID et une nouvelle session à chaque fois (`oldcid` réécrit 3 à
11 s après l'arrêt). La session intermédiaire a duré 60 min, pic 49
descripteurs, **aucune minute au-dessus de 64** : le seuil de fuite n'a jamais
été approché, c'est donc bien le rafraîchissement qui a repris la main.
Parallèlement, l'adresse publique est restée `83.194.108.206` sur 33 relevés
HTTPS consécutifs (3 h, aucune requête en échec) et le log interne du client
n'a jamais cessé d'être écrit plus de 44 s : sur cette fenêtre, aucun des
signaux locaux ne montre de coupure.

Ce que cela garantit, et ce que cela ne garantit pas : la plus longue coupure
non détectée est bornée par `restart_after` (1 h) et une fuite est reprise en
~10 min. En revanche, aucun signal local ne prouve que le client *servait* du
trafic pendant l'heure : le tableau de bord reste la seule mesure des heures
en ligne.

Le log du watchdog est horodaté (UTC), ce qui permet de vérifier la cadence :

```bash
tail -5 ~/rudocker-watchdog.log
# 2026-12-13T00:41:12Z earnapp : restarted (dégradé : 98 descripteurs ouverts, échecs consécutifs : 1)
stat -c '%y' ~/earnapp/etc/oldcid   # heure locale de la nouvelle session
```

Le redémarrage coûte ~5 s : `oldcid` est réécrit quelques secondes après le
démarrage (mesuré : 00:04:40 → 00:04:44), avec l'adresse publique du moment.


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

## 8. Bilan de stabilité (2026-12-13)

Après la correction du superviseur (2026-12-05 18:26) :

| Indicateur | Avant | Après (4 jours) |
|---|---|---|
| Crashs `Assertion` epoll | jusqu'à 886/jour | **0** |
| `Handshake timeout` | 679 | **0** |
| `Pipe call failed` | 44 | **0** |
| Redémarrages | cron aveugle toutes les 4 h | 1 (manuel, le 05/12) |

Le processus `earnapp run` tournait sans interruption depuis le 2026-12-05
18:26 (PID inchangé) et le watchdog n'avait eu aucune reprise à faire :
`~/.rudocker/watchdog.json` était vide.

> **Réserve importante** : « sans crash » ne veut pas dire « connecté ». Le
> 09/12, le client vivait mais avait perdu sa connexion (voir § 3). Le
> watchdog ne voyait que les processus morts. C'est ce qui a motivé la
> détection des services dégradés (`max_fds`).

Mesures du 12-13/12, une fois la détection active : **9 redémarrages en
24 h**, tous pour `fd_leak`, avec 258 à 292 descripteurs au moment de la
reprise. Le client fuyait donc pendant ~2 h 30 avant d'être relancé. Depuis le
13/12, deux garde-fous se complètent :

- `max_fds: 96` avec confirmation sur deux passes : une fuite est reprise une
  dizaine de minutes après son début ;
- `restart_after: 3600` : une session est rafraîchie au plus tard au bout
  d'une heure, même si le client paraît sain.

Vérifié en production le 13/12 sur **trois cycles consécutifs** de
`restart_after: 3600` (02:05, 03:05 et 04:06 locales : 3600 s puis 3659 s
d'écart, le cron passant chaque minute) :

| Session | Durée | fds max | minutes au-dessus de 64 |
|---|---|---|---|
| `14478` | 120 min | 54 | 0 |
| `20784` | 60 min | 49 | 0 |
| `23515` | 60 min | 37 | 0 |

Chaque reprise a produit un nouveau PID et une nouvelle session (`oldcid`
réécrit 3 à 11 s après), aucune fuite n'a été détectée entre-temps, l'adresse
publique est restée stable (45 relevés HTTPS sur 4 h) et le log interne du
client n'a jamais cessé d'être écrit plus de 56 s. La cadence se suit dans le
log horodaté :

```bash
tail -20 ~/rudocker-watchdog.log
rudocker service ls --json | jq '.[] | select(.name=="earnapp") | {fds, max_fds, restart_after}'
```

La télémétrie temporaire qui a servi à ces mesures (une ligne par minute :
PID, descripteurs, sockets, mtime du log SDK, `io_rchar/wchar`, arbre des
processus ; adresse publique toutes les 5 min ; heartbeat cron pour détecter
un gel d'Android) a été retirée le 13/12 à 04:07, crontab comprise. Les traces
restantes sont `~/rudocker-watchdog.log` et `~/earnapp/etc/oldcid`.

Confirmé par l'utilisateur le 26/12 : **23 h 40 en ligne** sur 24 h, contre
~10 h avant le changement.

Les logs de service sont désormais bornés (rotation *copytruncate*, 10 Mio
par défaut, voir [service-supervisor.md](service-supervisor.md#rotation-des-logs)) :
c'est ce qui manquait pour un fonctionnement 24/7 sur un stockage partagé.

## 9. Limites

- **Pas de cgroups** : le proot backend ne peut pas appliquer `CPUQuota` /
  `MemoryMax`. Seul `nice -n 19` est utilisé, comme pour les autres services.
  La consommation réelle (64 Mo, ~7 %) rend les quotas inutiles.
- **Android peut tuer Termux** : conserver le wake-lock et l'autostart
  Termux:Boot déjà utilisés par les autres services.
- **SSH après un redémarrage** : `~/.termux/boot/rudocker-services` démarre
  `crond` et les services, `~/.termux/boot/tailscale.sh` démarre `tailscaled`,
  mais **`sshd` n'est pas dans les scripts de boot**. Après un redémarrage
  Android, ouvrir Termux et lancer :

  ```bash
  export PATH=$PREFIX/bin:$PATH
  pgrep -x sshd >/dev/null || sshd
  pgrep -x tailscaled >/dev/null || ~/.termux/boot/tailscale.sh
  pgrep -x crond >/dev/null || ~/.termux/boot/rudocker-services
  ```

  Pour que `sshd` revienne tout seul :

  ```bash
  cat > ~/.termux/boot/sshd <<'EOF'
  #!/data/data/com.termux/files/usr/bin/bash
  export PATH="$PREFIX/bin:$PATH"
  pgrep -x sshd >/dev/null || sshd
  EOF
  chmod +x ~/.termux/boot/sshd
  ```

  Vérifier aussi que **Termux:Boot** n'est pas exclue de l'optimisation de
  batterie (Samsung : Batterie > Limites d'utilisation en arrière-plan).
- **proot** : si une future version d'EarnApp utilise un appel système filtré
  par le seccomp Android, le test de démarrage le dira immédiatement.
