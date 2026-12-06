#!/usr/bin/env python3
"""Scan .text for CMP instructions with immediates of interest."""
import re, struct, subprocess, sys

BIN = "tsserver"
hdr = subprocess.run(["objdump", "-h", BIN], capture_output=True, text=True).stdout
m = re.search(r"\.text\s+([0-9a-f]+)\s+([0-9a-f]+)\s+([0-9a-f]+)\s+([0-9a-f]+)", hdr)
size, vma, lma, off = (int(m.group(i), 16) for i in (1, 2, 3, 4))
data = open(BIN, "rb").read()
text = data[off:off+size]

wanted = {484, 485, 486, 487, 488, 512, 511, 513, 500, 0x1e4, 0x1e5, 0x200, 1024, 1275, 1276}
hits = []
for i in range(len(text) - 6):
    b = text[i]
    # cmp eax, imm32
    if b == 0x3D:
        imm = struct.unpack_from("<I", text, i+1)[0]
        if imm in wanted:
            hits.append((vma+i, f"cmp eax, {imm:#x}"))
    # 81 /7 imm32 (cmp r/m32, imm32)
    elif b == 0x81:
        modrm = text[i+1]
        if (modrm & 0x38) == 0x38 and (modrm & 0xC0) == 0xC0:
            imm = struct.unpack_from("<I", text, i+2)[0]
            if imm in wanted:
                reg = modrm & 7
                hits.append((vma+i, f"cmp r{reg}d, {imm:#x}"))
    # REX.W 81 /7 (cmp r64, imm32)
    elif 0x48 <= b <= 0x4F and text[i+1] == 0x81:
        modrm = text[i+2]
        if (modrm & 0x38) == 0x38 and (modrm & 0xC0) == 0xC0:
            imm = struct.unpack_from("<I", text, i+3)[0]
            if imm in wanted:
                hits.append((vma+i, f"cmpq (rex={b:#x}) reg{modrm&7}, {imm:#x}"))
    # 66 3d / 66 81 /7: cmp r16, imm16
    elif b == 0x66 and text[i+1] == 0x3D:
        imm = struct.unpack_from("<H", text, i+2)[0]
        if imm in wanted:
            hits.append((vma+i, f"cmp ax, {imm:#x}"))
    elif b == 0x66 and text[i+1] == 0x81:
        modrm = text[i+2]
        if (modrm & 0x38) == 0x38 and (modrm & 0xC0) == 0xC0:
            imm = struct.unpack_from("<H", text, i+3)[0]
            if imm in wanted:
                hits.append((vma+i, f"cmp r16, {imm:#x}"))

for va, desc in hits:
    print(f"{va:#x}: {desc}")
print(f"total: {len(hits)}")
