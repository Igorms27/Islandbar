use std::io::Read;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MAX: usize = 200_000;

pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

fn drain(src: Option<Box<dyn Read + Send>>) -> Arc<Mutex<Vec<u8>>> {
    let buf = Arc::new(Mutex::new(Vec::new()));
    if let Some(mut s) = src {
        let b = buf.clone();
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match s.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Ok(mut g) = b.lock() {
                            if g.len() < MAX {
                                g.extend_from_slice(&chunk[..n]);
                            }
                        }
                    }
                }
            }
        });
    }
    buf
}

fn grab(b: &Arc<Mutex<Vec<u8>>>) -> String {
    match b.lock() {
        Ok(g) => String::from_utf8_lossy(&g).to_string(),
        Err(_) => String::new(),
    }
}

pub fn run(cmdline: &str, timeout: Duration) -> Output {
    let spawned = Command::new("cmd.exe")
        .raw_arg(format!("/C {cmdline}"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();

    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            return Output { code: -1, stdout: String::new(), stderr: e.to_string() }
        }
    };

    let out = drain(child.stdout.take().map(|s| Box::new(s) as Box<dyn Read + Send>));
    let err = drain(child.stderr.take().map(|s| Box::new(s) as Box<dyn Read + Send>));

    let deadline = Instant::now() + timeout;
    let code = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.code().unwrap_or(-1),
            Ok(None) => {
                if Instant::now() > deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break -9;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break -1,
        }
    };

    std::thread::sleep(Duration::from_millis(120));
    Output { code, stdout: grab(&out), stderr: grab(&err) }
}