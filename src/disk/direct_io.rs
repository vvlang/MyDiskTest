use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::{Deref, DerefMut};
use std::path::Path;

/// Sector/page alignment required by Windows `FILE_FLAG_NO_BUFFERING` and Linux `O_DIRECT`.
pub const ALIGNMENT: usize = 4096;

/// Heap-allocated buffer guaranteed to be aligned to 4096 bytes.
/// Required for true unbuffered Direct I/O on Windows (`FILE_FLAG_NO_BUFFERING`)
/// and optimal DMA transfers on macOS (`F_NOCACHE`).
pub struct AlignedBuffer {
    ptr: *mut u8,
    len: usize,
    layout: Layout,
}

// Safety: AlignedBuffer exclusively owns its heap allocation like Vec<u8>.
unsafe impl Send for AlignedBuffer {}
unsafe impl Sync for AlignedBuffer {}

impl AlignedBuffer {
    pub fn new(len: usize) -> Self {
        assert!(len > 0, "AlignedBuffer length must be > 0");
        assert!(
            len % ALIGNMENT == 0,
            "AlignedBuffer length ({}) must be a multiple of {}",
            len,
            ALIGNMENT
        );
        let layout = Layout::from_size_align(len, ALIGNMENT).expect("valid aligned layout");
        let ptr = unsafe { alloc_zeroed(layout) };
        if ptr.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        Self { ptr, len, layout }
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Deref for AlignedBuffer {
    type Target = [u8];
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl DerefMut for AlignedBuffer {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.as_mut_slice()
    }
}

impl Drop for AlignedBuffer {
    fn drop(&mut self) {
        unsafe {
            dealloc(self.ptr, self.layout);
        }
    }
}

/// Cross-platform Direct/Unbuffered I/O file wrapper.
/// Bypasses OS page cache so fake drives and speed tests cannot be masked by system RAM.
pub struct DirectFile {
    file: File,
    pub unbuffered_active: bool,
}

impl DirectFile {
    /// Creates or truncates a file for unbuffered read+write operations.
    pub fn create_rw(path: &Path) -> io::Result<Self> {
        open_direct_impl(path, true, true, true)
    }

    /// Opens an existing file for unbuffered read+write operations.
    pub fn open_rw(path: &Path) -> io::Result<Self> {
        open_direct_impl(path, true, true, false)
    }

    /// Opens an existing file for unbuffered read-only verification.
    pub fn open_read(path: &Path) -> io::Result<Self> {
        open_direct_impl(path, true, false, false)
    }

    /// Sets file length. On FAT32/exFAT, `set_len` allocates real cluster chains in the FAT table.
    pub fn set_len(&self, size: u64) -> io::Result<()> {
        self.file.set_len(size)
    }

    pub fn seek_to(&mut self, offset: u64) -> io::Result<u64> {
        self.file.seek(SeekFrom::Start(offset))
    }

    pub fn write_all_aligned(&mut self, buf: &[u8]) -> io::Result<()> {
        let mut written = 0;
        while written < buf.len() {
            match self.file.write(&buf[written..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "写入返回 0 字节（可能空间不足或设备断开）",
                    ));
                }
                Ok(n) => written += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    pub fn read_exact_aligned(&mut self, buf: &mut [u8]) -> io::Result<()> {
        let mut read_total = 0;
        while read_total < buf.len() {
            match self.file.read(&mut buf[read_total..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "读取意外到达文件末尾（可能为扩容盘或坏块截断）",
                    ));
                }
                Ok(n) => read_total += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    pub fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.seek_to(offset)?;
        self.write_all_aligned(buf)
    }

    pub fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.seek_to(offset)?;
        self.read_exact_aligned(buf)
    }

    /// Flushes data all the way down to physical flash media.
    pub fn flush_to_media(&mut self) -> io::Result<()> {
        self.file.flush()?;
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::io::AsRawFd;
            let fd = self.file.as_raw_fd();
            // F_FULLFSYNC asks the drive controller to flush its volatile write cache too.
            // Some USB/exFAT drivers return ENOTSUP, in which case sync_data() is the fallback.
            let rc = unsafe { libc::fcntl(fd, libc::F_FULLFSYNC) };
            if rc != 0 {
                let _ = self.file.sync_data();
            }
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.file.sync_data()
        }
    }
}

#[cfg(target_os = "macos")]
fn open_direct_impl(
    path: &Path,
    read: bool,
    write: bool,
    create_trunc: bool,
) -> io::Result<DirectFile> {
    use std::os::unix::io::AsRawFd;

    let mut opts = OpenOptions::new();
    opts.read(read).write(write);
    if create_trunc {
        opts.create(true).truncate(true);
    }
    let file = opts.open(path)?;
    let fd = file.as_raw_fd();
    // macOS F_NOCACHE bypasses the Unified Buffer Cache so reads/writes hit physical media.
    let rc = unsafe { libc::fcntl(fd, libc::F_NOCACHE, 1) };
    // Also disable read-ahead so random 4K benchmarks measure true flash latency.
    unsafe {
        libc::fcntl(fd, libc::F_RDAHEAD, 0);
    }
    Ok(DirectFile {
        file,
        unbuffered_active: rc == 0,
    })
}

#[cfg(target_os = "windows")]
fn open_direct_impl(
    path: &Path,
    read: bool,
    write: bool,
    create_trunc: bool,
) -> io::Result<DirectFile> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_NO_BUFFERING, FILE_FLAG_WRITE_THROUGH,
    };

    let build_opts = |flags: u32| {
        let mut opts = OpenOptions::new();
        opts.read(read).write(write).custom_flags(flags);
        if create_trunc {
            opts.create(true).truncate(true);
        }
        opts
    };

    // Prefer true unbuffered + write-through I/O.
    match build_opts(FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH).open(path) {
        Ok(file) => Ok(DirectFile {
            file,
            unbuffered_active: true,
        }),
        Err(_) => {
            // Fallback if a virtual filesystem doesn't allow NO_BUFFERING.
            let file = build_opts(FILE_FLAG_WRITE_THROUGH).open(path)?;
            Ok(DirectFile {
                file,
                unbuffered_active: false,
            })
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn open_direct_impl(
    path: &Path,
    read: bool,
    write: bool,
    create_trunc: bool,
) -> io::Result<DirectFile> {
    let mut opts = OpenOptions::new();
    opts.read(read).write(write);
    if create_trunc {
        opts.create(true).truncate(true);
    }
    let file = opts.open(path)?;
    Ok(DirectFile {
        file,
        unbuffered_active: false,
    })
}

/// Returns `(total_bytes, available_bytes)` for the filesystem containing `path`.
pub fn get_volume_space(path: &Path) -> io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "路径包含非法空字符"))?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        let frsize = if stat.f_frsize > 0 {
            stat.f_frsize as u64
        } else {
            stat.f_bsize as u64
        };
        let total = (stat.f_blocks as u64).saturating_mul(frsize);
        let avail = (stat.f_bavail as u64).saturating_mul(frsize);
        Ok((total, avail))
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut free_avail: u64 = 0;
        let mut total_bytes: u64 = 0;
        let mut total_free: u64 = 0;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free_avail,
                &mut total_bytes,
                &mut total_free,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((total_bytes, free_avail))
    }
}

