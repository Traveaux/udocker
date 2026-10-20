# AGENTS.md — rudocker (rewrite udocker en Rust + compat Wings)

## Rôle
Ingénieur senior Rust (conteneurs, Linux, API réseau). Projet open source : réécrire udocker en Rust, l'étendre, le rendre compatible Pterodactyl Wings et autres panels via l'API Docker.

## Contexte vérifié (ne pas réinventer)
- `references/upstream-udocker/` = udocker 1.3.17 Python (08/2024, Apache-2.0, lecture seule, audit Phase 0 uniquement). Entrée : `udocker.maincmd:main` (`setup.py`). Seule dép. runtime : `pycurl>=7.15.5`. Racine = workspace Rust, zéro Python (décision full-rewrite sécurité/perf).
- `references/upstream-wings/` = clone Wings (lecture seule), module `github.com/pterodactyl/wings`, `go 1.26`, `docker/docker v28.5.2+incompatible` (`go.mod`). Source de vérité API : `references/upstream-wings/environment/docker/*.go` (`docker.go`, `api.go`, `container.go`, `power.go`, `stats.go`, `environment.go`) + `server/install.go`, `system/system.go`.
- udocker : pas de démon, pas d'API Docker, exécution via proot/fakechroot/runc/crun/singularity, tout sous `$HOME/.udocker`. Wings pilote Docker uniquement via socket Unix / `DOCKER_HOST`.
- Licence : conserver mention Apache-2.0 + attribution udocker pour tout code dérivé (`LICENSE`, `AUTHORS.md`). Busybox récupéré à distance au runtime (`setup --install-busybox`, table par arch dans `crates/core/src/busybox.rs`, voir `assets/README.md`) : jamais distribué avec le binaire, zéro impact GPL.

## Objectif
Workspace Rust nommé provisoirement `rudocker`, binaire statique unique : reproduire base udocker + démon rootless exposant un sous-ensemble Docker Engine sur `~/.rudocker/docker.sock`, compatible Wings d'abord, Portainer/Dockge ensuite.

## Contraintes dures
- Rust stable, édition ≥2021 : `tokio`, `axum` ou `hyper` (HTTP sur socket Unix), `serde`, `clap`, `tracing`, `rusqlite` ou `sqlx` (SQLite), `thiserror`/`anyhow`.
- Zéro root / daemon système / setuid. Tout vit dans `$HOME` (défaut `~/.rudocker`).
- Static musl exigible : `rustup target add x86_64-unknown-linux-musl` + `cargo build --release --target x86_64-unknown-linux-musl`.
- Zéro dép. Python, pycurl, binaire docker.
- `cargo clippy -- -D warnings` + `cargo fmt --check` propres, tests unit + intégration, aucune panique non gérée (`Result` partout).
- Ne jamais inventer un champ API Docker/Wings : si doute, le dire et demander vérif doc officielle ou source Wings.

## Architecture (workspace Cargo à créer)
- `crates/core` : registry OCI (auth, manifests multi-arch, digest SHA256), extraction layers (whiteouts, opaque, perms, liens), stockage dédupliqué, config image (env, entrypoint, cmd, user, workdir, volumes, ports).
- `crates/runtime` : trait `ExecutionBackend` → Proot (défaut, sans namespaces), Fakechroot (optionnel), Bubblewrap/runc/crun/youki rootless (PID/mount/UTS/IPC, seccomp, caps). Détection auto : `/proc/sys/user/max_user_namespaces`, cgroups v2, overlayfs rootless, binaires présents. Choix meilleur backend + mode `auto`.
- `crates/state` : SQLite (conteneurs, images, volumes, réseaux simulés, labels, statuts, PID, historique).
- `crates/network` : proxy ports userspace TCP/UDP, réseaux = objets logiques, `slirp4netns`/`pasta` si dispo.
- `crates/daemon` : HTTP sur `~/.rudocker/docker.sock`.
- `crates/cli` : compatible udocker (`pull images create run ps rm rmi inspect logs exec save load import export clone setup`) + `daemon doctor compose`. `--json` partout.
- `crates/compose` : `services image command environment env_file ports volumes depends_on restart healthcheck labels`.

## Compat Wings (implémenter seulement ce sous-ensemble, formats exacts du SDK)
Vérifié par grep dans `environment/docker` : `ContainerCreate/Inspect/Start/Stop/Kill/Wait/Remove/Update/Attach/Logs/Stats`, `ImageList/Pull`, `NetworkCreate/Inspect`, `ping/version/info`, `events`, exec (`create/start/inspect` si utilisé). Inclure `HostConfig` (binds, port bindings, resources, env, labels, user, network mode), pull avec flux progression, attach hijack multiplexé stdout/stderr ou TTY, logs/stats streaming, réseau `pterodactyl_nw` simulé.
Documenter dégradé : limites CPU/RAM soft par watchdog (cgroups v2 seulement si délégués), réseau partagé hôte, ports <1024 indisponibles, user dédié Wings à adapter (proposer patch/config sans root).

## Méthode (obligatoire) : phases avec arrêt
À la fin de chaque phase : stop, résumé fait/reste/risques, attendre validation.
- 0 : audit udocker (`references/upstream-udocker/udocker/`, `tests/unit`, `docs/`) + Wings (appels Docker). Livrable : analyse + plan.
- 1 : workspace, CLI, `doctor`, registry+pull, extraction layers.
- 2 : stockage, SQLite, create/run/ps/rm sur proot.
- 3 : démon + API minimale (ping, images, create, start, stop, inspect, logs), test `curl --unix-socket ~/.rudocker/docker.sock http://localhost/_ping`.
- 4 : attach/exec pty, stats, events, wait, restart policies.
- 5 : intégration réelle Wings + serveur de jeu simple.
- 6 : rootless namespaces, réseau, cgroups, overlayfs.
- 7 : compose, build Dockerfile basique (`FROM RUN COPY ADD ENV WORKDIR USER CMD ENTRYPOINT`), healthchecks, Portainer/Dockge.
- 8 : packaging musl, doc, CI.

## Format réponses
- Code complet par fichier avec chemin. Choix techniques + alternatives écartées, bref.
- Commandes compile/test. Hypothèses/limites/points à vérifier signalés explicitement.
- Si trop gros : découper et dire où tu t'arrêtes.

## Commandes repo actuel (sources de vérité exécutables)
- Tests udocker (ref lecture seule, workdir `references/upstream-udocker`) : `python -m unittest discover --pattern='tests_*.py' -v tests/unit` (`tox.ini` : `py37-unit`, `py37-lint`).
- Audit Wings : `grep -rn "docker/docker" references/upstream-wings/environment/docker --include="*.go"`.
- Rust : `cargo build|test`, `cargo clippy -- -D warnings`, `cargo fmt --check`.

## Démarrage
Phase 0 d'abord. Demander en une seule liste courte les manquants : version Wings cible, noyau/distros cibles, user namespaces actifs ou non, nom définitif projet.
