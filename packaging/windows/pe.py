#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 Nova contributors
"""PE 解析（只用 Python 标准库）：机器类型、导入表、导出表。

打包脚本要回答三个问题，而 Windows runner 上不保证有 dumpbin / objdump：

  1. 这个文件是不是 x86_64（拿错架构的 DLL 链接，报错会很难懂）；
  2. 它依赖哪些 DLL（依赖闭包：包内 + System32 必须全部解析得到）；
  3. 它导出哪些符号（从 DLL 生成 MSVC 导入库要用的 .def）。

只 mmap 只读，不执行、不修改被解析的文件。子命令：

  pe.py machine <file> [--expect x86_64|arm64|i386]
  pe.py imports <file> [<file>...]
  pe.py exports <file>
  pe.py def <file> [--name <LIBRARY 名>]
  pe.py closure <file> [<file>...] --bundle <dir> [--bundle <dir>...]
                                   --system <dir> [--system <dir>...]

闭包语义：先在 `--bundle`（我们随包发的目录）里找，找到就**递归**继续解析；
找不到再在 `--system`（系统目录）里找，找到只验存在、**不再往下递归**——系统自己的
依赖由系统保证，把整张系统图拉进来只会因为某个非 PE 的杂项文件误报。两处都找不到
就报未解析。

退出码：0 成功；1 用法 / 解析错误；2 闭包里有未解析的依赖。
"""

from __future__ import annotations

import argparse
import mmap
import os
import struct
import sys

MACHINES = {0x8664: "x86_64", 0xAA64: "arm64", 0x14C: "i386"}

# IMAGE_DIRECTORY_ENTRY_EXPORT / _IMPORT
DIR_EXPORT = 0
DIR_IMPORT = 1

MAX_ENTRIES = 4096


class PeError(Exception):
    """解析失败：文件不是 PE、或字段读不出来。"""


class Pe:
    """最小 PE 读取器：段表 + 两个数据目录。"""

    def __init__(self, path: str) -> None:
        self.path = path
        handle = open(path, "rb")
        self._handle = handle
        try:
            self._mm = mmap.mmap(handle.fileno(), 0, access=mmap.ACCESS_READ)
        except ValueError as error:
            handle.close()
            raise PeError(f"{path}：空文件，读不出 PE 头") from error
        self._parse_headers()

    def close(self) -> None:
        self._mm.close()
        self._handle.close()

    # -- 基本读取 ----------------------------------------------------------
    def u16(self, off: int) -> int:
        return struct.unpack_from("<H", self._mm, off)[0]

    def u32(self, off: int) -> int:
        return struct.unpack_from("<I", self._mm, off)[0]

    def _parse_headers(self) -> None:
        data = self._mm
        if len(data) < 0x40 or data[:2] != b"MZ":
            raise PeError(f"{self.path}：没有 MZ 头，不是 PE 文件")
        pe_off = self.u32(0x3C)
        if pe_off + 24 > len(data) or data[pe_off : pe_off + 4] != b"PE\0\0":
            raise PeError(f"{self.path}：没有 PE 签名，不是 PE 文件")
        coff = pe_off + 4
        self.machine = self.u16(coff)
        section_count = self.u16(coff + 2)
        opt_size = self.u16(coff + 16)
        opt = coff + 20
        magic = self.u16(opt)
        if magic == 0x20B:  # PE32+
            dir_off = opt + 112
        elif magic == 0x10B:  # PE32
            dir_off = opt + 96
        else:
            raise PeError(f"{self.path}：未知可选头 magic {magic:#x}")
        self._dir_off = dir_off
        self._sections = []
        sec = opt + opt_size
        for index in range(section_count):
            off = sec + index * 40
            if off + 40 > len(data):
                raise PeError(f"{self.path}：段表越界")
            virtual_size, virtual_addr, raw_size, raw_ptr = struct.unpack_from(
                "<IIII", data, off + 8
            )
            self._sections.append((virtual_addr, virtual_size, raw_ptr, raw_size))

    def _directory(self, index: int) -> tuple[int, int]:
        off = self._dir_off + index * 8
        if off + 8 > len(self._mm):
            raise PeError(f"{self.path}：数据目录越界")
        return struct.unpack_from("<II", self._mm, off)

    def rva_to_off(self, rva: int) -> int:
        for virtual_addr, virtual_size, raw_ptr, raw_size in self._sections:
            span = max(virtual_size, raw_size)
            if virtual_addr <= rva < virtual_addr + span:
                off = raw_ptr + (rva - virtual_addr)
                if off >= len(self._mm):
                    raise PeError(f"{self.path}：RVA {rva:#x} 落在文件外")
                return off
        raise PeError(f"{self.path}：RVA {rva:#x} 不在任何段里")

    def _string(self, off: int) -> str:
        if off >= len(self._mm):
            raise PeError(f"{self.path}：字符串偏移 {off:#x} 越界")
        end = self._mm.find(b"\0", off)
        if end < 0:
            raise PeError(f"{self.path}：偏移 {off:#x} 起没有字符串终结符")
        return self._mm[off:end].decode("latin-1")

    # -- 三个查询 ----------------------------------------------------------
    @property
    def arch(self) -> str:
        return MACHINES.get(self.machine, f"unknown-{self.machine:#x}")

    def imports(self) -> list[str]:
        rva, _size = self._directory(DIR_IMPORT)
        if rva == 0:
            return []
        names: list[str] = []
        for index in range(MAX_ENTRIES):
            off = self.rva_to_off(rva + index * 20)
            if off + 20 > len(self._mm):
                raise PeError(f"{self.path}：导入表越界")
            _oft, _ts, _fc, name_rva, first_thunk = struct.unpack_from(
                "<IIIII", self._mm, off
            )
            if name_rva == 0 and first_thunk == 0:
                break
            if name_rva == 0:
                raise PeError(f"{self.path}：第 {index} 个导入描述符没有名字")
            names.append(self._string(self.rva_to_off(name_rva)))
        else:
            raise PeError(f"{self.path}：导入描述符超过 {MAX_ENTRIES} 个")
        return names

    def exports(self) -> tuple[list[str], int]:
        """返回 (按名导出, 函数表总数)；两者之差就是「只能按序号导入」的个数。"""
        rva, _size = self._directory(DIR_EXPORT)
        if rva == 0:
            return [], 0
        off = self.rva_to_off(rva)
        fields = struct.unpack_from("<IIHHIIIIIII", self._mm, off)
        number_of_functions = fields[6]
        number_of_names = fields[7]
        addr_of_names = fields[9]
        names: list[str] = []
        for index in range(number_of_names):
            if index >= MAX_ENTRIES:
                raise PeError(f"{self.path}：导出名超过 {MAX_ENTRIES} 个")
            name_rva_off = self.rva_to_off(addr_of_names) + index * 4
            name_rva = struct.unpack_from("<I", self._mm, name_rva_off)[0]
            names.append(self._string(self.rva_to_off(name_rva)))
        return names, number_of_functions


