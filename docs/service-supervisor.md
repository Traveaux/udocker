# Superviseur de services

`rudocker service` pilote des services longue durée : des conteneurs
rudocker lancés en arrière-plan,Suivis par rudocker, avec anti-doublon et
autostart.

## Modèle

```
service (nom)  ──►  conteneur (id, rootfs propre)  ──►  proot  ──►  invited
      │                        │
      │                        └── instance isolée : son propre rootfs
      └── ExecConfig (cmd, env, binds, workdir, user) + log + autostart
```

- Une **instance** = un conteneur + un proot. Deux instances d'un même
  logiciel ne partagent **ni rootfs ni état** (le second conteneur est un
  clone : `rudocker clone`).
- L'état vivant est dans la table `containers` (PID) **et** vérifié dans
  `/proc` : `rudocker service ls` ne se fie pas au seul SQLite.

## Déclaration (YAML)

Fichier réel : `~/.rudocker/services.yaml` (mode 600, contient des secrets).
Structure versionnée sans valeurs : `docs/examples/services.example.yaml`.

```yaml
services:
  honeygain:
    clone_from: honeygain        # instance isolée (rootfs copié)
    command: ["./honeygain", "-tou-accept"]
    environment:
      - "HOME=/app"
    volumes: ["/data/hg:/data"]
    workdir: /app
    user: "appuser"              # vide = uid de l'hôte
    log: "~/honeygain.log"
    backend: "proot"
    autostart: true
    restart: "unless-stopped"
```

Champs : `container` (conteneur existant), `image` (création depuis une
image locale), `clone_from` (instance isolée), `command`, `environment`
(mapping ou liste `KEY=VAL`), `volumes` (`hote:conteneur`), `workdir`,
`user`, `log`, `backend`, `autostart`, `restart`, `max_fds`, `restart_after`.

## Commandes

```bash
rudocker service apply -f ~/.rudocker/services.yaml   # déclare/actualise
rudocker service ls                                    # état réel + PID
rudocker service start <nom>...                        # anti-doublon
rudocker service stop <nom>...                         # arrêt gracieux
rudocker service restart <nom>...
rudocker service start-all --autostart                 # au boot
rudocker service stop-all
rudocker service logs <nom> [-n N] [-f]
rudocker service install-boot                          # autostart système
rudocker service watchdog [--once]                     # relance les crashés
```

`apply` est idempotent : rejouer le fichier met à jour la déclaration sans
toucher aux conteneurs existants (un `clone_from` déjà appliqué est réutilisé).

## Anti-doublon

Trois verrous successifs avant de lancer un service :

1. **Détection runtime** : si un proot tourne déjà sur le rootfs du
   conteneur (`proot -r <rootfs>` dans `/proc/*/cmdline`), le démarrage est
   refusé avec `déjà actif (pid …)`. Cela couvre aussi les conteneurs
   lancés à la main (nohup, `rudocker run`) : ils sont adoptés plutôt que
   dupliqués.
2. **Verrou exclusif (flock)** sur `<root>/locks/<service>.lock` : deux
   démarrages concurrents ne peuvent pas se marcher dessus (le second
   reçoit `déjà en cours de démarrage`).
3. **Revérification sous verrou** : le cas « déjà actif » est testé une
   seconde fois, une fois le verrou acquis.

Un service qui s'arrête est marqué `exited` (code 143 = TERM, 137 = KILL).

## Arrêt gracieux

1. `SIGTERM` au processus invité (enfant du proot) : le service peut vider
   son état.
2. Attente (10 s) de la disparition du proot.
3. `SIGTERM` au proot, puis `SIGKILL` (5 s plus tard) si besoin.
4. `SIGKILL` aux invités restants.

## Autostart

`rudocker service install-boot` installe :

| Environnement | Fichier | Activation |
|---|---|---|
| Termux | `~/.termux/boot/rudocker-services` | application **Termux:Boot** installée |
| Linux (systemd) | `~/.config/systemd/user/rudocker-services.service` | `systemctl --user enable --now rudocker-services` |

Le script Termux lance :

```bash
"$PREFIX/bin/rudocker" service start-all --autostart >> "$HOME/rudocker-boot.log" 2>&1
```

`start-all` sans option démarre **tous** les services ; avec `--autostart`,
uniquement ceux marqués `autostart: true` (c'est ce que fait le script de
boot). L'anti-doublon rend l'opération idempotente : un boot pendant que
les services tournent ne crée pas de doublon.

## Détachement

