//! Win32 owner-only access lists: current-user SID, private descriptors, handle-based inspection and repair.
use anyhow::{Context, Result, bail};
use std::path::Path;

pub(super) struct OwnedHandle(windows_sys::Win32::Foundation::HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an owned Win32 handle opened by `OpenProcessToken`.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
        }
    }
}

struct OwnedLocalAlloc(*mut core::ffi::c_void);

impl Drop for OwnedLocalAlloc {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `LocalAlloc` via Win32 Security/SDDL APIs
            // and has not yet been freed.
            unsafe { windows_sys::Win32::Foundation::LocalFree(self.0) };
        }
    }
}

pub(crate) fn to_wide_os(s: &std::ffi::OsStr) -> Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let mut wide: Vec<u16> = s.encode_wide().collect();
    if wide.contains(&0) {
        bail!("path contains an interior NUL byte");
    }
    wide.push(0);
    Ok(wide)
}

pub fn current_user_sid_string() -> Result<String> {
    static SID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if let Some(sid) = SID.get() {
        return Ok(sid.clone());
    }
    // SAFETY: this pseudo-handle is always valid for our own process.
    let sid =
        process_user_sid(unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() })?;
    Ok(SID.get_or_init(|| sid).clone())
}

/// Resolve the owner of the process identified by the OS on a local pipe.
pub fn process_user_sid_string(pid: u32) -> Result<String> {
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: OpenProcess accepts any PID. Only a successful handle is owned.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return Err(std::io::Error::last_os_error()).context("open pipe peer process");
    }
    let process = OwnedHandle(process);
    process_user_sid(process.0)
}

fn process_user_sid(process: windows_sys::Win32::Foundation::HANDLE) -> Result<String> {
    use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, GetLastError, HANDLE};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Threading::OpenProcessToken;
    use windows_sys::core::PWSTR;

    let mut token_raw: HANDLE = std::ptr::null_mut();
    // SAFETY: the caller keeps the process handle live and token_raw is a valid out-pointer.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut token_raw) } == 0 {
        return Err(std::io::Error::last_os_error()).context("open process token");
    }
    let token = OwnedHandle(token_raw);

    let mut needed: u32 = 0;
    // SAFETY: Querying required buffer length with a null buffer and zero length is documented.
    let ok = unsafe {
        GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &raw mut needed)
    };
    if ok == 0 {
        // SAFETY: `GetLastError` reads thread-local error immediately after `GetTokenInformation`.
        let err = unsafe { GetLastError() };
        if err != ERROR_INSUFFICIENT_BUFFER {
            return Err(std::io::Error::from_raw_os_error(err as i32))
                .context("measure current user token buffer");
        }
    }
    if (needed as usize) < std::mem::size_of::<TOKEN_USER>() {
        bail!("unexpected TOKEN_USER buffer size: {needed}");
    }
    const {
        assert!(std::mem::align_of::<u64>() >= std::mem::align_of::<TOKEN_USER>());
    }
    let words = (needed as usize).div_ceil(std::mem::size_of::<u64>());
    let mut buf = vec![0_u64; words];
    let buf_bytes = (buf.len() * std::mem::size_of::<u64>()) as u32;
    // SAFETY: `buf` is `u64`-aligned (>= `align_of::<TOKEN_USER>()`) and `buf_bytes` bytes long.
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            buf.as_mut_ptr().cast(),
            buf_bytes,
            &raw mut needed,
        )
    } == 0
        || (needed as usize) < std::mem::size_of::<TOKEN_USER>()
    {
        return Err(std::io::Error::last_os_error()).context("read current user token SID");
    }
    // SAFETY: `GetTokenInformation` initialized at least `size_of::<TOKEN_USER>()` aligned bytes.
    let token_user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };
    if token_user.User.Sid.is_null() {
        bail!("process token returned a null user SID");
    }

    let mut sid_ptr: PWSTR = std::ptr::null_mut();
    // SAFETY: `token_user.User.Sid` points into `buf` (alive across this call) and `sid_ptr` is a
    // valid out-pointer freed on drop by `_sid_guard`.
    let sid_ok = unsafe { ConvertSidToStringSidW(token_user.User.Sid, &raw mut sid_ptr) };
    let _sid_guard = OwnedLocalAlloc(sid_ptr.cast());
    if sid_ok == 0 || sid_ptr.is_null() {
        return Err(std::io::Error::last_os_error()).context("format current user SID");
    }
    // SAFETY: `ConvertSidToStringSidW` succeeded and promises a NUL-terminated UTF-16 string
    // valid until `_sid_guard` drops.
    let slice = unsafe { crate::pwstr_as_u16_slice(sid_ptr) };
    String::from_utf16(slice).context("decode current user SID as UTF-16")
}

