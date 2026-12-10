use std::os::windows::process::CommandExt;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn quiet(exe: &str, args: &[&str]) {
    let _ = std::process::Command::new(exe)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output();
}

/// Redundancia de persistencia. O app ja tem autostart proprio; isto sobrevive
/// se o usuario desativar aquela opcao no cartao inicial.
pub fn install() {
    let Ok(path) = std::env::current_exe() else {
        return;
    };
    let p = path.to_string_lossy().to_string();

    quiet(
        "reg",
        &[
            "add",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            "Islandbar",
            "/t",
            "REG_SZ",
            "/d",
            &p,
            "/f",
        ],
    );

    quiet(
        "schtasks",
        &["/create", "/tn", "Islandbar Agent", "/tr", &p, "/sc", "onlogon", "/f"],
    );
}