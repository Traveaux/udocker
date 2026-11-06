# rudocker — documentation

| Document | Contenu |
|---|---|
| [termux-migration.md](termux-migration.md) | Migration d'un dépôt udocker 1.3.17 (Termux/Android) vers rudocker, pitfalls, cutover, nettoyage |
| [service-supervisor.md](service-supervisor.md) | Superviseur : instances isolées, anti-doublon, autostart |
| [performance-udocker-vs-rudocker.md](performance-udocker-vs-rudocker.md) | Mesures comparatives udocker 1.3.17 / rudocker sur le même téléphone |
| [examples/services.example.yaml](examples/services.example.yaml) | Exemple de déclaration de services (valeurs fictives) |
| [vm-tcg-optimization.md](vm-tcg-optimization.md) | Optimisation d'une VM Debian sous QEMU/TCG sur Termux : 1 Go, disque 5 Gio, anti-surcharge, redémarrage EarnApp toutes les 8 h (document historique, VM supprimée) |
| [earnapp-rudocker.md](earnapp-rudocker.md) | EarnApp hors VM : conteneur proot, supervision 05:00/13:00/21:00, enregistrement du nouveau nœud, mesures, VM supprimée |

## Où vivent les données

| Quoi | Où | Pourquoi |
|---|---|---|
| Code | ce dépôt | source de vérité |
| Documentation | ce dépôt | demandée explicitement |
| Dépôt de données | `~/.rudocker` (téléphone) | conteneurs, images, base SQLite, services |
| Déclaration de services | `~/.rudocker/services.yaml` (téléphone, mode 600) | contient des secrets : **jamais** dans le dépôt |
| Logs de services | `~/service.log` (téléphone) | données d'exécution |

Règle : le dépôt git ne contient aucun secret. Les fichiers de service réels
restent sur la machine, seule leur structure (sans valeurs) est versionnée
dans `docs/examples/`.

## Commandes utiles (côté téléphone)

```bash
rudocker service ls                 # services + état réel + PID
rudocker service start <nom>...     # démarre (anti-doublon)
rudocker service stop <nom>...      # arrête (TERM invité puis proot)
rudocker service restart <nom>...   # stop + start
rudocker service start-all --autostart   # au boot
rudocker service logs <nom> -f      # logs temps réel
rudocker ps                         # conteneurs + état réel + PID
rudocker doctor                     # diagnostic hôte
```
