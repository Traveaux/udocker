# Paliers de privilèges (tiers) et replis

rudocker vise le même contrat de haut niveau à tous les niveaux de droits :
même CLI, même stockage d'images, même API Docker/Wings, même superviseur.
Ce qui change est le **palier** atteint sur l'hôte, détecté à l'exécution
(`rudocker doctor`, `--json`). Aucun palier n'essaie de contourner une
restriction noyau ou système (pas de setuid, pas d'évasion de namespace) :
quand une primitive manque, on descend d'un palier et on documente la limite.

## Échelle des paliers

| Palier | Mode | Backend | Détection | Isolation obtenue |
|---|---|---|---|---|
| 0 | `direct` | `direct` | toujours disponible | aucune isolation noyau ; le binaire est pris dans le rootfs, chemins absolus ouverts par l'invité = chemins hôtes |
| 1 | `proot` | `proot` | binaire proot dans `PATH` ou `~/.rudocker/bin/proot` (`setup --install-proot`) | chemins traduits en espace utilisateur (ptrace), faux root `-0` |
| 2 | `userns` | `native` | `unshare(CLONE_NEWUSER)` réellement autorisé (sonde) | user + mount + PID + UTS/IPC namespaces, `pivot_root`, `/proc` frais, `/dev` minimal, binds |
| 3 | `userns_cgroup` | `native` | palier 2 + cgroups v2 **réellement délégués** (fichiers `memory.max`/`cpu.max`/`pids.max` créables/inscriptibles dans le scope courant) | palier 2 + limites dures mémoire/CPU/PIDs |
| 4 | `root` | `native` | euid 0 **et** `CAP_SYS_ADMIN` effectif | namespaces sans userns, montages, cgroups, ports < 1024, `setuid`/uid arbitraire |

`--backend auto` (défaut) sélectionne le palier le plus haut disponible.
Un backend explicite (`direct`, `proot`, `native`, `bwrap`, `crun`, `runc`,
`youki`) n'est accepté que s'il est réellement disponible ; sinon erreur
explicite, jamais de repli silencieux.

## Matrice des capacités

`rudocker doctor` affiche pour le palier actif :
`Kernel` (fourni par le noyau), `Emulated` (espace utilisateur),
`Degraded` (fonctionne avec limite documentée), `Unavailable` (refus explicite).

| Capacité | 0 direct | 1 proot | 2 userns | 3 userns_cgroup | 4 root |
|---|---|---|---|---|---|
| Isolation FS | Degraded | Emulated | Kernel | Kernel | Kernel |
| Binds / volumes | Unavailable¹ | Emulated | Kernel | Kernel | Kernel |
| PID namespace | Unavailable | Unavailable | Kernel | Kernel | Kernel |
| UTS/IPC | Unavailable | Unavailable | Kernel | Kernel | Kernel |
| User namespace (uid 0) | Unavailable | Unavailable | Kernel | Kernel | Unavailable (euid 0 réel) |
| Limites dures | Degraded | Degraded | Degraded (watchdog) | Kernel | Kernel si cgroups v2 |
| Overlay CoW | Degraded | Degraded | Degraded | Degraded | Kernel si overlayfs |
| Réseau isolé | Unavailable | Unavailable | Unavailable | Unavailable | Unavailable |
| Publication `hôte≠conteneur` | Emulated (proxy) | Emulated (proxy) | Emulated (proxy) | Emulated (proxy) | Emulated (proxy) |
| Ports hôte < 1024 | Unavailable | Unavailable | Unavailable | Unavailable | Kernel |
| API Docker / Wings | Kernel | Kernel | Kernel | Kernel | Kernel |

¹ Seuls les binds dont le chemin hôte est identique au chemin conteneur sont
acceptés (avertissement explicite) ; un bind `hôte:conteneur` différent est
refusé avec un message demandant proot ou le palier natif.

## Exécution par palier

- **Palier 0 (`direct`)** : le binaire est résolu dans le rootfs (PATH invité),
  le cwd est dans le rootfs, l'environnement est filtré (`PATH`, `HOME`,
  `HOSTNAME`, variables du conteneur). Sans traduction de chemins ni
  namespaces, les chaînes shebang des scripts et les chemins absolus voient
  l'hôte : les images à binaire statique (ou loader copié dans le rootfs)
  fonctionnent, les images qui attendent `/usr/lib` du conteneur peuvent
  échouer. `--user` non-root n'est pas appliqué à ce palier.
- **Palier 1 (`proot`)** : comportement udocker classique, traduction de
  chemins par ptrace, fonctionne sans namespaces ni cgroups.
