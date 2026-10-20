# assets/ — fichiers auxiliaires du projet

## busybox : récupération à distance (aucun binaire embarqué)
`rudocker setup --install-busybox` télécharge le busybox statique officiel
adapté à l'architecture de l'hôte, puis matérialise un seed rootfs
(`<root>/seed/busybox/`) pour `create/run --offline` (zéro réseau ensuite).

Table vérifiée (HEAD 200 OK le 2026-10-12) :
- `x86_64` → `1.35.0-x86_64-linux-musl/busybox` (v1.35.0)
- `x86` → `1.35.0-i686-linux-musl/busybox` (v1.35.0)
- `aarch64` → `1.31.0-defconfig-multiarch-musl/busybox-armv8l` (v1.31.0)
- `arm` → `1.31.0-defconfig-multiarch-musl/busybox-armv7l` (v1.31.0)

Base : `https://busybox.net/downloads/binaries/`.
Surcharge : `RUDOCKER_BUSYBOX_URL` (voir `crates/core/src/busybox.rs`).

## Licence
BusyBox est sous **GPLv2**. Le binaire n'est jamais distribué avec rudocker :
il est téléchargé au runtime par l'utilisateur, donc le binaire `rudocker`
reste 100% Apache-2.0. (C'est aussi pourquoi on ne l'intègre pas via
`include_bytes!`.)
