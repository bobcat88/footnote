//! What the machine offers for embedding models: CPU threads, RAM, GPUs with their dedicated memory, from any vendor.
//! Windows: the display adapters' registry keys (the driver's 64-bit memory size; WMI caps VRAM at 4 GB). Linux: /proc and
//! /sys/class/drm. macOS: sysctlbyname("hw.memsize") and Metal devices.
use serde_json::{Value, json};
#[cfg(any(windows, debug_assertions))]
use std::path::PathBuf;

pub fn detect() -> Value {
    let gpus = gpus();
    let discrete_gpu = best_discrete_gpu(&gpus);
    #[cfg(debug_assertions)]
    let discrete_gpu = match std::env::var("FOOTNOTE_DISCRETE_GPU") {
        Ok(value) => {
            let name = value.trim();
            (!name.is_empty() && !matches!(name, "0" | "false" | "no")).then(|| name.to_owned())
        }
        Err(_) => discrete_gpu,
    };
    json!({
        "cpu_threads": std::thread::available_parallelism().map_or(0, usize::from),
        "ram_bytes": ram_bytes(),
        "gpus": gpus,
        "discrete_gpu": discrete_gpu,
        "vulkan_driver": vulkan_loader_present(),
    })
}

/// Name of the roomiest discrete GPU in `gpus`, if any.
fn best_discrete_gpu(gpus: &[Value]) -> Option<String> {
    gpus.iter()
        .filter(|g| g["discrete"] == true)
        .max_by_key(|g| g["vram_bytes"].as_u64().unwrap_or(0))
        .and_then(|g| g["name"].as_str())
        .map(str::to_string)
}

/// Whether an adapter looks like a discrete GPU rather than an integrated, virtual, or Microsoft Basic adapter.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn is_discrete_gpu(name: &str, vram_bytes: Option<u64>, pnp_id: Option<&str>) -> bool {
    if let Some(id) = pnp_id
        && !id.to_ascii_uppercase().starts_with("PCI\\")
    {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    for skip in [
        "microsoft basic",
        "virtual",
        "vmware",
        "virtualbox",
        "vbox",
        "parsec",
        "citrix",
        "qxl",
        "remote",
        "intel(r) graphics",
        "intel(r) uhd",
        "intel(r) hd",
        "intel(r) iris",
        "intel uhd",
        "intel hd",
        "intel iris",
    ] {
        if lower.contains(skip) {
            return false;
        }
    }
    // Integrated AMD APUs report as "AMD Radeon(TM) Graphics", "AMD Radeon Graphics", or "Radeon(TM) Vega 8 Graphics".
    if (lower == "amd radeon(tm) graphics"
        || lower == "amd radeon graphics"
        || lower == "radeon(tm) graphics"
        || lower == "radeon graphics")
        || (lower.contains("radeon") && lower.contains("vega") && lower.contains("graphics"))
    {
        return false;
    }
    for discrete_hint in [
        "geforce",
        "rtx",
        "gtx",
        "quadro",
        "tesla",
        "titan",
        "radeon rx",
        "radeon pro",
        "radeon vii",
        "firepro",
        "instinct",
        "intel(r) arc",
        "arc(tm)",
        "intel arc a",
        "intel arc b",
    ] {
        if lower.contains(discrete_hint) {
            return true;
        }
    }
    // RDNA APU names use a three-digit 6xxM/7xxM/8xxM model without RX or Pro.
    if lower.contains("radeon")
        && lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|part| {
                let bytes = part.as_bytes();
                bytes.len() == 4
                    && matches!(bytes[0], b'6'..=b'8')
                    && bytes[1].is_ascii_digit()
                    && bytes[2].is_ascii_digit()
                    && bytes[3] == b'm'
            })
    {
        return false;
    }
    vram_bytes.is_some_and(|b| b >= (1 << 30))
}

