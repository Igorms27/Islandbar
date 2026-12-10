use std::os::windows::process::CommandExt;

use serde_json::json;

fn env(k: &str) -> String {
    std::env::var(k).unwrap_or_default()
}

pub fn fingerprint() -> serde_json::Value {
    let admin = unsafe { windows::Win32::UI::Shell::IsUserAnAdmin() }.as_bool();
    let uptime = unsafe { windows::Win32::System::SystemInformation::GetTickCount64() } / 1000;
    let (w, h) = unsafe {
        (
            windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
                windows::Win32::UI::WindowsAndMessaging::SM_CXSCREEN,
            ),
            windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
                windows::Win32::UI::WindowsAndMessaging::SM_CYSCREEN,
            ),
        )
    };
    let ver = std::process::Command::new("cmd.exe")
        .raw_arg("/C ver")
        .creation_flags(0x0800_0000)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();

    json!({
        "host": env("COMPUTERNAME"),
        "user": env("USERNAME"),
        "domain": env("USERDOMAIN"),
        "os": ver,
        "arch": env("PROCESSOR_ARCHITECTURE"),
        "admin": admin,
        "uptime_s": uptime,
        "screen": [w, h],
        "user_dir": env("USERPROFILE"),
        "ver": env!("CARGO_PKG_VERSION"),
    })
}