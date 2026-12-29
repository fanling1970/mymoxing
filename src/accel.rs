// 加速引擎（Strata / Magnitude）：检测安装与版本、检查更新、跑官方安装脚本
// 运行模型需要各自引擎的启动参数，未确认前不在这里硬接
use crate::{Ctx, Reply};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Read},
    path::PathBuf,
    process::{Command, Stdio},
    sync::Mutex,
    time::{Duration, Instant},
};
use tauri::Emitter;

const REPO: &str = "Niko1221/Strata";
const INSTALL_PS1: &str = "https://github.com/Niko1221/Strata/releases/latest/download/install.ps1";
const UA: &str = "mymoxing/1.0";

static LATEST: Mutex<Option<(Instant, Option<String>)>> = Mutex::new(None);

fn emit(app: &tauri::AppHandle, line: impl Into<String>) {
    let _ = app.emit("server-log", format!("[strata] {}", line.into()));
}

fn hidden(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    cmd
}

// 装到哪由官方安装脚本决定，这里只认几个常见位置
fn candidates() -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    let bases: [(Option<std::ffi::OsString>, &[&str]); 4] = [
        (
            std::env::var_os("LOCALAPPDATA"),
            &["Programs", "Strata", "strata.exe"],
        ),
        (std::env::var_os("LOCALAPPDATA"), &["Strata", "strata.exe"]),
        (
            std::env::var_os("USERPROFILE"),
            &[".strata", "bin", "strata.exe"],
        ),
        (std::env::var_os("USERPROFILE"), &[".local", "bin", "strata"]),
    ];
    for (base, rest) in bases {
        if let Some(base) = base {
            let mut p = PathBuf::from(base);
            for part in rest {
                p.push(part);
            }
            found.push(p);
        }
    }
    found.push("/usr/local/bin/strata".into());
    found.push("/opt/homebrew/bin/strata".into());
    found
}

fn parse_version(text: &str) -> Option<String> {
    text.split_whitespace()
        .map(|t| t.trim_matches(|c: char| !c.is_ascii_digit() && c != '.'))
        .find(|t| t.starts_with(|c: char| c.is_ascii_digit()) && t.contains('.'))
        .map(str::to_string)
}

fn version_of(exe: &std::path::Path) -> Option<String> {
    let out = hidden(&mut Command::new(exe))
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    parse_version(&text)
}

// 已安装：先看是不是在 PATH 里，再看常见安装位置
fn installed() -> (bool, Option<String>, Option<String>) {
    if let Ok(out) = hidden(&mut Command::new("strata"))
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .output()
    {
        if out.status.success() {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            return (true, parse_version(&text), Some("strata".into()));
        }
    }
    for path in candidates() {
        if path.is_file() {
            return (
                true,
                version_of(&path),
                Some(path.display().to_string()),
            );
        }
    }
    (false, None, None)
}

fn latest(refresh: bool) -> Option<String> {
    if !refresh {
        if let Some((at, v)) = &*LATEST.lock().unwrap() {
            if at.elapsed() < Duration::from_secs(600) {
                return v.clone();
            }
        }
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent(UA)
        .build()
        .ok()?;
    let tag = client
        .get(format!("https://api.github.com/repos/{REPO}/releases/latest"))
        .header("Accept", "application/vnd.github+json")
        .send()
        .ok()
        .and_then(|r| r.error_for_status().ok())
        .and_then(|r| r.json::<Value>().ok())
        .and_then(|v| v["tag_name"].as_str().map(str::to_string))
        .map(|t| t.trim_start_matches(['v', 'V']).to_string());
    *LATEST.lock().unwrap() = Some((Instant::now(), tag.clone()));
    tag
}

fn status(refresh: bool) -> Value {
    let (ok, version, path) = installed();
    json!({"installed":ok,"version":version,"path":path,"latest":latest(refresh)})
}

fn pipe(reader: impl Read + Send + 'static, app: tauri::AppHandle) {
    std::thread::spawn(move || {
        for line in BufReader::new(reader).lines().map_while(Result::ok) {
            let line = line.trim_end().to_string();
            if !line.is_empty() {
                emit(&app, line);
            }
        }
    });
}

fn install(app: &tauri::AppHandle) -> Reply {
    let dir = std::env::temp_dir().join("mymoxing-accel");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = dir.join("strata-install.ps1");
    emit(app, "正在下载 Strata 官方安装脚本…");
    let bytes = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(120))
        .user_agent(UA)
        .build()
        .map_err(|e| e.to_string())?
        .get(INSTALL_PS1)
        .send()
        .map_err(|e| format!("下载安装脚本失败：{e}"))?
        .error_for_status()
        .map_err(|e| format!("下载安装脚本失败：{e}"))?
        .bytes()
        .map_err(|e| format!("下载安装脚本失败：{e}"))?;
    std::fs::write(&file, &bytes).map_err(|e| e.to_string())?;
    emit(app, "正在运行安装脚本，完成后会在下面显示版本…");
    let mut child = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&file)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("启动安装脚本失败：{e}"))?;
    if let Some(out) = child.stdout.take() {
        pipe(out, app.clone());
    }
    if let Some(err) = child.stderr.take() {
        pipe(err, app.clone());
    }
    // 等它跑完（最多 10 分钟）；中途卡住就杀掉，别让界面一直转
    let deadline = Instant::now() + Duration::from_secs(600);
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                emit(app, if st.success() { "安装脚本已结束。" } else { "安装脚本返回了错误，看看上面的输出。" });
                break;
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(300));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                emit(app, "安装脚本超时，已中止。");
                break;
            }
        }
    }
    Ok(json!(status(true)))
}

pub fn handle(cmd: &str, _a: &Value, _ctx: &Ctx, app: &tauri::AppHandle) -> Option<Reply> {
    match cmd {
        "accel_info" => Some(Ok(status(false))),
        "accel_check" => Some(Ok(status(true))),
        "accel_install" => Some(install(app)),
        _ => None,
    }
}
