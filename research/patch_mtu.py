#!/usr/bin/env python3
"""Patch the TS6 beta server's internal voice-packet MTU gates.

Findings (6.0.0-beta14, build 2026-11-16, sha256 of original recorded below):
- Fast voice-forwarding path drops outgoing voice packets > 500 bytes:
    0xb2e7dc: cmp eax, 0x1f4 ; ja drop
- get_packet_mtu(is_v6) inlined as 500 (IPv4) / 1108 (IPv6) at several sites,
  guarding sends with an assert in packethandler_base.cpp.

Patch: raise every gate to 1536 (0x600). Max Opus payload 1275 + 16-byte
voice header = 1291 < 1536, and 1291 + 28 (UDP/IP) < 1500 real MTU.
"""
import hashlib, shutil, struct

SRC = "tsserver"
DST = "tsserver-patched"
NEW = 0x600  # 1536

# (vaddr, expected bytes, description)
SITES = [
    (0xb2e7dc, bytes.fromhex("3d f4 01 00 00"), "fast-path cmp eax,500"),
    (0xeca71c, bytes.fromhex("b9 f4 01 00 00"), "assert-gate mov ecx,500"),
    (0xeca721, bytes.fromhex("ba 54 04 00 00"), "assert-gate mov edx,1108"),
    (0xefc370, bytes.fromhex("b9 54 04 00 00"), "outgoing-voice mov ecx,1108"),
    (0xefc375, bytes.fromhex("ba f4 01 00 00"), "outgoing-voice mov edx,500"),
    (0xefd8a2, bytes.fromhex("b8 54 04 00 00"), "tooBig-helper mov eax,1108"),
    (0xefd8a7, bytes.fromhex("b9 f4 01 00 00"), "tooBig-helper mov ecx,500"),
    (0xefd8d6, bytes.fromhex("b8 54 04 00 00"), "send-path mov eax,1108"),
    (0xefd8db, bytes.fromhex("b9 f4 01 00 00"), "send-path mov ecx,500"),
    (0xefe562, bytes.fromhex("b8 54 04 00 00"), "fitsMtu mov eax,1108"),
    (0xefe567, bytes.fromhex("b9 f4 01 00 00"), "fitsMtu mov ecx,500"),
]

# Receive-side gate: IncomingPacket header validator (0xef6b20) compares the
# total packet size against a per-type uint16 MAX-size table in .rodata:
#   type 0 voice=500, 1 whisper=9000, 2/3 command=1108, 4-7=50, 8=1108.
# Voice packets > 500 bytes are silently dropped at the raw entry
# (Server_Packet_Handler vfunc[2], 0xec3e00) before dispatch.
# .rodata is identity-mapped (vaddr == file offset).
TABLE_SITES = [
    (0x297e30, struct.pack("<H", 500), struct.pack("<H", NEW), "max-size table: voice 500->1536"),
]

# .text: vma 0x9e5880, file offset 0x9e4880 (delta 0x1000)
DELTA = 0x1000

data = bytearray(open(SRC, "rb").read())
print("original sha256:", hashlib.sha256(bytes(data)).hexdigest())

for va, expect, desc in SITES:
    off = va - DELTA
    actual = bytes(data[off:off+5])
    assert actual == expect, f"{desc} @ {va:#x}: expected {expect.hex(' ')}, got {actual.hex(' ')}"
    opcode = actual[0]
    imm = struct.pack("<I", NEW)
    data[off+1:off+5] = imm
    print(f"patched {va:#x} ({desc}): {expect.hex(' ')} -> {opcode:02x} {imm.hex(' ')}")

for va, expect, new, desc in TABLE_SITES:
    off = va  # .rodata identity-mapped
    actual = bytes(data[off:off+len(expect)])
    assert actual == expect, f"{desc} @ {va:#x}: expected {expect.hex(' ')}, got {actual.hex(' ')}"
    data[off:off+len(new)] = new
    print(f"patched {va:#x} ({desc}): {expect.hex(' ')} -> {new.hex(' ')}")

open(DST, "wb").write(bytes(data))
shutil.copystat(SRC, DST)
print("patched sha256:", hashlib.sha256(bytes(data)).hexdigest())
print(f"wrote {DST}")
