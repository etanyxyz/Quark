#!/usr/bin/env python3
"""Resolve RTTI name -> typeinfo -> vtable -> vfuncs via R_X86_64_RELATIVE relocs."""
import re, struct, subprocess, sys

data = open("tsserver", "rb").read()
hdr = subprocess.run(["objdump", "-h", "tsserver"], capture_output=True, text=True).stdout
secs = {}
for m in re.finditer(r"^\s*\d+\s+(\S+)\s+([0-9a-f]+)\s+([0-9a-f]+)\s+([0-9a-f]+)\s+([0-9a-f]+)", hdr, re.M):
    secs[m.group(1)] = (int(m.group(2),16), int(m.group(3),16), int(m.group(5),16))  # vma, lma, off

rsize, _, ro = secs[".rela.dyn"]
relocs = {}          # r_offset -> addend (RELATIVE only)
by_addend = {}       # addend -> [r_offset]
for i in range(0, rsize, 24):
    off, info, add = struct.unpack_from("<QQq", data, ro + i)
    if (info & 0xffffffff) == 8:  # R_X86_64_RELATIVE
        relocs[off] = add
        by_addend.setdefault(add, []).append(off)

for name_va in (int(a, 16) for a in sys.argv[1:]):
    s = data[name_va:name_va+70].split(b'\x00')[0].decode(errors='replace')
    print(f"=== RTTI name @ {name_va:#x}: {s}")
    for ti_name_field in by_addend.get(name_va, []):
        ti_va = ti_name_field - 8
        print(f"  typeinfo @ {ti_va:#x}")
        for vt_ti_slot in by_addend.get(ti_va, []):
            vptr = vt_ti_slot + 8
            print(f"    vtable address-point @ {vptr:#x}")
            for slot in range(14):
                slot_addr = vptr + slot * 8
                fva = relocs.get(slot_addr)
                if fva is None:
                    break
                print(f"      vfunc[{slot}] (+{slot*8:#x}) = {fva:#x}")
