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
`user`, `log`, `backend`, `autostart`, `restart`.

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

## Limites

- Le superviseur gère proot et bwrap ; les backends OCI (crun/runc) sont
  réservés au démon (`rudocker daemon`).
- Pas de politique de restart automatique sur crash : `restart: always` est
  enregistré mais l'application automatique reste à faire (le démon la
  couvre).
- Les secrets vivent dans `~/.rudocker/services.yaml` : ce fichier ne doit
  jamais être versionné.