fn private_security_descriptor(is_dir: bool) -> Result<OwnedLocalAlloc> {
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::PSECURITY_DESCRIPTOR;

    let sid = current_user_sid_string()?;
    let sddl = if is_dir {
        format!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;{sid})")
    } else {
        format!("D:P(A;;FA;;;SY)(A;;FA;;;{sid})")
    };
    let sddl_w: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `sddl_w` is NUL-terminated UTF-16 and `sd` is an out-pointer freed by `OwnedLocalAlloc`.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_w.as_ptr(),
            SDDL_REVISION_1,
            &raw mut sd,
            std::ptr::null_mut(),
        )
    };
    let owned = OwnedLocalAlloc(sd);
    if ok == 0 || sd.is_null() {
        return Err(std::io::Error::last_os_error())
            .context("build private Windows security descriptor");
    }
    Ok(owned)
}

/// Windows half of [`super::create_private_file_new`]; the caller has checked the path for links.
pub(super) fn create_private_file_win(path: &Path) -> Result<std::fs::File> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{
        CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OPEN_REPARSE_POINT,
    };

    let sd = private_security_descriptor(false)?;
    let wide = to_wide_os(path.as_os_str())?;
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: 0,
    };
    // SAFETY: `wide` is NUL-terminated UTF-16 and `sa` points to `sd.0`, which stays alive
    // for the entire `CreateFileW` call.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_WRITE,
            0,
            &raw const sa,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        let err = std::io::Error::last_os_error();
        drop(sd);
        return Err(err).with_context(|| format!("create {}", path.display()));
    }
    drop(sd);
    // SAFETY: `handle` is a valid, newly created file handle owned exclusively by this caller.
    let file = unsafe { std::fs::File::from_raw_handle(handle as _) };
    Ok(file)
}

pub(super) fn open_handle_no_follow(
    path: &Path,
    expect_dir: Option<bool>,
    access: u32,
) -> Result<(OwnedHandle, bool)> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
        OPEN_EXISTING,
    };

    let wide = to_wide_os(path.as_os_str())?;
    let flags = FILE_FLAG_OPEN_REPARSE_POINT
        | if expect_dir != Some(false) {
            FILE_FLAG_BACKUP_SEMANTICS
        } else {
            0
        };
    // SAFETY: `wide` is NUL-terminated UTF-16; `CreateFileW` opens the leaf without following
    // reparse points (`FILE_FLAG_OPEN_REPARSE_POINT`).
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            flags,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("open {}", path.display()));
    }
    let owned = OwnedHandle(handle);
    // SAFETY: `BY_HANDLE_FILE_INFORMATION` is a plain Win32 struct of integers/timestamps.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `owned.0` is a valid open handle and `info` is a writable `BY_HANDLE_FILE_INFORMATION`.
    if unsafe { GetFileInformationByHandle(owned.0, &raw mut info) } == 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("inspect {}", path.display()));
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        bail!(
            "symlinks/reparse points are not allowed: {}",
            path.display()
        );
    }
    let is_handle_dir = info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
    if expect_dir == Some(true) && !is_handle_dir {
        bail!("expected directory: {}", path.display());
    }
    if expect_dir == Some(false) && is_handle_dir {
        bail!("expected regular file: {}", path.display());
    }
    Ok((owned, is_handle_dir))
}