- **Palier 2 (`native`)** : ordonnanceur embarqué dans le binaire (aucun
  binaire externe) :
  1. helper `rudocker __internal-init <spec>` (mono-thread, `fork` sûr) ;
  2. enfant A : `unshare(CLONE_NEWUSER)` + `uid_map`/`gid_map` (uid demandé →
     euid hôte), `unshare(CLONE_NEWPID)` ;
  3. le parent applique les cgroups (palier ≥ 3) au PID hôte de A puis le
     débloque via un pipe ;
  4. PID 1 (B) : `unshare(NEWNS|NEWUTS|NEWIPC)`, propagation mount privée,
     `/proc` frais, `/sys` (sysfs ou repli bind si userns sans netns), `/dev`
     minimal (tmpfs + liens des nœuds hôte), binds utilisateur,
     `pivot_root`, hostname, `setuid`/`setgid`, `PR_SET_NO_NEW_PRIVS` ;
  5. l'invité tourne en enfant de B ; B et le parent relaient TERM/INT/HUP/QUIT
     (`procutil::wait_forward`), et `PR_SET_PDEATHSIG` évite les orphelins.
- **Palier 3 (`userns_cgroup`)** : identique au palier 2 ; le parent (resté
  dans le user namespace et le mount namespace de l'hôte) crée
  `/sys/fs/cgroup/<scope>/rudocker-<id>`, écrit `memory.max`,
  `memory.swap.max`, `cpu.max`/`cpu.weight`, `pids.max`, y place A
  (`cgroup.procs`), puis supprime le répertoire à la sortie. Toute écriture
  refusée est signalée sans bloquer le conteneur.
- **Palier 4 (`root`)** : même ordonnanceur sans `CLONE_NEWUSER` (nécessite
  euid 0 + `CAP_SYS_ADMIN`), permettant `mknod`, ports < 1024, uid/gid réels
  et overlayfs.

`rudocker build` (instruction `RUN`) utilise le même ordonnanceur : il résout
le palier avec `tier::resolve(auto)` et exécute le `RUN` via `native` (paliers
2/3/4), `proot` (palier 1) ou `direct` (palier 0) ; si aucun backend n'est
disponible, l'échec est explicite. Le palier 0 avertit que le `RUN` voit les
chemins absolus de l'hôte.

## Pourquoi ces limites

- Sans namespaces ni ptrace (palier 0), un processus utilisateur ne peut pas
  changer sa racine (`chroot` exige CAP_SYS_CHROOT) ni intercepter ses appels
  système : aucune isolation FS n'est possible sans contourner une restriction.
- sysfs ne se monte pas dans un user namespace dont le network namespace
  appartient à l'hôte : le palier natif lie `/sys` de l'hôte en repli (même
  vue que l'hôte, pas d'isolation supplémentaire) et l'affiche en avertissement.
- Les contrôleurs cgroups v2 ne sont utilisables que si le gestionnaire de
  session (systemd `Delegate=yes`, scope utilisateur) les a délégués : un
  simple droit de `mkdir` ne suffit pas, la sonde vérifie que les fichiers de
  contrôle existent et sont inscriptibles.
- Le réseau (netns, routage, sortie) reste partagé avec l'hôte à tous les
  paliers : aucun netns isolé n'est créé. En revanche, publier un port avec
  `host_port ≠ container_port` fonctionne à tous les paliers via un proxy
  userspace TCP/UDP (`rudocker-network`) qui écoute sur `0.0.0.0:<host_port>`
  et relaie vers `127.0.0.1:<container_port>` : dans le démon la tâche proxy
  vit dans le processus démon et est annulée à stop/kill/remove/restart ; dans
  `compose up` (chemin CLI local) un helper détaché `rudocker __net-proxy`
  s'arrête quand le PID conteneur meurt. Si `host_port == container_port`,
  aucun proxy n'est nécessaire (le processus invité binde directement le port
  dans le réseau partagé). Les collisions sont contrôlées au start. Comme le
  réseau est partagé, le port conteneur reste aussi joignable directement sur
  l'hôte et le conteneur n'a pas de NAT sortant dédié.

## Vérifier sur un hôte

```bash
rudocker doctor                       # palier actif, matrice, avertissements
rudocker doctor --json                # bloc "tier" structuré
rudocker run --backend=direct ...     # forcer le palier 0 (dégradé)
rudocker run --backend=native ...     # exiger le palier natif
rudocker setup --execmode=native <c>  # basculer un conteneur existant
```
