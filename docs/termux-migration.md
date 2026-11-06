# Migration udocker 1.3.17 → rudocker (Termux / Android)

Retour d'expérience complet : ce qui a été fait sur un Redmi 12C
(Termux, aarch64, Android 14), dans quel ordre, les pièges rencontrés et
le nettoyage final.

## 1. Principes

- **Ne jamais interrompre un service en cours** : on migre le *dépôt*, puis on
  bascule service par service (arrêt gracieux → relance).
- **`~/.udocker` reste intact** pendant toute la migration (source + repli).
- **Rien n'est écrit dans le dépôt udocker** : `rudocker migrate` est en
  lecture seule.
- **Zéro root** : tout reste sous `$HOME` (`~/.rudocker`).

## 2. Inventaire avant de commencer

```bash
udocker ps                      # conteneurs + état
udocker images
ls -la ~/.udocker/containers/*  # rootfs
pgrep -af proot                 # processus réels (et orphelins)
du -sh ~/.udocker               # volumétrie
```

Deux points d'attention sur Termux :

- `pgrep -x proot` **ne matche rien** (le nom de processus n'est pas
  `proot`). Utiliser `pgrep -f "^$PREFIX/bin/proot"` ou lire `/proc/*/cmdline`.
- `ps` de Termux n'accepte pas `-o PID` (majuscules) : `-o pid,ppid,args`.

Sauvegarde de l'état runtime avant coupure (PIDs, cmdlines, logs) : conserver
les `/proc/<pid>/cmdline` et les journaux de service, ce sont eux qui
permettent de reconstituer les commandes au lieu de les deviner.

## 3. Migration du dépôt

```bash
rudocker migrate                 # images + conteneurs + binaire proot
rudocker migrate --dry-run       # rapport, aucune écriture
```

Ce que fait `migrate` :

| Élément | Traitement |
|---|---|
| image v2 (manifest simple) | blobs copiés + sha256 vérifié, couches rejouées |
| image v2 (liste multi-arch) | sélection de l'arch de l'hôte via le manifeste enfant |
| image v1 locale (`ancestry` + `container.json`) | couches `.layer` appliquées base → sommet |
| conteneur | copie du `ROOT`, nom via symlink, `imagerepo.name` → référence image |
| binaire proot | `~/.udocker/bin/proot-*` ou `$PREFIX/bin/proot` → `~/.rudocker/bin/proot` |

### Piège : les placeholders `mode 000`

udocker remplace certains fichiers du rootfs par des **fichiers vides en mode
000** (`/etc/passwd`, `/etc/group`, `/etc/resolv.conf`, `/etc/ld.so.preload`),
car ils sont、提供 mounts à l'exécution. Une copie naive échoue avec
`Permission denied` et fait tomber tout le conteneur.

Traitement retenu (`crates/core/src/container.rs::copy_rootfs`) :

- fichier illisible → **fichier vide de mêmes permissions** + compteur ;
- dossier illisible → **dossier vide** de mêmes permissions ;
- les compteurs sont remontés dans le rapport de migration.

### Piège : `etc/passwd` / `etc/group`

Le contenu utile de ces fichiers est créé par udocker **au moment du run**
(il y injecte l'utilisateur et les groupes). Il n'est pas dans l'image.

Récupération implémentée : lecture de `/proc/*/cmdline` pour retrouver, pour
le conteneur concerné, le bind actif `-b <fichier>:/etc/passwd` et
`<fichier>:/etc/group`, puis copie de leur contenu dans le rootfs migré.
À défaut (conteneur arrêté, aucun bind actif), le placeholder vide est
conservé et signalé.

`/etc/resolv.conf` est restauré depuis l'hôte (`$PREFIX/etc/resolv.conf` sur
Termux, `/etc/resolv.conf` ailleurs).

### Piège : images d'une autre architecture

L'image `traffmonetizer/cli_v2` est **amd64** alors que le téléphone est
aarch64. udocker lance alors `proot -q qemu-x86_64`.

rudocker détecte l'architecture du binaire invité (en-tête ELF, `e_machine`),
résout les liens symboliques **dans le rootfs** et ajoute `-q qemu-<arch>`
si elle diffère de l'hôte. Le binaire qemu est cherché dans `$PREFIX/bin`
puis dans le `PATH`.