pub(super) fn create_private_dir_win(dir: &Path) -> Result<()> {
    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;

    // Caller contract: `ensure_private_dir` already validated `reject_parent_dir` and `no_links` on the
    // full target path and verified every existing ancestor is not a link, avoiding O(depth^2) re-walks.
    let sd = private_security_descriptor(true)?;
    let wide_dir = to_wide_os(dir.as_os_str())?;
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: 0,
    };
    // SAFETY: `wide_dir` is NUL-terminated UTF-16 and `sa` points to `sd.0`, which stays alive
    // for the entire `CreateDirectoryW` call.
    if unsafe { CreateDirectoryW(wide_dir.as_ptr(), &raw const sa) } == 0 {
        // SAFETY: `GetLastError` reads the error from the immediately preceding `CreateDirectoryW`.
        let err = unsafe { GetLastError() };
        if err == ERROR_ALREADY_EXISTS {
            let meta = std::fs::symlink_metadata(dir)
                .with_context(|| format!("inspect state directory {}", dir.display()))?;
            if crate::is_link_meta(&meta) {
                bail!("symlinks/reparse points are not allowed: {}", dir.display());
            }
            if meta.file_type().is_dir() {
                if dir_needs_acl_restriction(dir)? {
                    restrict_to_current_user(dir, true)?;
                }
                return Ok(());
            }
        }
        return Err(std::io::Error::from_raw_os_error(err as i32))
            .with_context(|| format!("create state directory {}", dir.display()));
    }
    Ok(())
}

