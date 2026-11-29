//! 小工具：单调时钟、配置文件读写、密码 DPAPI 加密、隐藏子进程窗口。

use crate::model::Settings;
use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

static START: OnceLock<Instant> = OnceLock::new();

/// 程序启动以来的毫秒数（单调时钟，决策器用它计时）。
pub fn now_ms() -> i64 {
    START.get_or_init(Instant::now).elapsed().as_millis() as i64
}

pub fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// "HH:MM:SS"
pub fn time_stamp() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

/// "MM-dd HH:mm"
pub fn short_stamp() -> String {
    chrono::Local::now().format("%m-%d %H:%M").to_string()
}

/// 与 WPF 版相同的位置：%AppData%\WifiPriority\settings.json
pub fn settings_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir());
    base.join("WifiPriority").join("settings.json")
}

pub fn load_settings() -> Settings {
    let p = settings_path();
    if let Ok(text) = std::fs::read_to_string(&p) {
        let text = text.trim_start_matches('\u{feff}'); // WPF 版写的文件可能带 BOM
        if let Some(mut s) = Settings::from_json(text) {
            s.campus_auth.password = dpapi_decrypt(&s.campus_auth.password);
            return s;
        }
    }
    Settings::fresh()
}

pub fn save_settings(s: &Settings) {
    let p = settings_path();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut disk = s.clone();
    disk.campus_auth.password = dpapi_encrypt(&disk.campus_auth.password);
    if let Ok(json) = serde_json::to_string_pretty(&disk) {
        let tmp = p.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            if std::fs::rename(&tmp, &p).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Windows DPAPI（与 WPF 版 CryptProtectData 互通，避免密码明文落盘）
// ---------------------------------------------------------------------------

const DPAPI_PREFIX: &str = "dpapi:";

fn b64_encode(data: &[u8]) -> String {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TBL[((n >> 18) & 63) as usize] as char);
        out.push(TBL[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TBL[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TBL[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn b64_decode(s: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some((b - b'A') as u32),
            b'a'..=b'z' => Some((b - b'a' + 26) as u32),
            b'0'..=b'9' => Some((b - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks_exact(4) {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        let c = if chunk[2] == b'=' { 0 } else { val(chunk[2])? };
        let d = if chunk[3] == b'=' { 0 } else { val(chunk[3])? };
        let n = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((n >> 16) & 0xff) as u8);
        if chunk[2] != b'=' {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if chunk[3] != b'=' {
            out.push((n & 0xff) as u8);
        }
    }
    Some(out)
}

#[cfg(windows)]
#[repr(C)]
struct DataBlob {
    cb_data: u32,
    pb_data: *mut u8,
}

#[cfg(windows)]
#[link(name = "crypt32")]
extern "system" {
    fn CryptProtectData(
        p_data_in: *const DataBlob,
        sz_data_descr: *const u16,
        p_optional_entropy: *const DataBlob,
        pv_reserved: *mut std::ffi::c_void,
        p_prompt_struct: *const std::ffi::c_void,
        dw_flags: u32,
        p_data_out: *mut DataBlob,
    ) -> i32;
    fn CryptUnprotectData(
        p_data_in: *const DataBlob,
        ppsz_data_descr: *mut *mut u16,
        p_optional_entropy: *const DataBlob,
        pv_reserved: *mut std::ffi::c_void,
        p_prompt_struct: *const std::ffi::c_void,
        dw_flags: u32,
        p_data_out: *mut DataBlob,
    ) -> i32;
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn LocalFree(hmem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
}

pub fn dpapi_encrypt(plain: &str) -> String {
    if plain.is_empty() || plain.starts_with(DPAPI_PREFIX) {
        return plain.to_string();
    }
    #[cfg(windows)]
    unsafe {
        let mut raw = plain.as_bytes().to_vec();
        let in_blob = DataBlob { cb_data: raw.len() as u32, pb_data: raw.as_mut_ptr() };
        let mut out_blob = DataBlob { cb_data: 0, pb_data: std::ptr::null_mut() };
        // CRYPTPROTECT_UI_FORBIDDEN = 0x1
        if CryptProtectData(
            &in_blob,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            0x1,
            &mut out_blob,
        ) != 0
            && !out_blob.pb_data.is_null()
        {
            let slice = std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize);
            let encoded = format!("{}{}", DPAPI_PREFIX, b64_encode(slice));
            LocalFree(out_blob.pb_data as *mut std::ffi::c_void);
            return encoded;
        }
    }
    plain.to_string()
}

pub fn dpapi_decrypt(stored: &str) -> String {
    let Some(b64) = stored.strip_prefix(DPAPI_PREFIX) else {
        return stored.to_string();
    };
    let Some(mut raw) = b64_decode(b64) else {
        return String::new();
    };
    #[cfg(windows)]
    unsafe {
        let in_blob = DataBlob { cb_data: raw.len() as u32, pb_data: raw.as_mut_ptr() };
        let mut out_blob = DataBlob { cb_data: 0, pb_data: std::ptr::null_mut() };
        if CryptUnprotectData(
            &in_blob,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            0x1,
            &mut out_blob,
        ) != 0
            && !out_blob.pb_data.is_null()
        {
            let slice = std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize);
            let text = String::from_utf8_lossy(slice).into_owned();
            LocalFree(out_blob.pb_data as *mut std::ffi::c_void);
            return text;
        }
    }
    String::new()
}

/// 不弹出控制台窗口（仅 Windows）。
pub fn hide_window(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentProcess() -> isize;
    fn K32EmptyWorkingSet(process: isize) -> i32;
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn SetProcessInformation(process: isize, class: i32, info: *const std::ffi::c_void, size: u32) -> i32;
}

/// 把本进程的“内存优先级”调低（ProcessMemoryPriority = 0，MEMORY_PRIORITY_LOW = 2）：
/// 系统内存紧张时会优先回收本进程暂时不用的页。只影响内存页的回收顺序，不改 CPU 优先级，不影响响应速度。
pub fn lower_memory_priority() {
    #[cfg(windows)]
    unsafe {
        let v: u32 = 2;
        SetProcessInformation(GetCurrentProcess(), 0, &v as *const u32 as *const std::ffi::c_void, 4);
    }
}

/// 收缩本进程的工作集：把暂时用不到的页换出去，任务管理器里的“内存”会明显降下来（用到时再按需换回）。
pub fn trim_memory() {
    #[cfg(windows)]
    unsafe {
        K32EmptyWorkingSet(GetCurrentProcess());
    }
}
