#!/usr/bin/env python3
"""Réduit la géométrie GPT d'une image disque, sans toucher aux données.

Usage :
    python3 vm-gpt-shrink.py <image> <total_secteurs>

Exemple (85 Gio -> 5 Gio) :
    python3 vm-gpt-shrink.py debian.raw.new 10485760

Le script ne modifie que les structures GPT :
- `p1.last_lba` est ramené à `total - 40` (laisse 6 secteurs + le GPT de
  secours) ;
- `last_usable_lba` passe à `total - 34` et `alternate_lba` à `total - 1` ;
- le GPT de secours (entrées + en-tête) est réécrit en fin d'image ;
- le MBR protecteur est mis à jour ;
- tous les CRC32 sont recalculés.

Les GUID (disque, partitions, types) sont conservés : indispensable quand
`root=PARTUUID=...` et le fstab référencent les PARTUUID.

Prérequis : la partition 1 doit commencer au secteur 262144 (128 Mio), la
partition 15 (EFI) rester au secteur 2048, et le système de fichiers de p1
doit déjà avoir été rétréci (resize2fs) pour tenir dans la nouvelle taille.
"""
import os
import struct
import sys
import zlib

if len(sys.argv) != 3:
    sys.exit(__doc__)

path = sys.argv[1]
total = int(sys.argv[2])
S = 512
assert total > 4096

with open(path, "r+b") as f:
    f.seek(S)
    hdr = bytearray(f.read(S))
    assert hdr[:8] == b"EFI PART", "signature GPT absente"
    hsize = struct.unpack_from("<I", hdr, 12)[0]
    assert hsize == 92, hsize
    assert struct.unpack_from("<Q", hdr, 24)[0] == 1
    entries_lba = struct.unpack_from("<Q", hdr, 72)[0]
    n, esz = struct.unpack_from("<II", hdr, 80)
    assert entries_lba == 2 and n == 128 and esz == 128
    f.seek(entries_lba * S)
    entries = bytearray(f.read(n * esz))

    first, _last = struct.unpack_from("<QQ", entries, 32)
    assert first == 262144, first
    new_last = total - 40
    assert new_last < total - 34
    struct.pack_into("<Q", entries, 40, new_last)

    ecrc = zlib.crc32(entries) & 0xFFFFFFFF

    struct.pack_into("<Q", hdr, 32, total - 1)   # alternate_lba
    struct.pack_into("<Q", hdr, 48, total - 34)  # last_usable_lba
    struct.pack_into("<I", hdr, 88, ecrc)
    struct.pack_into("<I", hdr, 16, 0)
    struct.pack_into("<I", hdr, 16, zlib.crc32(bytes(hdr[:hsize])) & 0xFFFFFFFF)
    f.seek(S)
    f.write(hdr)
    f.seek(2 * S)
    f.write(entries)

    f.seek((total - 33) * S)
    f.write(entries)
    bh = bytearray(hdr)
    struct.pack_into("<Q", bh, 24, total - 1)     # my_lba
    struct.pack_into("<Q", bh, 32, 1)             # alternate
    struct.pack_into("<Q", bh, 72, total - 33)    # entries_lba
    struct.pack_into("<I", bh, 16, 0)
    struct.pack_into("<I", bh, 16, zlib.crc32(bytes(bh[:hsize])) & 0xFFFFFFFF)
    f.seek((total - 1) * S)
    f.write(bh)

    f.seek(0)
    mbr = bytearray(f.read(S))
    assert mbr[446 + 4] == 0xEE, "MBR protecteur absent"
    struct.pack_into("<I", mbr, 446 + 12, total - 1)
    f.seek(0)
    f.write(mbr)

    f.flush()
    os.fsync(f.fileno())

# ---- relecture de contrôle ----
with open(path, "rb") as f:
    f.seek(S)
    hdr = f.read(S)
    hs = struct.unpack_from("<I", hdr, 12)[0]
    assert hdr[:8] == b"EFI PART"
    alt = struct.unpack_from("<Q", hdr, 32)[0]
    lu = struct.unpack_from("<Q", hdr, 48)[0]
    el = struct.unpack_from("<Q", hdr, 72)[0]
    ecrc_h = struct.unpack_from("<I", hdr, 88)[0]
    hc = struct.unpack_from("<I", hdr, 16)[0]
    h2 = bytearray(hdr[:hs])
    struct.pack_into("<I", h2, 16, 0)
    assert hc == zlib.crc32(bytes(h2)) & 0xFFFFFFFF, "CRC en-tête primaire"
    f.seek(el * S)
    ent = f.read(128 * 128)
    assert zlib.crc32(ent) & 0xFFFFFFFF == ecrc_h, "CRC entrées"
    assert alt == total - 1 and lu == total - 34 and el == 2
    pl = struct.unpack_from("<Q", ent, 40)[0]
    assert pl == total - 40, pl

    f.seek((total - 1) * S)
    b = f.read(S)
    assert b[:8] == b"EFI PART"
    assert struct.unpack_from("<Q", b, 24)[0] == total - 1
    assert struct.unpack_from("<Q", b, 32)[0] == 1
    assert struct.unpack_from("<Q", b, 72)[0] == total - 33
    bh2 = bytearray(b[:hs])
    struct.pack_into("<I", bh2, 16, 0)
    assert struct.unpack_from("<I", b, 16)[0] == zlib.crc32(bytes(bh2)) & 0xFFFFFFFF, "CRC en-tête secours"

print(f"GPT patché : {total} secteurs ({total * 512} octets), p1 fin={total - 40}")