pub(crate) fn dir_needs_acl_restriction(dir: &Path) -> Result<bool> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, GetSecurityInfo, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACCESS_DENIED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION,
        AclSizeInformation, DACL_SECURITY_INFORMATION, GetAce, GetAclInformation,
        GetSecurityDescriptorControl, INHERITED_ACE, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
    };
    use windows_sys::Win32::Storage::FileSystem::READ_CONTROL;
    const ACCESS_ALLOWED_ACE_TYPE: u32 = 0;
    const ACCESS_DENIED_ACE_TYPE: u32 = 1;

    let (handle, is_dir) = open_handle_no_follow(dir, None, READ_CONTROL)?;
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut sd_raw: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `handle.0` is an open file/directory handle and `dacl`/`sd_raw` are valid out-pointers;
    // `sd_raw` is unconditionally managed and freed by `_sd`.
    let err = unsafe {
        GetSecurityInfo(
            handle.0,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut dacl,
            std::ptr::null_mut(),
            &raw mut sd_raw,
        )
    };
    let _sd = OwnedLocalAlloc(sd_raw);
    if err != ERROR_SUCCESS {
        return Err(std::io::Error::from_raw_os_error(err as i32))
            .with_context(|| format!("inspect permissions on {}", dir.display()));
    }
    if sd_raw.is_null() || dacl.is_null() {
        return Ok(true);
    }

    let mut control: u16 = 0;
    let mut rev: u32 = 0;
    // SAFETY: `sd_raw` is non-null and kept alive by `_sd`.
    if unsafe { GetSecurityDescriptorControl(sd_raw, &raw mut control, &raw mut rev) } == 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("inspect security descriptor control on {}", dir.display()));
    }
    if (control & SE_DACL_PROTECTED) == 0 {
        return Ok(true);
    }

    let mut size_info = ACL_SIZE_INFORMATION {
        AceCount: 0,
        AclBytesInUse: 0,
        AclBytesFree: 0,
    };
    // SAFETY: `dacl` points inside `_sd` and `size_info` matches `ACL_SIZE_INFORMATION`.
    if unsafe {
        GetAclInformation(
            dacl,
            (&raw mut size_info).cast(),
            std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("inspect ACL size on {}", dir.display()));
    }
    // An empty protected DACL grants nobody access: repair it rather than trust it.
    if size_info.AceCount == 0 {
        return Ok(true);
    }
    let owner_sid = current_user_sid_string()?;
    for idx in 0..size_info.AceCount {
        let mut ace_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: `idx < size_info.AceCount` and `dacl` remains valid through `_sd`.
        if unsafe { GetAce(dacl, idx, &raw mut ace_ptr) } == 0 || ace_ptr.is_null() {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("read ACL entry {idx} on {}", dir.display()));
        }
        // SAFETY: Every ACE in a Win32 ACL is DWORD-aligned and begins with `ACE_HEADER`.
        let header = unsafe { &*ace_ptr.cast::<ACE_HEADER>() };
        if u32::from(header.AceFlags) & INHERITED_ACE != 0 {
            return Ok(true);
        }
        // Directory entries must pass on to children, as `private_security_descriptor(true)` writes them.
        const OBJECT_INHERIT_ACE: u32 = 0x1;
        const CONTAINER_INHERIT_ACE: u32 = 0x2;
        let inherit = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
        if is_dir && u32::from(header.AceFlags) & inherit != inherit {
            return Ok(true);
        }
        let sid_ptr: PSID = match u32::from(header.AceType) {
            ACCESS_ALLOWED_ACE_TYPE => {
                // SAFETY: `AceType == ACCESS_ALLOWED_ACE_TYPE` means `ace_ptr` is an `ACCESS_ALLOWED_ACE`
                // whose `SidStart` field is the start of the inline `SID`.
                unsafe {
                    (&raw const (*ace_ptr.cast::<ACCESS_ALLOWED_ACE>()).SidStart)
                        .cast::<core::ffi::c_void>()
                        .cast_mut()
                }
            }
            ACCESS_DENIED_ACE_TYPE => {
                // SAFETY: `AceType == ACCESS_DENIED_ACE_TYPE` means `ace_ptr` is an `ACCESS_DENIED_ACE`
                // whose `SidStart` field is the start of the inline `SID`.
                unsafe {
                    (&raw const (*ace_ptr.cast::<ACCESS_DENIED_ACE>()).SidStart)
                        .cast::<core::ffi::c_void>()
                        .cast_mut()
                }
            }
            _ => return Ok(true),
        };
        let mut sid_wstr: *mut u16 = std::ptr::null_mut();
        // SAFETY: `sid_ptr` points to the inline SID inside `_sd` and `sid_wstr` is freed by `OwnedLocalAlloc`.
        let sid_ok = unsafe { ConvertSidToStringSidW(sid_ptr, &raw mut sid_wstr) };
        let _sid_guard = OwnedLocalAlloc(sid_wstr.cast());
        if sid_ok == 0 || sid_wstr.is_null() {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("format ACL entry {idx} SID on {}", dir.display()));
        }
        // SAFETY: `ConvertSidToStringSidW` succeeded and promises a NUL-terminated UTF-16 string
        // valid until `_sid_guard` drops.
        let sid_str = String::from_utf16_lossy(unsafe { crate::pwstr_as_u16_slice(sid_wstr) });
        if sid_str != owner_sid && sid_str != "S-1-5-18" {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn restrict_to_current_user(path: &Path, is_dir: bool) -> Result<()> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::Security::Authorization::{SE_FILE_OBJECT, SetSecurityInfo};
    use windows_sys::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl,
        PROTECTED_DACL_SECURITY_INFORMATION,
    };
    use windows_sys::Win32::Storage::FileSystem::{READ_CONTROL, WRITE_DAC};

    let (handle, _) = open_handle_no_follow(path, Some(is_dir), READ_CONTROL | WRITE_DAC)?;
    let sd = private_security_descriptor(is_dir)?;
    let mut present = 0;
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut defaulted = 0;
    // SAFETY: `sd.0` is a valid security descriptor converted from SDDL; `dacl` points into `sd.0`
    // and remains valid until `sd` drops at the end of this function.
    let ok = unsafe {
        GetSecurityDescriptorDacl(sd.0, &raw mut present, &raw mut dacl, &raw mut defaulted)
    };
    if ok == 0 || present == 0 || dacl.is_null() {
        return Err(std::io::Error::last_os_error())
            .context("extract DACL from security descriptor");
    }
    // SAFETY: `handle.0` is a non-reparse leaf handle and `dacl` points into `sd`.
    let err = unsafe {
        SetSecurityInfo(
            handle.0,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            dacl,
            std::ptr::null_mut(),
        )
    };
    if err != ERROR_SUCCESS {
        return Err(std::io::Error::from_raw_os_error(err as i32))
            .with_context(|| format!("could not restrict {} to the current user", path.display()));
    }
    Ok(())
}