# ---------------------------------------------------------------------------
# 子命令
# ---------------------------------------------------------------------------


def cmd_machine(args: argparse.Namespace) -> int:
    try:
        pe = Pe(args.file)
    except PeError as error:
        print(f"xx  {error}", file=sys.stderr)
        return 1
    try:
        print(pe.arch)
        if args.expect and pe.arch != args.expect:
            print(
                f"xx  {args.file}：期望 {args.expect}，实际 {pe.arch}",
                file=sys.stderr,
            )
            return 1
        return 0
    finally:
        pe.close()


def cmd_imports(args: argparse.Namespace) -> int:
    try:
        for path in args.files:
            pe = Pe(path)
            try:
                for name in pe.imports():
                    print(f"{os.path.basename(path)}\t{name}")
            finally:
                pe.close()
        return 0
    except PeError as error:
        print(f"xx  {error}", file=sys.stderr)
        return 1


def cmd_exports(args: argparse.Namespace) -> int:
    try:
        pe = Pe(args.file)
        try:
            names, total = pe.exports()
        finally:
            pe.close()
        if total != len(names):
            print(
                f"xx  {args.file}：函数表 {total} 项但只有 {len(names)} 个名字，"
                "存在按序号导出的符号，生成 .def 会漏掉它们",
                file=sys.stderr,
            )
            return 1
        for name in names:
            print(name)
        return 0
    except PeError as error:
        print(f"xx  {error}", file=sys.stderr)
        return 1


def cmd_def(args: argparse.Namespace) -> int:
    try:
        pe = Pe(args.file)
        try:
            names, total = pe.exports()
        finally:
            pe.close()
        if total != len(names):
            print(
                f"xx  {args.file}：有按序号导出的符号（{total} vs {len(names)}），"
                "拒绝生成不完整的 .def",
                file=sys.stderr,
            )
            return 1
        if not names:
            print(f"xx  {args.file}：没有导出符号", file=sys.stderr)
            return 1
        library = args.name or os.path.basename(args.file)
        print(f"LIBRARY {library}")
        print("EXPORTS")
        for name in names:
            print(f"\t{name}")
        return 0
    except PeError as error:
        print(f"xx  {error}", file=sys.stderr)
        return 1


def _resolve(name: str, searches: list[str]) -> str | None:
    """在搜索目录里按文件名找 DLL（Windows 文件名不区分大小写）。"""
    for directory in searches:
        candidate = os.path.join(directory, name)
        if os.path.isfile(candidate):
            return candidate
    for directory in searches:
        try:
            entries = os.listdir(directory)
        except OSError:
            continue
        lowered = name.lower()
        for entry in entries:
            if entry.lower() == lowered:
                return os.path.join(directory, entry)
    return None