```bash
ls $PREFIX/bin/qemu-x86_64    # requis pour les images amd64
```

### Piège : `LD_PRELOAD` Termux

Termux injecte `LD_PRELOAD=libtermux-exec-ld-preload.so` dans les shells.
Ce preload réécrit les chemins passés à `execve` (`/bin/sh` →
`$PREFIX/bin/sh`) : **tout script du conteneur échoue** avec
`execve(...): No such file or directory` (ENOENT sur l'interpréteur).

Conséquence : `LD_PRELOAD`, `LD_LIBRARY_PATH` et `LD_AUDIT` sont retirés de
l'environnement du processus proot **avant** d'appliquer l'environnement du
conteneur (qui peut redéfinir `LD_LIBRARY_PATH`, comme le fait udocker).

Appliqué à :
- `rudocker run` (`crates/runtime/src/proot.rs::run`) ;
- le superviseur de services (`crates/cli/src/supervisor.rs`).

## 4. Bascule des services (cutover)

Le cutover se fait **service par service** : arrêt gracieux de l'ancien
proot, vérification, puis relance de la commande d'origine sous rudocker.

Ordre d'arrêt d'un service :

1. `SIGTERM` au **processus invité** (enfant du proot) → laisse le temps au
   service de vider son état (Java, clients de tunnel, etc.) ;
2. attente (10 à 20 s) de la disparition du proot ;
3. `SIGTERM` au proot, puis `SIGKILL` en dernier ressort ;
4. nettoyage des processus invités restants (orphelins après `SIGKILL`) ;
5. arrêt du parent Python `udocker` s'il est encore vivant.

### Nouvelle approche : le superviseur

Au lieu de `nohup` en dur, chaque service est déclaré dans
`~/.rudocker/services.yaml` puis piloté par rudocker
(voir [service-supervisor.md](service-supervisor.md)) :

- une instance = un conteneur (rootfs propre) + un proot ;
- le lanceur sort après le démarrage (pas de processus résident) ;
- le PID est enregistré, l'état est lu dans `/proc` ;
- anti-doublon : démarrage refusé si un proot tourne déjà sur ce rootfs ;
- autostart : `rudocker service install-boot` (Termux:Boot ou systemd user).

## 5. Pièges métier rencontrés

| Symptôme | Cause | Solution |
|---|---|---|
| `execve("/usr/local/bin/pslauncher"): No such file or directory` | `LD_PRELOAD` Termux | nettoyer `LD_PRELOAD` du processus proot |
| `Please choose a different device name. Device with this name is already active.` | session Honeygain encore active côté serveur | attendre ~4 min après l'arrêt de l'ancienne instance |
| `PacketStream allows packeting from 1 client per IP address.` | session PacketStream encore active | transitoire : le client repart seul |
| timeouts WebSocket vers `socket-prod.earn.fm` | réseau / filtrage opérateur | indépendant de la migration (présent avant) |
| `Network is unreachable` (IPv6) sur repocket | pas de route IPv6 sur le réseau | le client bascule en IPv4 |

## 6. Vérifications

```bash
rudocker service ls      # chaque service : running + PID
rudocker ps              # conteneurs + état réel
pgrep -af proot          # proot réels (rootfs .rudocker)
rudocker service logs <nom> -n 20
```

L'état « running » est déduit de la présence d'un proot dont `-r` pointe sur
le rootfs du conteneur (`crates/runtime/src/proot.rs::pids_for_rootfs`).
Un proot **zombie** (invité mort, parent non récolteur) n'est pas considéré
comme actif.

## 7. Nettoyage final

Une fois rudocker opérationnel et udocker inutile :

```bash
# 1. arrêter les processus encore rattachés à l'ancien dépôt
pgrep -af "\.udocker/containers"     # orphelins non restaurables
kill <pid>...

# 2. supprimer l'ancien dépôt et la sauvegarde
rm -rf ~/.udocker
rm -rf ~/rudocker-backup-<date>

# 3. retirer l'implémentation Python
rm -f $PREFIX/bin/udocker-1.3.17
rm -rf $PREFIX/lib/python3.*/site-packages/udocker

# 4. le wrapper `udocker` → `rudocker` peut être conservé (alias)
```

⚠️ Avant de supprimer `~/.udocker`, vérifier que :

- les 7 images sont bien dans `~/.rudocker` (`rudocker images`) ;
- les conteneurs migrés s'exécutent (`rudocker service ls` + logs) ;
- la déclaration `~/.rudocker/services.yaml` contient tous les secrets
  nécessaires au redémarrage (elle est **hors du dépôt git**).

Gains mesurés après nettoyage : ~1,3 Go libérés et plus aucun processus
Python résident.

## 8. Nettoyage de l'environnement Termux

Après bascule, l'environnement contenait beaucoup de fatrans :

| Élément | Poids | Décision |
|---|---|---|
| `rust` + `rust-std` + `clang` + `llvm` + `lld` + `libcompiler-rt` + `ndk-sysroot` | ~920 Mo | **supprimés** (toolchain de compilation : le binaire rudocker est statique, compilé hors téléphone) |
| `udocker` (paquet dpkg Python) + `python-pip` | ~10 Mo | **supprimés** (remplacés par rudocker) |
| `make`, `pkg-config` | 1 Mo | supprimés (autres, devenus orphelins) |
| `~/.cache/go-build` | 343 Mo | **supprimé** (Go n'est plus installé) |
| `$PREFIX/tmp/udocker-*-passwd|group` | 12 Mo | supprimés (reliquats de l'ancien udocker) |
| `~/.udocker` + sauvegarde de migration | 1,3 Go | supprimés |
| `python` (25 Mo) | 25 Mo | **conservé** : `glib` en dépend, `glib` est requis par `qemu-system` |
| `libllvm` (166 Mo) | 166 Mo | **conservé** : `mesa` en dépend, `mesa` est requis par `qemu-system` |
| `qemu-common` + `qemu-system-aarch64` + mesa/gst/… | ~460 Mo | **conservés** : la VM Debian de l'utilisateur (`~/vm/launcher.sh`) en dépendait |

> **Note (2026-11-03)** : la VM a été supprimée après migration d'EarnApp
> vers un conteneur `rudocker`. Les paquets QEMU/mesa listés ci-dessus ne
> sont plus nécessaires et peuvent être désinstallés (~460 Mo) ; ils ne
> l'ont pas été lors de ce nettoyage.

Vérification des dépendances avant suppression (Termux) :

```bash
apt-cache rdepends --installed <paquet>   # qui dépend de ce paquet ?
dpkg-query -Wf '${Installed-Size}\t${Package}\n' | sort -rn | head -20
```

⚠️ Piège : `apt-get uninstall` n'existe pas sur Termux (c'est `apt-get remove`),
et `apt-get -s` (simulation) n'est pas accepté avec les autres options :
utiliser `apt-cache rdepends` pour raisonner avant de supprimer.

### Cache d'images : purge et reconstruction

`~/.rudocker` contient trois choses : les conteneurs (rootfs, nécessaires),
les blobs (`layers/`, source de vérité des images) et les rootfs **extraits**
(`extracted/`, 726 Mo, uniquement utiles pour *créer* un conteneur).

`rudocker prune` supprime `extracted/` : le rootfs est reconstruit à la
demande depuis les blobs locaux lors du prochain `rudocker create`
(`Store::ensure_extracted`), sans réseau (~9 s pour l'image la plus grosse).

### Rootfs des conteneurs arrêtés : purge et restauration

Chaque conteneur retient sa **provenance** (`ContainerSpec.source` :
`image/<référence>` ou `clone/<id conteneur>`).

```bash
rudocker prune --containers     # supprime le rootfs des conteneurs arrêtés
rudocker ps                     # statut « absent » pour ceux-là
rudocker restore antgain-node   # reconstruit le rootfs (image ou clone)
```

La reconstruction est **locale** (blobs `layers/`, jamais de réseau) et
automatique : `rudocker run <conteneur>` et `rudocker service start <nom>`
restaurent le rootfs s'il manque, au lieu d'échouer. Seuls les conteneurs
**arrêtés** sont purgés (un conteneur en cours d'exécution garde son rootfs).

Mesuré : 118 Mo libérés pour `antgain-node`, restauration en ~4 s.

⚠️ Le rootfs restauré vient de l'**image** : les modifications locales du
conteneur (fichiers d'état, identifiants) ne sont pas conservées. Pour une
instance cloner, le clone est restauré depuis le conteneur source s'il
existe encore, sinon depuis l'image.

