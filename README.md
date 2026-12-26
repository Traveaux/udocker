# rudocker — conteneurs rootless + démon compatible Docker/Pterodactyl Wings

Réécriture en Rust d'[udocker](https://github.com/indigo-dc/udocker) (Apache-2.0),
étendue avec un **démon rootless** exposant un sous-ensemble de l'API Docker Engine
sur `~/.rudocker/docker.sock`. Zéro root, zéro daemon système, binaire statique unique.

```
udocker pull/create/run (sans root) + dockerd (API : Wings, Portainer, Dockge)
```

## Démarrage rapide

```bash
# Compiler (nécessite Rust stable)
cargo build --release
# ou statique musl (~12 Mo strippé) :
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl

# Outils d'exécution embarqués (une fois, ~50 Mo téléchargés)
rudocker setup --install-proot     # proot statique (prioritaire, sans namespaces)
rudocker setup --install-busybox   # busybox statique + seed rootfs offline

# Base
rudocker pull busybox
rudocker create --name demo busybox
rudocker run demo /bin/echo hello
rudocker run --image --rm busybox /bin/echo hello   # pull + run éphémère
rudocker run --offline --image --rm busybox /bin/sh # zéro réseau (seed embarqué)
rudocker ps | images | rm | rmi | inspect | exec | doctor
rudocker prune                    # purge le cache d'images (reconstruit à la demande)
rudocker prune --containers        # purge les rootfs des conteneurs arrêtés
rudocker restore <conteneur>      # reconstruit un rootfs purgé

# Superviseur de services (instances isolées, anti-doublon, autostart)
rudocker service apply -f ~/.rudocker/services.yaml  # déclare les services
rudocker service ls                                  # état réel + PID
rudocker service start|stop|restart <nom>...
rudocker service start-all --autostart                # au boot
rudocker service install-boot                         # Termux:Boot / systemd user
rudocker clone <conteneur> --name <nom>              # instance isolée

# Démon (compatible Wings : DOCKER_HOST=unix://$HOME/.rudocker/docker.sock)
rudocker daemon
curl --unix-socket ~/.rudocker/docker.sock http://localhost/_ping
curl --unix-socket ~/.rudocker/docker.sock http://localhost/v1.44/version

# Compose & build
rudocker compose -f docker-compose.yml up      # up/down/ps/logs
rudocker build -t monapp:1.0 ./contexte
```

Tout vit sous `~/.rudocker` (surchargé par `--repo` / `RUDOCKER_DIR`).
`--json` global pour scripts. `rudocker doctor` diagnostique l'hôte.

## Paliers de privilèges (`--backend auto|direct|proot|native|bwrap|crun|runc|youki`)

| Palier | Backend | Isolation | Quand |
|---|---|---|---|
| 0 `direct` | `direct` | aucune (exécution dégradée, binds refusés) | dernier recours sans proot ni userns |
| 1 `proot` | `proot` | traduction de chemins userspace (ptrace) | proot dispo (`setup --install-proot`) |
| 2 `userns` | `native` | userns + mount/PID/UTS/IPC + `pivot_root` | `unshare(CLONE_NEWUSER)` autorisé |
| 3 `userns_cgroup` | `native` | palier 2 + cgroups v2 délégués (limites dures) | contrôleurs réellement délégués |
| 4 `root` | `native` | euid 0 + `CAP_SYS_ADMIN` (ports <1024, overlay, uid réels) | root complet |
| — | `bwrap`/`crun`/`runc`/`youki` | OCI externe (userns) | binaire présent |

`auto` choisit le palier le plus haut réellement disponible ; `doctor` affiche
le palier actif, la matrice des capacités et les avertissements. Un backend
explicite indisponible échoue explicitement (pas de repli silencieux).
Détails : [docs/tiers.md](docs/tiers.md).

## Compatibilité vérifiée

**Wings** (client `docker/docker v28.5.2`, API négociée 1.44, testé e2e) :
ping/version/info, `NetworkInspect/Create` (`pterodactyl_nw` simulé),
`ImagePull` (flux progression) + fallback `ImageList`, `ContainerCreate`
(`HostConfig` complet), Inspect/Start/Stop(`t`)/Kill/Wait/Remove/Update,
Attach bidirectionnel (101/Upgrade, TTY brut), Logs, Stats, Events.
`DOCKER_HOST=unix:///home/user/.rudocker/docker.sock` suffit
(boot panel non testé ici — prévoir un panel pour la qualif finale).

**Portainer/Dockge** : + restart/rename/top, images inspect/remove/prune,
volumes CRUD, networks list, `/auth` (accepté, sans compte),
`containers/json` (all/limit/filtres), prune, exec.

**Registry OCI** : auth Bearer (Docker Hub, ghcr, quay, miroirs type
`mirror.gcr.io`), manifests multi-arch, couches `tar+gzip`, `tar+zstd` et tar
brut (format déduit du magic, pas du mediaType), whiteouts/opaque, perms, liens.

## Migration depuis udocker 1.3.17 (Termux / Android)

`rudocker migrate` importe un dépôt udocker 1.3.17 dans `~/.rudocker`.
La source (`~/.udocker`) n'est **jamais** modifiée.

```bash
rudocker migrate            # images + conteneurs + binaire proot
rudocker migrate --dry-run  # rapport sans écriture
```

