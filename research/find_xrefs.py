#!/usr/bin/env python3
"""Scan stripped PIE .text for RIP-relative LEA/MOV references to target addresses."""
import re, struct, subprocess, sys

BIN = "tsserver"

# parse sections from objdump -h
hdr = subprocess.run(["objdump", "-h", BIN], capture_output=True, text=True).stdout
secs = {}
for m in re.finditer(r"^\s*\d+\s+(\S+)\s+([0-9a-f]+)\s+([0-9a-f]+)\s+([0-9a-f]+)\s+([0-9a-f]+)", hdr, re.M):
    name, size, vma, lma, off = m.group(1), int(m.group(2),16), int(m.group(3),16), int(m.group(4),16), int(m.group(5),16)
    secs[name] = (vma, off, size)

text_vma, text_off, text_size = secs[".text"]
data = open(BIN, "rb").read()
text = data[text_off:text_off+text_size]

targets = {int(a, 16): label for a, label in (a.split(":", 1) for a in sys.argv[1:])}

hits = []
# LEA r64, [rip+disp32]: REX.W=48..4f, opcode 8d, modrm mod=00 rm=101
# MOV r64, [rip+disp32]: REX.W, opcode 8b, same modrm
for i in range(len(text) - 7):
    b0 = text[i]
    if not (0x48 <= b0 <= 0x4f):
        continue
    op = text[i+1]
    if op not in (0x8d, 0x8b):
        continue
    modrm = text[i+2]
    if (modrm & 0xC7) != 0x05:
        continue
    disp = struct.unpack_from("<i", text, i+3)[0]
    insn_vaddr = text_vma + i
    tgt = insn_vaddr + 7 + disp
    if tgt in targets:
        hits.append((insn_vaddr, tgt, targets[tgt], "LEA" if op == 0x8d else "MOV"))

for va, tgt, label, kind in sorted(hits):
    print(f"{va:#x} {kind} -> {tgt:#x}  {label}")
print(f"total hits: {len(hits)}")