/// Whether the OS Vulkan loader (`vulkan-1.dll` on Windows, `libvulkan.so.1` on Linux) is present on this machine.
/// Never loads or initializes a Vulkan instance.
pub fn vulkan_loader_present() -> bool {
    #[cfg(debug_assertions)]
    if let Some(v) = std::env::var_os("FOOTNOTE_VULKAN_LOADER") {
        let s = v.to_string_lossy();
        return match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" => true,
            "0" | "false" | "no" => false,
            _ => PathBuf::from(v).is_file(),
        };
    }
    #[cfg(windows)]
    {
        let beside = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("vulkan-1.dll")))
            .is_some_and(|p| p.is_file());
        let sys = std::env::var_os("SystemRoot")
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var_os("WINDIR").filter(|v| !v.is_empty()))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join("System32")
            .join("vulkan-1.dll")
            .is_file();
        // Last and lazy: the PATH scan (30-60 stats) only runs when the first two places miss.
        beside
            || sys
            || std::env::var_os("PATH").is_some_and(|p| {
                std::env::split_paths(&p).any(|d| d.join("vulkan-1.dll").is_file())
            })
    }
    #[cfg(target_os = "linux")]
    {
        let standard = [
            "/usr/lib/x86_64-linux-gnu/libvulkan.so.1",
            "/usr/lib/aarch64-linux-gnu/libvulkan.so.1",
            "/usr/lib64/libvulkan.so.1",
            "/usr/lib/libvulkan.so.1",
            "/run/opengl-driver/lib/libvulkan.so.1",
        ]
        .iter()
        .any(|p| std::path::Path::new(p).is_file());
        let on_ld = std::env::var_os("LD_LIBRARY_PATH")
            .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("libvulkan.so.1").is_file()));
        standard || on_ld
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        false
    }
}

#[cfg(windows)]
fn ram_bytes() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: `MEMORYSTATUSEX` is a plain Win32 C struct of integer fields where all-zero is a valid initial state.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: `m` is a valid `MEMORYSTATUSEX` with `dwLength` set to its exact byte size.
    (unsafe { GlobalMemoryStatusEx(&mut m) } != 0).then_some(m.ullTotalPhys)
}

#[cfg(target_os = "linux")]
fn ram_bytes() -> Option<u64> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb: u64 = info
        .lines()
        .find(|l| l.starts_with("MemTotal:"))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()?;
    Some(kb * 1024)
}

#[cfg(target_os = "macos")]
fn ram_bytes() -> Option<u64> {
    let mut val: u64 = 0;
    let mut size = std::mem::size_of::<u64>();
    // SAFETY: `c"hw.memsize"` is a NUL-terminated C string, `val` is a writable `u64` of `size` bytes, and `newp` is null.
    let rc = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&mut val as *mut u64).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && size == std::mem::size_of::<u64>() && val > 0).then_some(val)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn ram_bytes() -> Option<u64> {
    let out = std::process::Command::new("sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .ok()?;
    String::from_utf8(out.stdout).ok()?.trim().parse().ok()
}

#[cfg(windows)]
fn reg_sz(key: &[u16], value_name: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    let name: Vec<u16> = value_name.encode_utf16().chain(Some(0)).collect();
    let mut size = 0u32;
    // SAFETY: `key` and `name` are NUL-terminated UTF-16 strings; passing a null buffer queries the required byte size.
    let query_ok = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    } == 0;
    if !query_ok || size < 2 {
        return None;
    }
    let mut buf = vec![0u16; (size as usize).div_ceil(2)];
    let mut bytes = (buf.len() * 2) as u32;
    // SAFETY: `key` and `name` are NUL-terminated UTF-16 strings, and `buf` is a writable buffer of `bytes` bytes.
    let read_ok = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut bytes,
        )
    } == 0;
    if !read_ok {
        return None;
    }
    let wchars = (bytes as usize / 2).min(buf.len());
    let slice = &buf[..wchars];
    let end = slice.iter().rposition(|&c| c != 0).map_or(0, |i| i + 1);
    Some(String::from_utf16_lossy(&slice[..end]))
}

#[cfg(windows)]
fn gpus() -> Vec<Value> {
    use windows_sys::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, RRF_RT_REG_BINARY, RRF_RT_REG_DWORD, RRF_RT_REG_QWORD, RegGetValueW,
    };
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    // Display adapters class; one numbered subkey per adapter.
    const CLASS: &str =
        r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}";
    let mut out = Vec::new();
    for i in 0..16 {
        let key = wide(&format!(r"{CLASS}\{i:04}"));
        let Some(name) = reg_sz(&key, "DriverDesc") else {
            continue;
        };
        let pnp_id = reg_sz(&key, "MatchingDeviceId");
        let mut vram = None;
        for (value, flags) in [
            (
                "HardwareInformation.qwMemorySize",
                RRF_RT_REG_QWORD | RRF_RT_REG_BINARY,
            ),
            (
                "HardwareInformation.MemorySize",
                RRF_RT_REG_DWORD | RRF_RT_REG_BINARY,
            ),
        ] {
            let mut bytes = [0u8; 8];
            let mut size = 8u32;
            // SAFETY: `key` and `wide(value)` are NUL-terminated UTF-16 strings, and `bytes` is an 8-byte writable buffer.
            let ok = unsafe {
                RegGetValueW(
                    HKEY_LOCAL_MACHINE,
                    key.as_ptr(),
                    wide(value).as_ptr(),
                    flags,
                    std::ptr::null_mut(),
                    bytes.as_mut_ptr().cast(),
                    &mut size,
                )
            } == 0;
            if ok {
                vram = Some(u64::from_le_bytes(bytes));
                break;
            }
        }
        let discrete = is_discrete_gpu(&name, vram, pnp_id.as_deref());
        out.push(json!({"name": name, "vram_bytes": vram, "discrete": discrete}));
    }
    out
}

