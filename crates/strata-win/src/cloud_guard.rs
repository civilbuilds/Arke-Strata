//! Cloud Files placeholder classification and no-hydration read guards.

use std::path::PathBuf;

/// `FILE_ATTRIBUTE_REPARSE_POINT`.
pub const ATTR_REPARSE_POINT: u32 = 0x0000_0400;
/// `FILE_ATTRIBUTE_OFFLINE`.
pub const ATTR_OFFLINE: u32 = 0x0000_1000;
/// `FILE_ATTRIBUTE_RECALL_ON_OPEN`.
pub const ATTR_RECALL_ON_OPEN: u32 = 0x0004_0000;
/// `FILE_ATTRIBUTE_PINNED`.
pub const ATTR_PINNED: u32 = 0x0008_0000;
/// `FILE_ATTRIBUTE_UNPINNED`.
pub const ATTR_UNPINNED: u32 = 0x0010_0000;
/// `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS`.
pub const ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;

const NON_HYDRATED_MASK: u32 = ATTR_RECALL_ON_DATA_ACCESS | ATTR_RECALL_ON_OPEN | ATTR_OFFLINE;

/// Storage and hydration state inferred from file attributes alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CloudState {
    /// No cloud placeholder attributes were present.
    Local,
    /// Cloud managed and hydrated.
    Hydrated,
    /// Pinned local.
    PinnedLocal,
    /// Reading may trigger network hydration.
    CloudPlaceholder,
}

impl CloudState {
    /// Whether reading the file risks triggering hydration.
    pub const fn is_placeholder(self) -> bool {
        matches!(self, Self::CloudPlaceholder)
    }
}

/// Classifies Win32 file attributes without opening the file.
pub const fn classify_attrs(attrs: u32) -> CloudState {
    if attrs & NON_HYDRATED_MASK != 0 {
        CloudState::CloudPlaceholder
    } else if attrs & ATTR_PINNED != 0 {
        CloudState::PinnedLocal
    } else if attrs & ATTR_UNPINNED != 0 {
        CloudState::Hydrated
    } else {
        CloudState::Local
    }
}

/// A read refused to avoid downloading an online only file.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("cloud placeholder blocked to avoid hydration: {path} ({state:?})")]
pub struct CloudPlaceholderBlocked {
    /// Path refused to prevent an implicit download.
    pub path: PathBuf,
    /// Metadata state that caused the refusal.
    pub state: CloudState,
}

/// Read file attributes without opening a data stream.
#[cfg(windows)]
pub fn file_attributes(path: &std::path::Path) -> Option<u32> {
    use windows::Win32::Storage::FileSystem::{GetFileAttributesW, INVALID_FILE_ATTRIBUTES};
    use windows::core::PCWSTR;
    let wide = crate::wide::wide(path.as_os_str());
    // SAFETY: `wide` is NUL terminated and lives across the call.
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    (attrs != INVALID_FILE_ATTRIBUTES).then_some(attrs)
}

/// Classify a path by metadata. On non-Windows systems it is treated as local.
pub fn inspect_path(path: &std::path::Path) -> CloudState {
    #[cfg(windows)]
    {
        file_attributes(path).map_or(CloudState::Local, classify_attrs)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        CloudState::Local
    }
}

/// Refuse a read that could hydrate an online only cloud placeholder.
pub fn guard_read(
    path: &std::path::Path,
    allow_hydrate: bool,
) -> Result<(), CloudPlaceholderBlocked> {
    let state = inspect_path(path);
    if !allow_hydrate && state.is_placeholder() {
        return Err(CloudPlaceholderBlocked {
            path: path.to_path_buf(),
            state,
        });
    }
    Ok(())
}
