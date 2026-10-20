# udocker 1.3.17 vs rudocker — mesures réelles

Conditions de mesure : Redmi 12C, **Termux**, Android 14, **aarch64**,
udocker 1.3.17 (Python 3.14) contre rudocker 0.1.0 (Rust, binaire statique
musl), même téléphone, même dépôt de conteneurs, 3 exécutions, meilleure
valeur retenue.

## 1. Lancement du lanceur (CLI)

| Commande | Durée | Pic RSS |
|---|---|---|
| `rudocker ps` | **41 ms** | **13,2 Mo** |
| `udocker-1.3.17 ps` | 371 ms | 22,3 Mo |
| `rudocker run earnfm-client /bin/echo x` | **46 ms** | **13,2 Mo** |
| `udocker-1.3.17 run earnfm-client /bin/echo x` | 445 ms | 22,4 Mo |

- **9 à 10× plus rapide** sur les opérations CLI : l'interpréteur Python
  (import de `pycurl`, `argparse`, scan du dépôt) domine le temps de
  démarrage de udocker ; rudocker est un binaire statique qui démarre en
  quelques millisecondes.
- **~40 % de mémoire en moins** au pic (13 Mo contre 22 Mo) : Python +
  `pycurl` + modules UD.

## 2. Empreinte en fonctionnement (services actives)

| | udocker 1.3.17 | rudocker |
|---|---|---|
| processus resident par service | 1 Python (`udocker run …`) + 1 proot | 1 proot |
| RSS du lanceur | ~20 Mo (interpréteur Python) | **0** (le CLI quitte) |
| RSS du proot | ~4 Mo | ~4 Mo (identique) |
| total pour 7 services | ~170 Mo (7 Python + 7 proot) | ~28 Mo (7 proot) |

Mesure directe sur l'ancien déploiement : 7 processus `python3.14` resident
(un par conteneur) pour 7 services ; après bascule : **0**.

## 3. Performance d'exécution dans le conteneur

**Identique.** Le moteur d'exécution est le même : `proot` (mêmes options,
même surcharge ptrace). rudocker ne change rien à l'exécution de l'invité :
CPU, mémoire et I/O du service sont ceux de proot.

Ce que rudocker change :

- **temps de démarrage** d'un service (46 ms au lieu de 445 ms) : utile au
  boot où 7 services démarrent en série ;
- **empreinte mémoire** : ~20 Mo économisés par service ;
- **absence de lanceur résident** : moins de processus, moins de surface
  (un plantage du lanceur ne tue plus les services).

## 4. Ce que rudocker ne fait pas (encore) mieux

| Domaine | udocker | rudocker |
|---|---|---|
| API Docker / Wings | absent | démon + socket Unix (Phase 3+) |
| `attach` / `exec` interactif | oui | démon : attach multiplexé ; CLI : exec |
| restart policies | non | `restart:` enregistré, application à faire |
| supervision (crash → restart) | non | non (démon à terme) |
| ports réseau isolés | non | non (réseau hôte partagé) |
| cgroups / limites dures | non | non (limites soft) |

## 5. Verdict

- **Consommation mémoire** : rudocker est **nettement plus léger** (≈ 9× moins
  de mémoire résidente pour 7 services : 28 Mo contre ~170 Mo).
- **Performance d'exécution** : **équivalente** (même proot).
- **Performance du lanceur** : rudocker est **6 à 10× plus rapide**.
- **Fiabilité** : le lanceur Python d'udocker reste resident et peut tuer le
  service s'il meurt ; avec rudocker, le service est adopté par `init`.

Conclusion : oui, rudocker consomme moins et démarre plus vite ; l'écart de
performance *à l'intérieur* du conteneur est nul, et c'est le moteur
`proot` qui fixe la limite.