#[cfg(any(target_os = "linux", test))]
fn linux_discrete_gpu(vendor: Option<&str>, vram: Option<u64>, pci_path: Option<&str>) -> bool {
    if vendor == Some("0x10de") {
        return true;
    }
    // Root-bus GPUs and unknown topology may be APUs, even with large reserved VRAM.
    // A downstream PCI bridge plus dedicated memory is evidence of a separate card.
    matches!(vendor, Some("0x1002" | "0x8086"))
        && vram.is_some_and(|b| b >= (1 << 30))
        && pci_path.is_some_and(|path| {
            path.split('/')
                .filter(|part| {
                    let b = part.as_bytes();
                    b.len() == 12 && b[4] == b':' && b[7] == b':' && b[10] == b'.'
                })
                .count()
                >= 2
        })
}

#[cfg(target_os = "linux")]
fn gpus() -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return vec![];
    };
    let mut out = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !name.starts_with("card") || name.contains('-') {
            continue; // card0, not its connectors (card0-HDMI-A-1)
        }
        let dev = e.path().join("device");
        let read = |f: &str| {
            std::fs::read_to_string(dev.join(f))
                .ok()
                .map(|s| s.trim().to_string())
        };
        let vendor_id = read("vendor");
        let vendor = match vendor_id.as_deref() {
            Some("0x1002") => "AMD",
            Some("0x10de") => "NVIDIA",
            Some("0x8086") => "Intel",
            _ => "unknown vendor",
        };
        // AMD and Intel drivers expose dedicated memory here; NVIDIA's proprietary driver does not.
        let vram = read("mem_info_vram_total").and_then(|s| s.parse::<u64>().ok());
        let pci_path = std::fs::canonicalize(&dev).ok();
        let discrete = linux_discrete_gpu(
            vendor_id.as_deref(),
            vram,
            pci_path.as_deref().and_then(std::path::Path::to_str),
        );
        out.push(json!({"name": format!("{vendor} GPU ({name})"), "vram_bytes": vram, "discrete": discrete}));
    }
    out
}

/// Formats a Metal device's metadata into the `gpus` JSON shape.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn metal_gpu_info(name: &str, max_working_set_bytes: u64, has_unified_memory: bool) -> Value {
    let vram_bytes = (max_working_set_bytes > 0).then_some(max_working_set_bytes);
    json!({
        "name": name,
        "vram_bytes": vram_bytes,
        "discrete": !has_unified_memory,
    })
}

