//! File system details that differ per operating system.

use std::os::windows::fs::MetadataExt;

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// Whether `meta` (from `symlink_metadata`) is a link: symbolic links and junctions alike.
pub fn is_link(meta: &std::fs::Metadata) -> bool {
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}
