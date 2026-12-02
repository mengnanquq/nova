// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Nova contributors

//! 文件系统 helper：Windows 重解析点的 fail-closed 判定。
//!
//! Windows 上“符号链接”只是重解析点的一种；junction、OneDrive 占位符等也会让
//! `symlink_metadata` 看起来是普通文件/目录。crash 的导出与字幕临时文件都不允许
//! 顺着这些点跑出去，所以在属性层再挡一次。判定只用 `std` 的安全 API
//! （`MetadataExt::file_attributes`），不写 `unsafe`；非 Windows 恒为 `false`。

/// `FILE_ATTRIBUTE_REPARSE_POINT`（Win32 文档值）。
#[cfg(any(windows, test))]
pub(crate) const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

/// 属性位里是否带“重解析点”。
#[cfg(any(windows, test))]
pub(crate) fn attributes_are_reparse(attributes: u32) -> bool {
    attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// 这个 metadata 是否属于重解析点（Windows）；其他平台恒为 `false`。
#[cfg(windows)]
pub(crate) fn is_reparse_point(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    attributes_are_reparse(metadata.file_attributes())
}

/// 非 Windows 没有重解析点语义。
#[cfg(not(windows))]
pub(crate) fn is_reparse_point(_metadata: &std::fs::Metadata) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::attributes_are_reparse;

    #[test]
    fn only_the_reparse_attribute_bit_is_treated_as_reparse() {
        assert!(attributes_are_reparse(0x0000_0400));
        assert!(attributes_are_reparse(0x0000_0420));
        assert!(!attributes_are_reparse(0));
        assert!(!attributes_are_reparse(0x0000_0020));
    }
}