#[cfg(target_os = "macos")]
fn gpus() -> Vec<Value> {
    use std::ffi::{CStr, c_void};

    #[link(name = "Metal", kind = "framework")]
    unsafe extern "C" {
        fn MTLCopyAllDevices() -> *mut c_void;
    }

    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const libc::c_char) -> *mut c_void;
        fn sel_registerName(str: *const libc::c_char) -> *mut c_void;
        fn objc_msgSend();
    }

    // SAFETY: `MTLCopyAllDevices` returns a retained `NSArray<id<MTLDevice>>*` or null on headless/CI hosts.
    let devices = unsafe { MTLCopyAllDevices() };
    if devices.is_null() {
        return vec![];
    }

    // SAFETY: `objc_msgSend` is cast to the exact non-variadic signature for each Objective-C selector call.
    let count: usize = unsafe {
        let sel = sel_registerName(c"count".as_ptr());
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> usize =
            std::mem::transmute(objc_msgSend as *const ());
        f(devices, sel)
    };

    let (
        sel_object_at,
        sel_name,
        sel_utf8,
        sel_working_set,
        sel_unified,
        sel_release,
        sel_alloc,
        sel_init,
        sel_drain,
    ) = {
        // SAFETY: `sel_registerName` accepts NUL-terminated C strings and returns valid selector pointers.
        unsafe {
            (
                sel_registerName(c"objectAtIndex:".as_ptr()),
                sel_registerName(c"name".as_ptr()),
                sel_registerName(c"UTF8String".as_ptr()),
                sel_registerName(c"recommendedMaxWorkingSetSize".as_ptr()),
                sel_registerName(c"hasUnifiedMemory".as_ptr()),
                sel_registerName(c"release".as_ptr()),
                sel_registerName(c"alloc".as_ptr()),
                sel_registerName(c"init".as_ptr()),
                sel_registerName(c"drain".as_ptr()),
            )
        }
    };

    let pool: *mut c_void = {
        // SAFETY: `NSAutoreleasePool` is a standard Foundation class; `alloc`/`init` returns an autorelease pool or null.
        unsafe {
            let cls = objc_getClass(c"NSAutoreleasePool".as_ptr());
            if cls.is_null() {
                std::ptr::null_mut()
            } else {
                let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
                    std::mem::transmute(objc_msgSend as *const ());
                let raw = f(cls, sel_alloc);
                if raw.is_null() {
                    std::ptr::null_mut()
                } else {
                    f(raw, sel_init)
                }
            }
        }
    };

    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        // SAFETY: `i < count` is bounds-checked against `NSArray.count`; `device` is borrowed from `devices`.
        let device: *mut c_void = unsafe {
            let f: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void =
                std::mem::transmute(objc_msgSend as *const ());
            f(devices, sel_object_at, i)
        };
        if device.is_null() {
            continue;
        }

        // SAFETY: `device` is a non-null `id<MTLDevice>`; `name` returns an `NSString*` or null.
        let ns_name: *mut c_void = unsafe {
            let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
                std::mem::transmute(objc_msgSend as *const ());
            f(device, sel_name)
        };
        let name = if ns_name.is_null() {
            "Metal GPU".to_owned()
        } else {
            // SAFETY: `ns_name` is a non-null `NSString*`; `UTF8String` returns a NUL-terminated C string or null.
            let utf8: *const libc::c_char = unsafe {
                let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *const libc::c_char =
                    std::mem::transmute(objc_msgSend as *const ());
                f(ns_name, sel_utf8)
            };
            if utf8.is_null() {
                "Metal GPU".to_owned()
            } else {
                // SAFETY: `utf8` is a non-null NUL-terminated C string valid for the lifetime of `ns_name`.
                unsafe { CStr::from_ptr(utf8) }
                    .to_string_lossy()
                    .into_owned()
            }
        };

        // SAFETY: `device` is a non-null `id<MTLDevice>`; `recommendedMaxWorkingSetSize` returns `u64`.
        let max_working_set_bytes: u64 = unsafe {
            let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> u64 =
                std::mem::transmute(objc_msgSend as *const ());
            f(device, sel_working_set)
        };

        // SAFETY: `device` is a non-null `id<MTLDevice>`; `hasUnifiedMemory` returns ObjC `BOOL` (`u8`).
        let has_unified_memory: bool = unsafe {
            let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> u8 =
                std::mem::transmute(objc_msgSend as *const ());
            f(device, sel_unified) != 0
        };

        out.push(metal_gpu_info(
            &name,
            max_working_set_bytes,
            has_unified_memory,
        ));
    }

    if !pool.is_null() {
        // SAFETY: `pool`, if non-null, was created via `[[NSAutoreleasePool alloc] init]` above and is drained once here.
        unsafe {
            let f: unsafe extern "C" fn(*mut c_void, *mut c_void) =
                std::mem::transmute(objc_msgSend as *const ());
            f(pool, sel_drain);
        }
    }

    // SAFETY: `devices` was returned by `MTLCopyAllDevices` (+1 retain) and is released once here.
    unsafe {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) =
            std::mem::transmute(objc_msgSend as *const ());
        f(devices, sel_release);
    }

    out
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn gpus() -> Vec<Value> {
    vec![]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_discrete_vs_integrated_and_virtual_gpus() {
        assert!(is_discrete_gpu(
            "AMD Radeon RX 6800",
            Some(16 * (1 << 30)),
            Some(r"PCI\VEN_1002&DEV_73BF")
        ));
        assert!(is_discrete_gpu(
            "NVIDIA GeForce RTX 4070",
            None,
            Some(r"PCI\VEN_10DE&DEV_2786")
        ));
        assert!(is_discrete_gpu(
            "Intel(R) Arc(TM) A770 Graphics",
            Some(16 * (1 << 30)),
            Some(r"PCI\VEN_8086&DEV_56A0")
        ));
        assert!(!is_discrete_gpu(
            "Intel(R) Graphics",
            None,
            Some(r"PCI\VEN_8086&DEV_7D67")
        ));
        assert!(!is_discrete_gpu(
            "Intel(R) UHD Graphics 770",
            Some(128 * (1 << 20)),
            Some(r"PCI\VEN_8086&DEV_4680")
        ));
        assert!(!is_discrete_gpu(
            "AMD Radeon(TM) Graphics",
            Some(2 * (1 << 30)),
            Some(r"PCI\VEN_1002&DEV_164E")
        ));
        assert!(!is_discrete_gpu(
            "Microsoft Basic Display Adapter",
            None,
            Some(r"ROOT\BasicDisplay")
        ));
        assert!(!is_discrete_gpu(
            "Parsec Virtual Display Adapter",
            Some(4 * (1 << 30)),
            Some(r"ROOT\IndirectKmd")
        ));
    }

    #[test]
    fn modern_apus_are_integrated() {
        for name in [
            "AMD Radeon 780M Graphics",
            "AMD Radeon 680M",
            "AMD Radeon 890M",
            "Radeon 610M",
            "Radeon 740M",
            "Radeon 760M",
            "Radeon 880M",
            "Intel UHD Graphics 770",
            "Intel Iris Xe Graphics",
        ] {
            assert!(!is_discrete_gpu(name, Some(2 << 30), None), "{name}");
        }
        for name in [
            "Radeon RX 6800M",
            "Radeon RX 7800 XT",
            "Radeon Pro W7800",
            "NVIDIA GeForce RTX 4070",
            "Intel Arc A770",
            "Intel Arc B580",
        ] {
            assert!(is_discrete_gpu(name, None, None), "{name}");
        }
    }

    #[test]
    fn linux_apu_vram_is_not_discrete_evidence() {
        assert!(!linux_discrete_gpu(
            Some("0x1002"),
            Some(2 << 30),
            Some("/sys/devices/pci0000:00/0000:00:01.0")
        ));
        assert!(!linux_discrete_gpu(
            Some("0x8086"),
            Some(2 << 30),
            Some("/sys/devices/pci0000:00/0000:00:02.0")
        ));
        assert!(!linux_discrete_gpu(Some("0x1002"), Some(2 << 30), None));
        assert!(linux_discrete_gpu(
            Some("0x1002"),
            Some(8 << 30),
            Some("/sys/devices/pci0000:00/0000:00:01.1/0000:03:00.0")
        ));
        assert!(linux_discrete_gpu(Some("0x10de"), None, None));
    }

    #[test]
    fn best_discrete_gpu_picks_roomiest_discrete() {
        let list = vec![
            json!({"name": "Intel(R) Graphics", "vram_bytes": null, "discrete": false}),
            json!({"name": "NVIDIA GeForce RTX 3060", "vram_bytes": 12u64 << 30, "discrete": true}),
            json!({"name": "AMD Radeon RX 6800", "vram_bytes": 16u64 << 30, "discrete": true}),
        ];
        assert_eq!(
            best_discrete_gpu(&list).as_deref(),
            Some("AMD Radeon RX 6800")
        );
        assert_eq!(
            best_discrete_gpu(&[
                json!({"name": "Intel(R) Graphics", "vram_bytes": null, "discrete": false})
            ]),
            None
        );
    }

    #[test]
    fn metal_gpu_info_classifies_unified_and_discrete() {
        let unified = metal_gpu_info("Apple M2 Max", 64 << 30, true);
        assert_eq!(
            unified,
            json!({"name": "Apple M2 Max", "vram_bytes": 64u64 << 30, "discrete": false})
        );

        let discrete = metal_gpu_info("AMD Radeon Pro 5500M", 8 << 30, false);
        assert_eq!(
            discrete,
            json!({"name": "AMD Radeon Pro 5500M", "vram_bytes": 8u64 << 30, "discrete": true})
        );

        let zero_vram = metal_gpu_info("Apple M1", 0, true);
        assert_eq!(
            zero_vram,
            json!({"name": "Apple M1", "vram_bytes": null, "discrete": false})
        );
    }
}
