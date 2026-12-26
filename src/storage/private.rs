use std::{fs::Metadata, os::unix::fs::MetadataExt, path::Path};

pub fn bytes(path: &Path, meta: &Metadata) -> Option<u64> {
    if meta.blocks() == 0 && (meta.len() == 0 || meta.is_symlink()) {
        return Some(0);
    }
    measure(path)
}

#[cfg(target_os = "macos")]
fn measure(path: &Path) -> Option<u64> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    let name = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut attrs = libc::attrlist {
        bitmapcount: 5,
        reserved: 0,
        commonattr: libc::ATTR_CMN_RETURNED_ATTRS,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: libc::ATTR_CMNEXT_PRIVATESIZE,
    };
    // getattrlist returns a length, five u32 masks and the requested off_t.
    let mut result = [0u32; 8];
    // SAFETY: name is NUL-terminated and both buffers cover the supplied sizes.
    let status = unsafe {
        libc::getattrlist(
            name.as_ptr(),
            (&raw mut attrs).cast(),
            result.as_mut_ptr().cast(),
            size_of_val(&result),
            libc::FSOPT_ATTR_CMN_EXTENDED | libc::FSOPT_NOFOLLOW,
        )
    };
    if status != 0 || result[0] != 32 || result[5] & attrs.forkattr == 0 {
        return None;
    }
    Some(u64::from(result[6]) | (u64::from(result[7]) << 32))
}

#[cfg(target_os = "linux")]
fn measure(path: &Path) -> Option<u64> {
    use std::{
        fs::File,
        os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    };

    // Linux uapi/linux/fiemap.h. Restrict this to filesystems which report
    // FIEMAP_EXTENT_SHARED; unsupported or inconclusive results stay unknown.
    #[derive(Default, Clone, Copy)]
    #[repr(C)]
    struct Extent {
        logical: u64,
        physical: u64,
        length: u64,
        reserved: [u64; 2],
        flags: u32,
        padding: [u32; 3],
    }
    #[derive(Default)]
    #[repr(C)]
    struct Map {
        start: u64,
        length: u64,
        flags: u32,
        mapped: u32,
        count: u32,
        reserved: u32,
        extents: [Extent; 32],
    }
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let kind = rustix::fs::fstatfs(&file).ok()?.f_type;
    if kind != libc::BTRFS_SUPER_MAGIC && kind != libc::XFS_SUPER_MAGIC {
        return None;
    }
    let mut total = 0u64;
    let mut start = 0;
    loop {
        let mut map = Map {
            start,
            length: u64::MAX - start,
            count: 32,
            ..Map::default()
        };
        // SAFETY: FS_IOC_FIEMAP takes a 32-byte header followed by count extents.
        if unsafe { libc::ioctl(file.as_raw_fd(), 0xc020660b, &raw mut map) } != 0 {
            return None;
        }
        if map.mapped == 0 {
            return Some(total);
        }
        for extent in map.extents.get(..map.mapped as usize)? {
            // Accept only LAST, UNWRITTEN and SHARED. In particular, don't
            // estimate physical sizes for compressed or delayed allocations.
            if extent.flags & !(1 | 0x800 | 0x2000) != 0 {
                return None;
            }
            if extent.flags & 0x2000 == 0 {
                total = total.checked_add(extent.length)?;
            }
            if extent.flags & 1 != 0 {
                return Some(total);
            }
            let end = extent.logical.checked_add(extent.length)?;
            if end <= start {
                return None;
            }
            start = end;
        }
    }
}