Le processus invité est lancé avec `setsid()` (nouvelle session) et ses
flux redirigés vers le fichier de log : le CLI peut quitter immédiatement,
le service continue. C'est la différence avec `nohup` :

- `nohup` : le shell reste parent, le lanceur (Python chez udocker) reste
  résident ;
- rudocker : le CLI sort, `init` adopte le proot, **0 Ko de lanceur
  résident**.

## Watchdog (redémarrage sur crash)

Le CLI supervise des services **détachés** : rien ne surveille le processus
après le lancement. `rudocker service watchdog` comble ce manque :

```bash
rudocker service watchdog --once          # une passe (depuis cron)
rudocker service watchdog                 # boucle, --interval 60 s
```

Règles :

- un service est considered mort quand **aucun proot ne tourne plus** sur
  son rootfs (état réel, pas le SQLite) ;
- la politique `restart:` du service décide de la reprise :
  `always`, `unless-stopped`, `on-failed` (les autres sont ignorés) ;
- un arrêt explicite (`rudocker service stop`) marque le conteneur `exited` :
  il n'est **jamais** relancé, quelle que soit la politique — même
  comportement que le démon ;
- backoff exponentiel borné : 60 s, 120 s, 240 s, 480 s, puis 900 s
  (`--backoff` / `--max-backoff`). Un service en crash-loop n'est donc pas
  relancé en boucle serrée — indispensable quand la cause du crash est un
  serveur distant indisponible ;
- l'état du backoff est persisté dans `<racine>/watchdog.json`.

En pratique (Termux, sans démon), on l'appelle depuis cron :

```
* * * * * $PREFIX/bin/rudocker service watchdog --once >> $HOME/rudocker-watchdog.log 2>&1
```

et le script `~/.termux/boot/rudocker-services` lance `crond -i` au boot.

## Détection d'un service « vivant mais dégradé »

Le watchdog détecte un **processus mort**. Mais un client peut rester vivant
et ne plus faire son travail : c'est ce qu'a fait EarnApp sur le téléphone.
Le client fuyait ses descripteurs (sockets jamais fermées) : le processus
restait en vie, le watchdog ne voyait rien, et le tableau de bord EarnApp
annonçait un nœud hors ligne pendant ~29 heures.

Le champ `max_fds` (par service) donne au watchdog un second signal :

```yaml
services:
  earnapp:
    container: "earnapp"
    max_fds: 96           # 0 ou absent = pas de limite
```

- le watchdog compte les descripteurs ouverts du processus invité **et de ses
  descendants** (`/proc/<pid>/fd`) ;
- au-delà du seuil **pendant deux passes consécutives** (une minute d'écart
  avec le cron), le service est classé **dégradé** : il est arrêté puis
  redémarré (un client qui fuit ses descripteurs ne récupère jamais seul) ;
- le backoff s'applique comme pour un crash : la suite des tentatives est
  espacée (60 s, 120 s, 240 s…), donc un seuil mal choisi ne provoque pas un
  redémarrage en boucle ;
- un service explicitement arrêté (`rudocker service stop`) n'est jamais
  relancé, même s'il dépasse le seuil.

La confirmation sur deux passes existe parce qu'un client légitime ouvre des
sockets en rafale : EarnApp mesuré au repos tient 4 à 7 sockets (31 à 35
descripteurs) et monte à 27 sockets (54 descripteurs) pendant moins d'une
minute quand il sert du trafic. Un pic isolé ne doit donc pas tuer un
processus sain ; une fuite, elle, ne redescend pas.

Le seuil est **par service** et non global : un serveur web légitime peut
ouvrir beaucoup de descripteurs (Nextcloud avec ses processus Apache), alors
qu'un client Node.js en ouvre quelques dizaines en bon état. Mesures de
référence sur le téléphone : 15 à 123 descripteurs pour les services sains,
**31 à 35 pour EarnApp en bonne santé** (pic mesuré en service : 54), 258 à
292 au moment où le watchdog le reprenait, 11 228 après 29 h de fuite.

**Le seuil doit être proche de la mesure saine, pas arbitrairement haut.**
Avec `max_fds: 256`, EarnApp restait dégradé pendant ~2 h 30 avant d'être
redémarré : le tableau de bord ne comptait qu'environ 10 h de connexion par
jour. La fuite ajoute 2 à 8 descripteurs par minute une fois la connexion
perdue : avec `max_fds: 96`, la reprise tombe une dizaine de minutes après la
perte, contre plus de 20 minutes avec 128. Le seuil doit rester **au-dessus
des pics de service** (54 mesurés) : un seuil à 48 redémarrait le client au
milieu d'une rafale de trafic, ce qui interrompt les transferts en cours.