API_SET_PREFIXES = ("api-ms-win-", "ext-ms-")


def _is_api_set(name: str) -> bool:
    return name.lower().startswith(API_SET_PREFIXES)


def _loader_resolves_api_set(name: str) -> bool:
    """API set（api-ms-win-* / ext-ms-*）是加载器按 apisetschema 虚拟映射的契约名，
    System32 里往往没有同名文件。只在真实 Windows 上让系统加载器回答“这台机器能否解析”；
    其它平台一律 False（fail closed）。只从 System32 搜索，不碰当前目录/PATH。"""
    if sys.platform != "win32" or not _is_api_set(name):
        return False
    import ctypes
    from ctypes import wintypes

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    load = kernel32.LoadLibraryExW
    load.argtypes = [wintypes.LPCWSTR, wintypes.HANDLE, wintypes.DWORD]
    load.restype = wintypes.HMODULE
    free = kernel32.FreeLibrary
    free.argtypes = [wintypes.HMODULE]
    free.restype = wintypes.BOOL
    load_library_search_system32 = 0x00000800
    handle = load(name, None, load_library_search_system32)
    if not handle:
        return False
    free(handle)
    return True


def cmd_closure(args: argparse.Namespace) -> int:
    if not args.bundle:
        print("xx  至少要给一个 --bundle 目录", file=sys.stderr)
        return 1
    try:
        queue = list(args.files)
        seen: set[str] = set()
        bundled: set[str] = set()
        unresolved: list[tuple[str, str]] = []
        while queue:
            current = queue.pop(0)
            real = os.path.realpath(current)
            if real in seen:
                continue
            seen.add(real)
            pe = Pe(current)
            try:
                deps = pe.imports()
            finally:
                pe.close()
            for dep in deps:
                in_bundle = _resolve(dep, args.bundle)
                found = in_bundle or _resolve(dep, args.system)
                if found is None and args.system and _loader_resolves_api_set(dep):
                    # 系统契约，与 System32 里的文件同等对待：只验可解析，不递归。
                    # stdout 在 Windows runner 上是 cp1252：这里只写 ASCII（run 47006349284
                    # 曾因中文 UnicodeEncodeError 直接崩掉）。
                    found = "<api-set: resolved by system loader>"
                if found is None:
                    unresolved.append((os.path.basename(current), dep))
                    continue
                print(f"{os.path.basename(current)}\t{dep}\t{found}")
                if in_bundle:
                    bundled.add(os.path.realpath(found))
                    queue.append(found)
        if unresolved:
            for parent, dep in unresolved:
                print(
                    f"未解析\t{parent}\t{dep}\t（bundle：{', '.join(args.bundle)}；"
                    f"system：{', '.join(args.system) or '无'}）",
                    file=sys.stderr,
                )
            return 2
        print(
            f"# 闭包 {len(seen)} 个文件（其中随包 {len(bundled)} 个），全部解析",
            file=sys.stderr,
        )
        return 0
    except PeError as error:
        print(f"xx  {error}", file=sys.stderr)
        return 1


def main(argv: list[str]) -> int:
    # Windows runner 的 stdout 编码是 cp1252：路径/名字里一旦有非 ASCII 字符就会
    # UnicodeEncodeError 直接崩（run 47006349284）。转义输出，不丢信息也不崩。
    for stream in (sys.stdout, sys.stderr):
        reconfigure = getattr(stream, "reconfigure", None)
        if reconfigure is not None:
            reconfigure(errors="backslashreplace")
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p = sub.add_parser("machine", help="打印机器类型")
    p.add_argument("file")
    p.add_argument("--expect", choices=sorted(MACHINES.values()))
    p.set_defaults(func=cmd_machine)

    p = sub.add_parser("imports", help="打印依赖的 DLL")
    p.add_argument("files", nargs="+")
    p.set_defaults(func=cmd_imports)

    p = sub.add_parser("exports", help="打印按名导出的符号")
    p.add_argument("file")
    p.set_defaults(func=cmd_exports)

    p = sub.add_parser("def", help="生成 MSVC 导入库用的 .def")
    p.add_argument("file")
    p.add_argument("--name", help="LIBRARY 名（默认取文件名）")
    p.set_defaults(func=cmd_def)

    p = sub.add_parser("closure", help="递归解析依赖闭包")
    p.add_argument("files", nargs="+")
    p.add_argument(
        "--bundle",
        action="append",
        default=[],
        help="随包分发的目录（可重复）：在里面找到的依赖会继续递归解析",
    )
    p.add_argument(
        "--system",
        action="append",
        default=[],
        help="系统目录（可重复）：只验存在，不再递归",
    )
    p.set_defaults(func=cmd_closure)

    args = parser.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
