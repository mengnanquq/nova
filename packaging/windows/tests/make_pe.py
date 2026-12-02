#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
#
# 测试夹具：手工拼一个**最小但结构正确**的 PE32+，用来给 pe.py 做红/绿——
# 不联网、不依赖真实 DLL，导入/导出表的内容完全由命令行指定，期望值也就完全已知。
#
# 只覆盖 pe.py 读的那些字段（DOS/COFF/可选头、节表、导入表、导出表），不是通用 PE 生成器。
#
# 用法：
#   make_pe.py --out <path> [--machine x86_64|arm64]
#              [--dll <名字>]... [--export <符号>]...

import argparse
import struct
import sys

SECTION_RVA = 0x1000
FILE_ALIGN = 0x200
MACHINES = {"x86_64": 0x8664, "arm64": 0xAA64}


class Section:
    """一节裸数据，RVA = SECTION_RVA + 偏移。"""

    def __init__(self) -> None:
        self.buf = bytearray()

    def add(self, data: bytes, align: int = 1) -> int:
        while len(self.buf) % align:
            self.buf.append(0)
        off = len(self.buf)
        self.buf += data
        return off

    def rva(self, off: int) -> int:
        return SECTION_RVA + off


def build(machine: str, dlls: list[str], exports: list[str]) -> bytes:
    sec = Section()

    # ---- 导入表：每个 DLL 一个描述符 + ILT/IAT + 提示名表 ----
    descriptors = []
    for dll in dlls:
        name_off = sec.add(dll.encode("ascii") + b"\0")
        funcs = ["mpv_create"] if dll.lower().startswith("libmpv") else ["dummy_import"]
        hint_offs = [
            sec.add(struct.pack("<H", 0) + func.encode("ascii") + b"\0", 2) for func in funcs
        ]
        thunks = b"".join(struct.pack("<Q", sec.rva(h)) for h in hint_offs)
        thunks += struct.pack("<Q", 0)
        ilt_off = sec.add(thunks, 8)
        iat_off = sec.add(thunks, 8)
        descriptors.append((ilt_off, name_off, iat_off))
    desc_blob = b"".join(
        struct.pack("<IIIII", sec.rva(ilt), 0, 0, sec.rva(name), sec.rva(iat))
        for ilt, name, iat in descriptors
    )
    desc_blob += b"\0" * 20
    desc_off = sec.add(desc_blob, 4)
    import_dir = (sec.rva(desc_off), len(desc_blob))

    # ---- 导出表 ----
    export_dir = None
    if exports:
        dll_name_off = sec.add(b"fixture.dll\0")
        name_offs = [sec.add(name.encode("ascii") + b"\0") for name in exports]
        funcs_off = sec.add(b"\0" * 4 * len(exports), 4)
        names_off = sec.add(
            b"".join(struct.pack("<I", sec.rva(o)) for o in name_offs), 4
        )
        ords_off = sec.add(
            b"".join(struct.pack("<H", i) for i in range(len(exports))), 2
        )
        exp_blob = struct.pack(
            "<IIHHIIIIIII",
            0,  # Characteristics
            0,  # TimeDateStamp
            0,
            0,  # Major/Minor version
            sec.rva(dll_name_off),
            1,  # Base
            len(exports),
            len(exports),
            sec.rva(funcs_off),
            sec.rva(names_off),
            sec.rva(ords_off),
        )
        exp_off = sec.add(exp_blob, 4)
        export_dir = (sec.rva(exp_off), len(exp_blob))

    raw = bytes(sec.buf)
    size_of_raw = (len(raw) + FILE_ALIGN - 1) // FILE_ALIGN * FILE_ALIGN
    size_of_image = (SECTION_RVA + len(raw) + 0xFFF) // 0x1000 * 0x1000
    size_of_headers = 0x200

    dos = bytearray(0x80)
    dos[0:2] = b"MZ"
    struct.pack_into("<I", dos, 0x3C, 0x80)

    coff = struct.pack(
        "<HHIIIHH",
        MACHINES[machine],
        1,  # NumberOfSections
        0,
        0,
        0,
        240,  # SizeOfOptionalHeader（PE32+ 固定值）
        0x22,  # EXECUTABLE_IMAGE | LARGE_ADDRESS_AWARE
    )

    opt = b"".join(
        [
            struct.pack("<HBB", 0x20B, 14, 0),
            struct.pack("<IIIII", 0, 0, 0, 0x1000, 0x1000),
            struct.pack("<Q", 0x140000000),
            struct.pack("<II", 0x1000, FILE_ALIGN),
            struct.pack("<HHHHHH", 6, 0, 0, 0, 6, 0),
            struct.pack("<I", 0),
            struct.pack("<I", size_of_image),
            struct.pack("<I", size_of_headers),
            struct.pack("<I", 0),
            struct.pack("<HH", 2, 0),  # Subsystem=GUI
            struct.pack("<QQQQ", 0x100000, 0x1000, 0x100000, 0x1000),
            struct.pack("<II", 0, 16),
        ]
    )
    assert len(opt) == 112, f"可选头应是 112 字节，实际 {len(opt)}"
    dirs = bytearray(16 * 8)
    if export_dir:
        struct.pack_into("<II", dirs, 0, *export_dir)
    if import_dir:
        struct.pack_into("<II", dirs, 8, *import_dir)
    opt += bytes(dirs)
    assert len(opt) == 240, f"可选头应是 240 字节，实际 {len(opt)}"

    sechdr = struct.pack(
        "<8sIIIIIIHHI",
        b".rdata\0\0",
        len(raw),
        SECTION_RVA,
        size_of_raw,
        size_of_headers,
        0,
        0,
        0,
        0,
        0x40000040,  # CNT_INITIALIZED_DATA | MEM_READ
    )

    out = bytearray()
    out += dos
    out += b"PE\0\0"
    out += coff
    out += opt
    out += sechdr
    if len(out) > size_of_headers:
        raise SystemExit(f"头超过 SizeOfHeaders：{len(out)} > {size_of_headers}")
    out += b"\0" * (size_of_headers - len(out))
    out += raw
    out += b"\0" * (size_of_raw - len(raw))
    return bytes(out)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", required=True)
    parser.add_argument("--machine", default="x86_64", choices=sorted(MACHINES))
    parser.add_argument("--dll", action="append", default=[], help="导入的 DLL 名（可重复）")
    parser.add_argument("--export", action="append", default=[], help="导出符号（可重复）")
    args = parser.parse_args()
    data = build(args.machine, args.dll, args.export)
    with open(args.out, "wb") as handle:
        handle.write(data)
    return 0


if __name__ == "__main__":
    sys.exit(main())
