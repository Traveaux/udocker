#!/data/bin/env python3
"""Génère ~/.rudocker/services.yaml à partir de restore-rudocker.sh.

Chaque ligne `nohup "$RUDOCKER_BIN" run ...` devient une service rudocker :
un conteneur (instance isolée) + commande + env + volumes + log.
La 2e occurrence d'un même conteneur devient une instance clonée
(clone_from) : rootfs propre, proot propre.
"""
import os
import re
import shlex
import sys

RESTORE = os.path.expanduser("~/rudocker-backup-20261020-143252/restore-rudocker.sh")
OUT = os.path.expanduser("~/.rudocker/services.yaml")

KNOWN = {
    "earnfm-client", "honeygain", "mindustry", "psclient", "repocket", "tm",
    "antgain-node",
}


def q(v):
    return '"' + v.replace("\\", "\\\\").replace('"', '\\"') + '"'


def parse_line(line):
    line = line.strip()
    if line.startswith("#"):
        line = line.lstrip("#").strip()
    prefix = 'nohup "$RUDOCKER_BIN" run '
    if not line.startswith(prefix):
        return None
    rest = line[len(prefix):]
    # Queue : >> "$HOME/x.log" 2>&1 & echo "..."
    m = re.search(r'>>\s+"(\$HOME/[^"]+)"\s+2>&1\s*&', rest)
    log = None
    if m:
        log = m.group(1).replace("$HOME", "~")
        rest = rest[: m.start()]
    args = shlex.split(rest)
    backend, user, workdir = "proot", None, None
    env, volumes = [], []
    i = 0
    while i < len(args):
        a = args[i]
        if a == "--backend" and i + 1 < len(args):
            backend = args[i + 1]
            i += 2
        elif a == "-u" and i + 1 < len(args):
            user = args[i + 1]
            i += 2
        elif a == "-w" and i + 1 < len(args):
            workdir = args[i + 1]
            i += 2
        elif a == "-e" and i + 1 < len(args):
            env.append(args[i + 1])
            i += 2
        elif a == "-v" and i + 1 < len(args):
            volumes.append(args[i + 1])
            i += 2
        else:
            break
    if i >= len(args):
        return None
    container = args[i]
    command = args[i + 1:]
    if container not in KNOWN:
        return None
    return {
        "container": container,
        "command": command,
        "env": env,
        "volumes": volumes,
        "workdir": workdir,
        "user": user,
        "log": log,
        "backend": backend,
    }


def main():
    if not os.path.exists(RESTORE):
        sys.exit("restore script introuvable: " + RESTORE)
    services = {}
    counts = {}
    with open(RESTORE) as fh:
        for line in fh:
            if "rudocker" not in line or " run " not in line:
                continue
            if line.strip().startswith("# ORPHELIN"):
                continue
            parsed = parse_line(line)
            if not parsed:
                continue
            name = parsed["container"]
            counts[name] = counts.get(name, 0) + 1
            if counts[name] == 1:
                svc_name = name
                container_ref = name
            else:
                svc_name = f"{name}-{counts[name]}"
                container_ref = None  # instance clonée (rootfs propre)
            services[svc_name] = (svc_name, container_ref, parsed)

    # Service arrêté (antgain-node) : déclaré mais pas d'autostart.
    with open(RESTORE) as fh:
        text = fh.read()
    m = re.search(r"ANTGAIN_API_KEY=(\S+)", text)
    antgain_key = m.group(1) if m else None
    if antgain_key:
        services["antgain-node"] = (
            "antgain-node",
            "antgain-node",
            {
                "container": "antgain-node",
                "command": ["/usr/local/bin/docker-cli-entrypoint.sh"],
                "env": [f"ANTGAIN_API_KEY={antgain_key}"],
                "volumes": [],
                "workdir": None,
                "user": None,
                "log": "~/antgain.log",
                "backend": "proot",
            },
        )

    lines = ["services:"]
    for svc_name in sorted(services):
        _, container_ref, p = services[svc_name]
        lines.append(f"  {svc_name}:")
        if container_ref:
            lines.append(f"    container: {q(container_ref)}")
        else:
            base = svc_name.rsplit("-", 1)[0]
            lines.append(f"    clone_from: {q(base)}")
        if p["command"]:
            lines.append("    command:")
            for c in p["command"]:
                lines.append(f"      - {q(c)}")
        if p["env"]:
            lines.append("    environment:")
            for e in p["env"]:
                lines.append(f"      - {q(e)}")
        if p["volumes"]:
            lines.append("    volumes:")
            for v in p["volumes"]:
                lines.append(f"      - {q(v)}")
        if p["workdir"]:
            lines.append(f"    workdir: {q(p['workdir'])}")
        if p["user"]:
            lines.append(f"    user: {q(p['user'])}")
        if p["log"]:
            lines.append(f"    log: {q(p['log'])}")
        lines.append(f"    backend: {q(p['backend'])}")
        lines.append("    autostart: " + ("true" if svc_name != "antgain-node" else "false"))
        lines.append('    restart: "unless-stopped"')
        lines.append("")

    os.makedirs(os.path.dirname(OUT), exist_ok=True)
    with open(OUT, "w") as fh:
        fh.write("\n".join(lines))
    os.chmod(OUT, 0o600)
    print(f"{OUT} : {len(services)} services")
    for s in sorted(services):
        print("  -", s)


if __name__ == "__main__":
    main()
