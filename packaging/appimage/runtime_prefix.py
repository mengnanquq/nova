#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Nova contributors
"""核对 AppImage 实际分发的 type2 runtime 前缀。

appimagetool 在把 runtime 与 squashfs 拼成 AppImage 后，会按自己的
``src/digest.c`` 计算一个 MD5 并写进 ELF 的 ``.digest_md5`` 段（16 字节）。
因此“最终 AppImage 的 runtime 前缀”与“下载的 raw runtime”只允许这 16 字节
不同；其余字节（含 ``.upd_info`` / ``.sha256_sig`` / ``.sig_key`` 等保留段）
必须逐字相同。本工具独立解析 ELF、独立复算该 MD5，不执行待核验的 AppImage，
也不调用 appimagetool。

上游算法（pinned appimagetool 11d54c9 ``src/digest.c``）不是简单的“去掉保留段
再 MD5”：它按 4096 字节块读取文件、跳过三个段，并复用同一个栈缓冲区。被跳过的
字节因此保留上一块同位置的字节，最后一块的尾部也保留上一块内容。为了让校验
可复现，这里逐字节模拟该循环，并用真实 appimagetool 产物做回归。

用法：
  runtime_prefix.py inspect --runtime RAW [--runtime-sha256 PIN]
  runtime_prefix.py digest  --appimage APPIMAGE
  runtime_prefix.py verify  --runtime RAW --appimage APPIMAGE \
      [--runtime-sha256 PIN] [--expect-appimage-sha256 SHA] [--record FILE]

``verify`` 成功时写 JSON 记录（含 raw runtime hash、shipped prefix hash、
完整 AppImage sha256 与 digest 位置/值）；不传 ``--record`` 时打印到 stdout。
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import struct
import sys
from dataclasses import dataclass
from pathlib import Path

CHUNK = 4096
DIGEST_SECTION = ".digest_md5"
SIGNATURE_SECTION = ".sha256_sig"
KEY_SECTION = ".sig_key"
UPDATE_SECTION = ".upd_info"
DIGEST_SIZE = 16


class VerifyError(Exception):
    pass


def _md5():
    try:
        return hashlib.md5(usedforsecurity=False)
    except TypeError:  # Python < 3.9
        return hashlib.md5()


@dataclass(frozen=True)
class Section:
    index: int
    name: str
    sh_type: int
    flags: int
    addr: int
    offset: int
    size: int
    addralign: int

    @property
    def end(self) -> int:
        return self.offset + self.size


@dataclass(frozen=True)
class ElfInfo:
    size: int
    shoff: int
    shentsize: int
    shnum: int
    sections: tuple[Section, ...]

    def by_name(self, name: str) -> Section:
        hits = [s for s in self.sections if s.name == name]
        if not hits:
            raise VerifyError(f"ELF 里没有 {name} 段")
        if len(hits) > 1:
            raise VerifyError(f"ELF 里 {name} 段不唯一（{len(hits)} 个）")
        return hits[0]


def parse_elf(data: bytes) -> ElfInfo:
    if len(data) < 64 or data[:4] != b"\x7fELF":
        raise VerifyError("不是 ELF 文件")
    if data[4] != 2 or data[5] != 1:
        raise VerifyError("只支持 ELF64 little-endian（当前发布基线 x86_64）")

    (e_shoff,) = struct.unpack_from("<Q", data, 0x28)
    (e_ehsize,) = struct.unpack_from("<H", data, 0x34)
    (e_shentsize,) = struct.unpack_from("<H", data, 0x3A)
    (e_shnum,) = struct.unpack_from("<H", data, 0x3C)
    (e_shstrndx,) = struct.unpack_from("<H", data, 0x3E)

    if e_shoff == 0 or e_shnum == 0:
        raise VerifyError("ELF 没有 section header table")
    if e_shentsize < 64:
        raise VerifyError(f"ELF section header 太小：{e_shentsize}")
    table_end = e_shoff + e_shnum * e_shentsize
    if table_end > len(data):
        raise VerifyError("ELF section header table 越界")
    if e_shstrndx >= e_shnum:
        raise VerifyError("ELF e_shstrndx 越界")

    raw_sections = []
    for i in range(e_shnum):
        (name_off, sh_type, flags, addr, off, size, _link, _info,
         addralign, _entsize) = struct.unpack_from(
            "<IIQQQQIIQQ", data, e_shoff + i * e_shentsize)
        # SHT_NOBITS（.bss）不占文件字节，offset+size 可以超过文件尾。
        if size and sh_type != 8 and off + size > len(data):
            raise VerifyError(f"ELF 第 {i} 个 section 越界（offset={off} size={size}）")
        raw_sections.append((name_off, sh_type, flags, addr, off, size, addralign))

    str_off, str_size = raw_sections[e_shstrndx][4], raw_sections[e_shstrndx][5]
    if str_off + str_size > len(data):
        raise VerifyError("ELF .shstrtab 越界")
    shstr = data[str_off:str_off + str_size]

    sections = []
    for i, (name_off, sh_type, flags, addr, off, size, addralign) in enumerate(raw_sections):
        if name_off >= len(shstr):
            raise VerifyError(f"ELF 第 {i} 个 section 名字越界")
        end = shstr.find(b"\0", name_off)
        if end < 0:
            raise VerifyError(f"ELF 第 {i} 个 section 名字未终止")
        try:
            name = shstr[name_off:end].decode("utf-8")
        except UnicodeDecodeError as exc:
            raise VerifyError(f"ELF 第 {i} 个 section 名字不是 UTF-8") from exc
        sections.append(Section(i, name, sh_type, flags, addr, off, size, addralign))

    return ElfInfo(len(data), e_shoff, e_shentsize, e_shnum, tuple(sections))


def validate_digest_section(elf: ElfInfo, data: bytes, require_zero: bool = True) -> Section:
    digest = elf.by_name(DIGEST_SECTION)
    if digest.sh_type != 1:
        raise VerifyError(f".digest_md5 不是 PROGBITS（sh_type={digest.sh_type}）")
    if digest.size != DIGEST_SIZE:
        raise VerifyError(
            f".digest_md5 必须是 {DIGEST_SIZE} 字节，实际 {digest.size}")
    if digest.offset < 64 or digest.end > len(data):
        raise VerifyError(
            f".digest_md5 边界非法：offset={digest.offset} size={digest.size} "
            f"file={len(data)}")
    if digest.offset < elf.shoff + elf.shnum * elf.shentsize and \
            elf.shoff < digest.end:
        raise VerifyError(".digest_md5 与 section header table 重叠")
    for other in elf.sections:
        if other.index == digest.index or other.size == 0 or other.sh_type == 8:
            continue
        if other.offset < digest.end and digest.offset < other.end:
            raise VerifyError(
                f".digest_md5 与 {other.name} 重叠"
                f"（{digest.offset:#x}..{digest.end:#x} vs "
                f"{other.offset:#x}..{other.end:#x}）")
    if require_zero and data[digest.offset:digest.end] != b"\0" * DIGEST_SIZE:
        raise VerifyError(".digest_md5 在原 runtime 里必须全为 0")
    return digest


def _read_into(buf: bytearray, dst: int, req: int, data: bytes, pos: int) -> int:
    """模拟 C 的 fread：短读时缓冲区剩余字节保持原样。"""
    avail = max(0, min(req, len(data) - pos))
    buf[dst:dst + avail] = data[pos:pos + avail]
    return pos + avail


def upstream_digest(data: bytes, elf: ElfInfo) -> str:
    """逐字节模拟 appimagetool 11d54c9 src/digest.c。"""
    if len(data) < CHUNK:
        raise VerifyError("AppImage 小于 4096 字节，无法复现上游分块算法")
    digest = elf.by_name(DIGEST_SECTION)
    signature = elf.by_name(SIGNATURE_SECTION)
    key = elf.by_name(KEY_SECTION)
    skips = ((digest.offset, digest.size),
             (signature.offset, signature.size),
             (key.offset, key.size))
    # 第一块必须被完整读取，否则 C 里未初始化的栈缓冲区无法复现。
    if any(0 < off < CHUNK for off, size in skips if size):
        raise VerifyError("保留段从第一个 4096 字节块开始，上游缓冲区复用不可复现")

    md5 = _md5()
    buf = bytearray(CHUNK)
    pos = 0
    bytes_left = len(data)
    skip = 0
    while bytes_left > 0:
        current = pos
        left = CHUNK
        if skip > 0:
            skip_this = CHUNK if skip % CHUNK == 0 else skip % CHUNK
            left -= skip_this
            skip -= skip_this
            pos += skip_this
        for off, size in skips:
            if off and size and 0 < off - current < CHUNK:
                begin = (off - current) % CHUNK
                pos = _read_into(buf, 0, begin, data, pos)
                left -= begin
                left -= size
                if left < 0:
                    skip = -left
                    left = 0
                pos += CHUNK - left - begin
        if left > 0:
            pos = _read_into(buf, CHUNK - left, left, data, pos)
        md5.update(buf)
        bytes_left -= CHUNK
    return md5.hexdigest()


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def _verify_pin(path: Path, expected: str | None) -> str:
    got = _sha256_file(path)
    if expected is not None and got != expected:
        raise VerifyError(
            f"{path.name} 的整文件 sha256 与 pin 不一致：pin {expected}，实际 {got}")
    return got


def inspect_runtime(runtime: Path, pin: str | None = None) -> dict:
    data = runtime.read_bytes()
    elf = parse_elf(data)
    digest = validate_digest_section(elf, data)
    raw_sha = _verify_pin(runtime, pin)
    return {
        "format": 1,
        "runtime": runtime.name,
        "runtime_size": len(data),
        "runtime_sha256": raw_sha,
        "digest_md5": {
            "offset": digest.offset,
            "size": digest.size,
            "raw_hex": data[digest.offset:digest.end].hex(),
        },
        "sections": {
            name: {"offset": elf.by_name(name).offset, "size": elf.by_name(name).size}
            for name in (SIGNATURE_SECTION, KEY_SECTION, UPDATE_SECTION)
            if any(s.name == name for s in elf.sections)
        },
    }


def verify(runtime: Path, appimage: Path, runtime_pin: str | None,
           appimage_pin: str | None) -> dict:
    raw = runtime.read_bytes()
    raw_elf = parse_elf(raw)
    digest = validate_digest_section(raw_elf, raw)
    raw_sha = _verify_pin(runtime, runtime_pin)

    app = appimage.read_bytes()
    if len(app) <= len(raw):
        raise VerifyError(
            f"AppImage 没有 payload 或比 runtime 短（AppImage={len(app)} runtime={len(raw)}）")
    app_sha = hashlib.sha256(app).hexdigest()
    if appimage_pin is not None and app_sha != appimage_pin:
        raise VerifyError(
            f"完整 AppImage sha256 不一致：期望 {appimage_pin}，实际 {app_sha}")

    app_elf = parse_elf(app)
    app_digest = validate_digest_section(app_elf, app, require_zero=False)
    if (app_digest.offset, app_digest.size) != (digest.offset, digest.size):
        raise VerifyError(
            ".digest_md5 在 AppImage 与 raw runtime 里的位置/大小不同："
            f"{app_digest.offset:#x}/{app_digest.size} vs "
            f"{digest.offset:#x}/{digest.size}")

    prefix = app[:len(raw)]
    if prefix[:digest.offset] != raw[:digest.offset] or \
            prefix[digest.end:] != raw[digest.end:]:
        limit = min(len(raw), len(prefix))
        for i in range(limit):
            if digest.offset <= i < digest.end:
                continue
            if prefix[i] != raw[i]:
                raise VerifyError(
                    f"runtime 前缀在 .digest_md5 之外的第 {i} 字节被改动"
                    f"（raw={raw[i]:#04x} shipped={prefix[i]:#04x}）")
        raise VerifyError(
            f"AppImage 前缀长度异常：raw={len(raw)} shipped={len(prefix)}")

    # 保留段必须逐字相同；上面的整段比较已经覆盖，这里显式点名便于排障。
    for name in (UPDATE_SECTION, SIGNATURE_SECTION, KEY_SECTION):
        sections = [s for s in raw_elf.sections if s.name == name]
        if not sections:
            continue
        sec = sections[0]
        if app[sec.offset:sec.end] != raw[sec.offset:sec.end]:
            raise VerifyError(f".{name} 保留段被改动（不允许签名/更新信息变化）")

    expected = upstream_digest(app, app_elf)
    shipped = app[app_digest.offset:app_digest.end].hex()
    if shipped != expected:
        raise VerifyError(
            f".digest_md5 校验失败：上游算法={expected}，AppImage 实际={shipped}")

    return {
        "format": 1,
        "runtime": runtime.name,
        "runtime_size": len(raw),
        "runtime_sha256": raw_sha,
        "appimage": appimage.name,
        "appimage_size": len(app),
        "appimage_sha256": app_sha,
        "shipped_prefix_sha256": hashlib.sha256(prefix).hexdigest(),
        "digest_md5": {
            "offset": digest.offset,
            "size": digest.size,
            "raw_hex": raw[digest.offset:digest.end].hex(),
            "shipped_hex": shipped,
            "algorithm_hex": expected,
        },
        "unchanged_sections": [
            name for name in (UPDATE_SECTION, SIGNATURE_SECTION, KEY_SECTION)
            if any(s.name == name for s in raw_elf.sections)
        ],
        "algorithm": "appimagetool 11d54c9 src/digest.c (chunked 4096, buffer reuse)",
    }


def _write_json(path: Path, obj: dict) -> None:
    tmp = path.with_name(path.name + ".tmp")
    tmp.write_text(json.dumps(obj, sort_keys=True, indent=2) + "\n",
                   encoding="utf-8")
    os.replace(tmp, path)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_inspect = sub.add_parser("inspect", help="解析 raw runtime 的 .digest_md5")
    p_inspect.add_argument("--runtime", required=True, type=Path)
    p_inspect.add_argument("--runtime-sha256")

    p_digest = sub.add_parser("digest", help="按上游算法计算 AppImage 的 MD5")
    p_digest.add_argument("--appimage", required=True, type=Path)

    p_verify = sub.add_parser("verify", help="核对 shipped prefix 与 digest")
    p_verify.add_argument("--runtime", required=True, type=Path)
    p_verify.add_argument("--appimage", required=True, type=Path)
    p_verify.add_argument("--runtime-sha256")
    p_verify.add_argument("--expect-appimage-sha256")
    p_verify.add_argument("--record", type=Path)

    args = parser.parse_args(argv)
    try:
        if args.cmd == "inspect":
            obj = inspect_runtime(args.runtime, args.runtime_sha256)
            print(json.dumps(obj, sort_keys=True, indent=2))
        elif args.cmd == "digest":
            data = args.appimage.read_bytes()
            print(upstream_digest(data, parse_elf(data)))
        else:
            obj = verify(args.runtime, args.appimage, args.runtime_sha256,
                         args.expect_appimage_sha256)
            if args.record:
                _write_json(args.record, obj)
                print(
                    f"==> runtime 前缀核验通过：{args.appimage.name} "
                    f"sha256={obj['appimage_sha256']} "
                    f"prefix={obj['shipped_prefix_sha256']} "
                    f"digest={obj['digest_md5']['shipped_hex']}",
                    file=sys.stderr)
            else:
                print(json.dumps(obj, sort_keys=True, indent=2))
    except (VerifyError, OSError) as exc:
        print(f"xx runtime-prefix：{exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