```bash
# Mesurer la baseline avant de fixer le seuil (fds et sockets).
rudocker service ls --json | jq '.[] | {name, fds, max_fds}'
```

## Rafraîchissement périodique (`restart_after`)

La détection ci-dessus ne voit qu'un symptôme : la fuite de descripteurs.
Un client peut aussi perdre sa connexion **sans** fuir — EarnApp, par
exemple, ne se reconnecte jamais seul après une coupure silencieuse, même
avec un nombre de descripteurs normal. Aucun seuil ne peut détecter ce cas.

`restart_after` (en secondes) borne la durée de vie d'une session : à
l'échéance, le watchdog arrête et redémarre le service **même s'il paraît
sain**. C'est le filet de sécurité du cas silencieux, pas un mécanisme de
détection.

```yaml
services:
  earnapp:
    container: "earnapp"
    max_fds: 96
    restart_after: 3600   # 0 ou absent = jamais rafraîchi
```

- l'échéance se calcule sur `started_at` du conteneur (le redémarrage le
  remet à zéro) ;
- un service explicitement arrêté (`rudocker service stop`) n'est **jamais**
  redémarré, même à l'échéance : la décision passe par la même garde que les
  crashes (statut `running` + politique de restart) ;
- le log distingue les deux causes :

```
2026-12-13T01:05:01Z earnapp : restarted (rafraîchissement : durée de vie maximale atteinte, échecs consécutifs : 0)
2026-12-13T03:41:12Z earnapp : restarted (dégradé : 98 descripteurs ouverts, échecs consécutifs : 1)
```

Coût mesuré sur le téléphone : ~5 s entre l'arrêt et la réécriture de
`oldcid` (nouvelle session). Sur 24 h, un `restart_after: 3600` ajoute au
plus 24 redémarrages, soit ~2 min de coupure cumulée. Le rafraîchissement ne
compte pas comme un échec : le backoff n'est pas durci (log `échecs
consécutifs : 0`).

Le log du watchdog est horodaté (UTC) depuis le 13/12, ce qui permet de
corréler un redémarrage avec `~/earnapp/etc/oldcid` et le tableau de bord :

```
2026-12-12T23:04:44Z earnapp : restarted (dégradé : 68 descripteurs ouverts, échecs consécutifs : 1)
```

## Rotation des logs

Un service bavard remplit vite le disque : sur un téléphone Android, le
stockage est partagé avec les autres applications. Le client `earnfm` avait
ainsi produit **244 Mio de log en 11 jours** avant d'être supprimé.

Le superviseur borne donc la taille des logs :

- limite par défaut : **10 Mio** par service, surchargeable par
  `RUDOCKER_LOG_MAX_BYTES` (`512K`, `10M`, `1G` ou un nombre d'octets) ;
- rotation de type *copytruncate* : le contenu courant est copié dans
  `<log>.1`, puis le log est tronqué à zéro. **Une seule** génération
  précédente est conservée (le disque reste borné à ~2× la limite) ;
- le service **n'est pas redémarré** : le log est ouvert en `O_APPEND`, donc
  la troncature repositionne les écritures suivantes en fin de fichier et le
  processus continue d'écrire dans le log courant. Un renommage aurait
  laissé le service écrire dans l'ancien fichier jusqu'au prochain
  démarrage ;
- la rotation a lieu au démarrage du service **et** à chaque passe du
  watchdog (une fois par minute en pratique).

```bash
# Forcer la limite à 2 Mio pour tous les services
RUDOCKER_LOG_MAX_BYTES=2M rudocker service watchdog --once
```

> Les archives `.1` ne sont pas purgées automatiquement : elles sont
> écrasées à la rotation suivante. Surveillez `du -sh ~/.*.log*` si un
> service produit beaucoup.

## Limites

- Le superviseur gère proot et bwrap ; les backends OCI (crun/runc) sont
  réservés au démon (`rudocker daemon`).
- La politique `restart:` est appliquée par `rudocker service watchdog`
  (CLI) et par le démon. Elle repose sur la détection de crash : un service
  dont le conteneur est mort mais que l'utilisateur a arrêté explicitement
  n'est jamais relancé.
- Un service qui crash-loop rapidly voit son backoff croître : le watchdog
  privilégie la stabilité au silence, au prix d'un délai de reprise.
- Les secrets vivent dans `~/.rudocker/services.yaml` : ce fichier ne doit
  jamais être versionné.