- images v2 (manifest simple ou liste multi-arch) et v1 locales
  (`ancestry` + `container.json`) ;
- conteneurs : copie du `ROOT` (hardlinks préservés, placeholders `mode 000`
  copiés en fichiers vides), nom via symlink, `etc/passwd`/`etc/group`
  restaurés depuis les binds du proot actif, `etc/resolv.conf` depuis l'hôte ;
- binaire proot de `~/.udocker/bin` (ou `$PREFIX/bin/proot`) réutilisé.

Spécificités Termux (aarch64) :

- image `amd64` : `proot -q qemu-x86_64` ajouté automatiquement (détection de
  l'ELF du binaire invité) ;
- `proot` lie `$PREFIX/etc/resolv.conf` automatiquement ;
- `LD_PRELOAD`, `LD_LIBRARY_PATH` et `LD_AUDIT` sont retirés de l'environnement
  du processus proot : le preload Termux réécrit les chemins et casse le loader ;
- `rudocker ps` affiche l'état réel (présence d'un `proot -r <rootfs>`) et le
  PID, y compris pour des conteneurs lancés par `nohup` hors du démon ;
- `SIGPIPE` est rétabli côté CLI (`rudocker images | head` ne panique pas).

Scripts de reprise fournis avec la sauvegarde : `restore-rudocker.sh` (relance
via rudocker) et `restore-udocker.sh` (retour à `udocker-1.3.17`).

## Superviseur de services

`rudocker service` transforme un conteneur en service piloté : une instance =
un conteneur (rootfs propre) + un proot, un PID enregistré, un état lu dans
`/proc`.

- **anti-doublon** : démarrage refusé si un proot tourne déjà sur ce rootfs
  (y compris lancé à la main) + verrou `flock` par service ;
- **autostart** : `rudocker service install-boot` (script Termux:Boot ou unité
  systemd utilisateur) ;
- **détachement** : `setsid` + log fichier → le CLI sort, aucun lanceur
  résident (≈ 20 Mo économisés par service) ;
- **arrêt gracieux** : TERM de l'invité, puis TERM/KILL du proot.

Détail : [docs/service-supervisor.md](docs/service-supervisor.md).

## Documentation

- [docs/README.md](docs/README.md) — index
- [docs/termux-migration.md](docs/termux-migration.md) — migration udocker 1.3.17 (Termux), pièges, cutover, nettoyage
- [docs/service-supervisor.md](docs/service-supervisor.md) — superviseur de services
- [docs/performance-udocker-vs-rudocker.md](docs/performance-udocker-vs-rudocker.md) — mesures comparatives
- [docs/examples/services.example.yaml](docs/examples/services.example.yaml) — déclaration de services (sans secrets)

## Dégradés connus (documentés, pas cachés)

- Limites CPU/RAM **soft** sans cgroups délégués ; watchdog uniquement si délégués.
- Réseau = hôte partagé (pas d'isolation netns/NAT sortant) ; ports publiés
  `hôte≠conteneur` relayés par proxy userspace TCP/UDP (`hôte → 127.0.0.1:
  conteneur`, processus démon ou helper `__net-proxy` pour compose) ; ports
  hôte <1024 refusés hors root ; conflits détectés au start (500).
- `t=-1` (stop infini Docker) capé à 30 s ; SIGTERM peu propagé sous proot.
- Attach non-TTY : stdout/stderr fusionnés (framés stream 1) ; pas de vrai pty
  (TTY = framing brut, suffisant pour Wings/xterm.js).
- Exec ids en mémoire (perdus au redémarrage) ; events idem (1000 derniers).
- Build : 1 couche squashée, pas de cache, pas de multi-stage (dernier FROM),
  pas de `.dockerignore` ; RUN via le backend résolu par palier (`native` 2/3/4,
  `proot` 1, `direct` 0 dégradé).
- Overlayfs : tentative CoW, repli copie hardlinks (×100 mesuré sur busybox).
- `setup` réseau (proot/busybox) : un téléchargement, ensuite offline OK.
- `rudocker start/stop` ne pilotent pas les conteneurs lancés hors démon
  (arrêt manuel via le PID affiché par `rudocker ps`).

## Architecture (workspace Cargo)

```
crates/core     registry OCI + extraction (whiteouts) + store + image config
crates/runtime  paliers 0..4 (direct/proot/natif/cgroups/root), bwrap/OCI, spec OCI
crates/state    SQLite (images, conteneurs, lifecycle, restart, config)
crates/network  ports (parse, conflit, proxy userspace TCP/UDP), réseaux logiques
crates/daemon   axum sur socket Unix (routes ci-dessus + stats/events/health)
crates/build    Dockerfile (FROM/RUN/COPY/ADD/ENV/… + HEALTHCHECK)
crates/compose  compose (parse/order/env/interpolation + up/down/ps/logs)
crates/cli      binaire `rudocker` (+ superviseur de services)
references/     sources d'audit en lecture seule (udocker 1.3.17, Wings)
docs/           documentation (migration Termux, superviseur, performances)
```

## Qualité

```bash
cargo test                              # ~51 tests unitaires
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

## Licence

Apache-2.0 (`LICENSE`), attribution udocker (`AUTHORS.md`) conservée pour les
concepts dérivés. BusyBox/proot récupérés au runtime par l'utilisateur
(non distribués) : binaire `rudocker` 100 % Apache-2.0 (voir `assets/README.md`).