/// Windows RAII guard that locks and dismounts ALL mounted volumes residing on a target
/// `\\.\PhysicalDriveN` before raw physical sector writes, and unlocks/closes them on drop
/// so Windows transparently remounts the intact filesystem afterwards.
///
/// Since Windows Vista, `WriteFile` on `\\.\PhysicalDriveN` fails with `ERROR_ACCESS_DENIED` (5)
/// for any sector belonging to a mounted volume unless that volume has been locked/dismounted
/// and the volume handle stays open for the duration of the raw writes.
#[cfg(target_os = "windows")]
pub struct WinDiskVolumeGuard {
    volumes: Vec<LockedWinVolume>,
}

#[cfg(target_os = "windows")]
struct LockedWinVolume {
    file: File,
    locked: bool,
    dismounted: bool,
    label: String,
}

#[cfg(target_os = "windows")]
impl WinDiskVolumeGuard {
    /// Locks and dismounts ALL mounted volumes residing on `raw_disk_path` (`\\.\PhysicalDriveN`).
    ///
    /// When `require_exclusive_lock` is `true` (MANDATORY for lossless raw probing and in-place
    /// FAT/FTL repair):
    /// - Every matched volume MUST successfully acquire `FSCTL_LOCK_VOLUME` before
    ///   `FSCTL_DISMOUNT_VOLUME` is sent.
    /// - If ANY volume cannot be exclusively locked (e.g., Windows Explorer, antivirus, or another
    ///   app holds an open handle on the USB drive), this method aborts WITHOUT dismounting or
    ///   writing a single sector, preventing Windows from auto-remounting mid-probe and corrupting
    ///   the filesystem (`ERROR_FILE_CORRUPT`, os error 1392)!
    pub fn lock_and_dismount_physical_disk(
        raw_disk_path: &str,
        mount_hint: Option<&str>,
        require_exclusive_lock: bool,
    ) -> Result<Self, String> {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use std::time::Duration;
        use windows_sys::Win32::Storage::FileSystem::{
            GetLogicalDrives, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        use windows_sys::Win32::System::IO::DeviceIoControl;

        const FSCTL_LOCK_VOLUME: u32 = 0x00090018;
        const FSCTL_DISMOUNT_VOLUME: u32 = 0x00090020;

        #[link(name = "kernel32")]
        extern "system" {
            fn FindFirstVolumeW(
                lpsz_volume_name: *mut u16,
                cch_buffer_length: u32,
            ) -> *mut std::ffi::c_void;
            fn FindNextVolumeW(
                h_find_volume: *mut std::ffi::c_void,
                lpsz_volume_name: *mut u16,
                cch_buffer_length: u32,
            ) -> i32;
            fn FindVolumeClose(h_find_volume: *mut std::ffi::c_void) -> i32;
        }

        let Some(target_disk_num) = parse_physical_drive_number(raw_disk_path) else {
            return Err(format!("无法解析目标物理磁盘编号: {}", raw_disk_path));
        };
        // Hard safety guard: never lock/dismount PhysicalDrive0!
        if target_disk_num == 0 {
            return Err("安全拦截：禁止锁定或卸载 PhysicalDrive0！".to_string());
        }

        let sys_drive_letter = std::env::var("SystemDrive")
            .ok()
            .and_then(|s| s.chars().next())
            .map(|c| c.to_ascii_uppercase())
            .unwrap_or('C');
        // Never lock/dismount the physical disk hosting the OS SystemDrive (even if not PhysicalDrive0)!
        if win_volume_belongs_to_disk(&format!(r"\\.\{}:", sys_drive_letter), target_disk_num) {
            return Err("安全拦截：目标物理磁盘承载系统启动卷，禁止锁定或底层写入！".to_string());
        }

        // 1. Discover ALL volumes on target_disk_num via FindFirstVolumeW/FindNextVolumeW
        //    (covers both drive-letter volumes and unmounted/hidden partitions like EFI).
        let mut matched_paths: Vec<(String, String)> = Vec::new();
        let invalid_handle = -1isize as *mut std::ffi::c_void;
        let mut name_buf = [0u16; 512];
        let find_h = unsafe { FindFirstVolumeW(name_buf.as_mut_ptr(), name_buf.len() as u32) };
        if !find_h.is_null() && find_h != invalid_handle {
            loop {
                let nul_pos = name_buf.iter().position(|&c| c == 0).unwrap_or(name_buf.len());
                let raw_name = String::from_utf16_lossy(&name_buf[..nul_pos]);
                let trimmed = raw_name.trim_end_matches('\\').to_string();
                if !trimmed.is_empty() && win_volume_belongs_to_disk(&trimmed, target_disk_num) {
                    matched_paths.push((trimmed.clone(), trimmed));
                }
                name_buf.fill(0);
                let ok = unsafe {
                    FindNextVolumeW(find_h, name_buf.as_mut_ptr(), name_buf.len() as u32)
                };
                if ok == 0 {
                    break;
                }
            }
            unsafe {
                FindVolumeClose(find_h);
            }
        }

        // 2. Fallback: scan logical drive letters A:..Z: if volume GUID enumeration found none
        //    (e.g., superfloppy removable media without a mount-manager GUID entry).
        if matched_paths.is_empty() {
            let mask = unsafe { GetLogicalDrives() };
            for i in 0..26u8 {
                if (mask & (1 << i)) == 0 {
                    continue;
                }
                let letter = (b'A' + i) as char;
                if letter.eq_ignore_ascii_case(&sys_drive_letter) {
                    continue;
                }
                let vol_path = format!(r"\\.\{}:", letter);
                if win_volume_belongs_to_disk(&vol_path, target_disk_num) {
                    matched_paths.push((vol_path, format!("{}:", letter)));
                }
            }
        }

        // 3. Final fallback: if still empty and caller provided a drive-letter mount hint (e.g. "D:\"),
        //    explicitly include \\.\D: so we never miss a mounted volume on quirky USB drivers!
        if matched_paths.is_empty() {
            if let Some(mp) = mount_hint {
                if mp.len() >= 2 && mp.as_bytes()[1] == b':' {
                    let letter = mp.as_bytes()[0].to_ascii_uppercase() as char;
                    if !letter.eq_ignore_ascii_case(&sys_drive_letter) {
                        matched_paths.push((format!(r"\\.\{}:", letter), format!("{}:", letter)));
                    }
                }
            }
        }

        let mut guard = Self {
            volumes: Vec::new(),
        };

        for (vol_path, label) in matched_paths {
            let file = match OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .open(&vol_path)
            {
                Ok(f) => f,
                Err(e) => {
                    if require_exclusive_lock {
                        return Err(format!(
                            "无法打开目标盘卷 {} 以获取独占锁（{}）。为防止文件系统损坏，已安全中止底层写入！请关闭占用该 U 盘的窗口/程序后重试，或改用免卸载安全文件模式。",
                            label, e
                        ));
                    }
                    continue;
                }
            };
            let handle = file.as_raw_handle();
            let mut locked = false;
            let mut last_lock_err = std::io::Error::last_os_error();
            for attempt in 0..8 {
                let mut ret: u32 = 0;
                let ok = unsafe {
                    DeviceIoControl(
                        handle,
                        FSCTL_LOCK_VOLUME,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                        0,
                        &mut ret,
                        std::ptr::null_mut(),
                    )
                };
                if ok != 0 {
                    locked = true;
                    break;
                }
                last_lock_err = std::io::Error::last_os_error();
                if attempt < 7 {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }

            if require_exclusive_lock && !locked {
                // CRITICAL SAFETY: NEVER call FSCTL_DISMOUNT_VOLUME without an active FSCTL_LOCK_VOLUME
                // during lossless probing! Otherwise Windows can auto-remount the volume mid-probe,
                // blocking backup restoration and corrupting the filesystem (os error 1392)!
                return Err(format!(
                    "无法独占锁定目标盘卷 {}（{}）——资源管理器、杀毒软件或其他程序正在占用该 U 盘。\n\
                    为防止文件系统损坏，已安全中止底层探测（未写入任何扇区）！\n\
                    请先关闭打开该 U 盘的文件夹窗口后重试，或取消勾选「⚡ 极速底层 LBA 探针」改用免卸载安全文件模式。",
                    label, last_lock_err
                ));
            }

            let mut ret: u32 = 0;
            let dismounted = unsafe {
                DeviceIoControl(
                    handle,
                    FSCTL_DISMOUNT_VOLUME,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    0,
                    &mut ret,
                    std::ptr::null_mut(),
                ) != 0
            };
            if require_exclusive_lock && !dismounted {
                let dismount_err = std::io::Error::last_os_error();
                return Err(format!(
                    "无法卸载目标盘卷 {}（{}）。为防止文件系统损坏，已安全中止底层探测（未写入任何扇区）！",
                    label, dismount_err
                ));
            }

            guard.volumes.push(LockedWinVolume {
                file,
                locked,
                dismounted,
                label,
            });
        }

        Ok(guard)
    }

    #[allow(dead_code)]
    pub fn locked_count(&self) -> usize {
        self.volumes.iter().filter(|v| v.locked || v.dismounted).count()
    }

    pub fn summary(&self) -> String {
        if self.volumes.is_empty() {
            return "未检测到需要卸载的挂载卷（直接访问原始物理磁盘）".to_string();
        }
        let locked_n = self.volumes.iter().filter(|v| v.locked).count();
        let dismounted_n = self.volumes.iter().filter(|v| v.dismounted).count();
        format!(
            "已处理目标磁盘上的 {} 个挂载卷（锁定 {} / 卸载 {}），测试完成后将自动恢复挂载",
            self.volumes.len(),
            locked_n,
            dismounted_n
        )
    }
}

#[cfg(target_os = "windows")]
impl Drop for WinDiskVolumeGuard {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::IO::DeviceIoControl;

        const FSCTL_UNLOCK_VOLUME: u32 = 0x0009001C;
        for vol in self.volumes.drain(..) {
            let _ = &vol.label;
            if vol.locked {
                let mut ret: u32 = 0;
                unsafe {
                    DeviceIoControl(
                        vol.file.as_raw_handle(),
                        FSCTL_UNLOCK_VOLUME,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                        0,
                        &mut ret,
                        std::ptr::null_mut(),
                    );
                }
            }
            drop(vol.file);
        }
    }
}

#[cfg(target_os = "windows")]
fn parse_physical_drive_number(raw_disk_path: &str) -> Option<u32> {
    let lower = raw_disk_path.to_ascii_lowercase();
    let idx = lower.find("physicaldrive")?;
    let digits: String = lower[idx + "physicaldrive".len()..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse::<u32>().ok()
}

#[cfg(target_os = "windows")]
fn win_volume_belongs_to_disk(vol_path: &str, target_disk_num: u32) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
    use windows_sys::Win32::System::IO::DeviceIoControl;

    const IOCTL_STORAGE_GET_DEVICE_NUMBER: u32 = 0x002D1080;
    const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x00560000;

    #[repr(C)]
    struct StorageDeviceNumber {
        device_type: u32,
        device_number: u32,
        partition_number: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct DiskExtent {
        disk_number: u32,
        _pad: u32,
        starting_offset: i64,
        extent_length: i64,
    }

    #[repr(C)]
    struct VolumeDiskExtents {
        number_of_disk_extents: u32,
        _pad: u32,
        extents: [DiskExtent; 8],
    }

    // Open with access_mode(0) (metadata-only) so we never touch C: or unrelated volumes for write!
    let Ok(file) = OpenOptions::new()
        .access_mode(0)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(vol_path)
    else {
        return false;
    };
    let handle = file.as_raw_handle();

    let mut dev_num = StorageDeviceNumber {
        device_type: 0,
        device_number: 0,
        partition_number: 0,
    };
    let mut ret: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_GET_DEVICE_NUMBER,
            std::ptr::null_mut(),
            0,
            &mut dev_num as *mut _ as *mut std::ffi::c_void,
            std::mem::size_of::<StorageDeviceNumber>() as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    };
    if ok != 0 {
        return dev_num.device_number == target_disk_num;
    }

    let mut extents = VolumeDiskExtents {
        number_of_disk_extents: 0,
        _pad: 0,
        extents: [DiskExtent {
            disk_number: 0,
            _pad: 0,
            starting_offset: 0,
            extent_length: 0,
        }; 8],
    };
    let ok2 = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
            std::ptr::null_mut(),
            0,
            &mut extents as *mut _ as *mut std::ffi::c_void,
            std::mem::size_of::<VolumeDiskExtents>() as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    };
    if ok2 != 0 {
        let count = (extents.number_of_disk_extents as usize).min(extents.extents.len());
        return extents.extents[..count]
            .iter()
            .any(|e| e.disk_number == target_disk_num);
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_buffer_is_page_aligned() {
        let mut buf = AlignedBuffer::new(ALIGNMENT * 4);
        assert_eq!((buf.as_ptr() as usize) % ALIGNMENT, 0);
        assert_eq!(buf.len(), ALIGNMENT * 4);
        buf[0] = 0xAB;
        buf[ALIGNMENT * 4 - 1] = 0xCD;
        assert_eq!(buf[0], 0xAB);
        assert_eq!(buf[ALIGNMENT * 4 - 1], 0xCD);
    }

    #[test]
    fn direct_file_roundtrip() {
        let dir = std::env::temp_dir().join("mydisktest_unit_direct_io");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("test.bin");

        let mut wbuf = AlignedBuffer::new(ALIGNMENT * 2);
        for (i, b) in wbuf.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        {
            let mut f = DirectFile::create_rw(&path).expect("create direct");
            f.write_all_aligned(&wbuf).expect("write aligned");
            f.flush_to_media().expect("flush");
        }
        let mut rbuf = AlignedBuffer::new(ALIGNMENT * 2);
        {
            let mut f = DirectFile::open_read(&path).expect("open read direct");
            f.read_exact_aligned(&mut rbuf).expect("read aligned");
        }
        assert_eq!(&*wbuf, &*rbuf);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
