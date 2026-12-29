// 加速引擎（Strata / Magnitude）：检测、检查更新、安装、下载专用模型、启动与停止
// 上游来源以实际仓库与官方文档为准：
//   Strata    https://github.com/Niko1221/Strata（CLI：strata launch / serve / --status / --stop）
//   Magnitude https://github.com/magnitudedev/magnitude（CLI：magnitude serve，服务在 127.0.0.1:10100）
use crate::{Ctx, Reply};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, LazyLock, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use tauri::{AppHandle, Emitter};

const STRATA_REPO: &str = "Niko1221/Strata";
const STRATA_PORT: u16 = 8080;
const MAG_ORIGIN: &str = "https://magnitude.dev";
const MAG_PORT: u16 = 10100;
const UA: &str = "mymoxing/1.0";

static STRATA_LATEST: LazyLock<Mutex<Option<(Instant, Option<String>)>>> =
    LazyLock::new(|| Mutex::new(None));
static MAG_LATEST: LazyLock<Mutex<Option<(Instant, Option<String>)>>> =
    LazyLock::new(|| Mutex::new(None));
static CATALOG: LazyLock<Mutex<Option<(Instant, Value)>>> = LazyLock::new(|| Mutex::new(None));
static JOBS: LazyLock<Mutex<HashMap<String, Arc<AtomicBool>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

// ------------------------------------------------------------------ 通用

fn emit(app: &AppHandle, tag: &str, line: impl AsRef<str>) {
    let _ = app.emit("server-log", format!("[{}] {}", tag, line.as_ref()));
}

fn http(secs: u64) -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(secs))
        .user_agent(UA)
        .build()
        .map_err(|e| e.to_string())
}

fn get_json(client: &reqwest::blocking::Client, url: &str) -> Result<Value, String> {
    client
        .get(url)
        .header("Accept", "application/json")
        .send()
        .and_then(|r| r.error_for_status())
        .and_then(|r| r.json())
        .map_err(|e| e.without_url().to_string())
}

fn github(client: &reqwest::blocking::Client, path: &str) -> Result<Value, String> {
    get_json(client, &format!("https://api.github.com{path}"))
}

// GitHub 直连可能不通：设置了代理前缀就走它，默认仍直连官方地址
fn proxied(ctx: &Ctx, url: &str) -> String {
    let prefix = ctx
        .settings()
        .ok()
        .and_then(|s| s["github_mirror"].as_str().map(|s| s.trim_end_matches('/').to_string()))
        .unwrap_or_default();
    if prefix.is_empty() {
        url.to_string()
    } else {
        format!("{prefix}/{url}")
    }
}

fn hidden(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    cmd
}

fn home() -> Option<PathBuf> {
    env::var_os("USERPROFILE")
        .or_else(|| env::var_os("HOME"))
        .map(PathBuf::from)
}

fn which(name: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

fn parse_version(text: &str) -> Option<String> {
    text.split_whitespace()
        .map(|t| t.trim_matches(|c: char| !c.is_ascii_digit() && c != '.'))
        .find(|t| t.starts_with(|c: char| c.is_ascii_digit()) && t.contains('.'))
        .map(str::to_string)
}

fn last_json(text: &str) -> Option<Value> {
    text.lines()
        .rev()
        .map(str::trim)
        .find(|l| l.starts_with('{'))
        .and_then(|l| serde_json::from_str(l).ok())
}

fn tail(text: &str, max: usize) -> String {
    let text = text.trim();
    let skip = text.len().saturating_sub(max);
    let mut cut = skip;
    while !text.is_char_boundary(cut) {
        cut += 1;
    }
    text[cut..].to_string()
}

fn sha256_of(path: &Path) -> Result<String, String> {
    let mut file = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut digest = Sha256::new();
    std::io::copy(&mut file, &mut digest).map_err(|e| e.to_string())?;
    Ok(format!("{:x}", digest.finalize()))
}

fn download_file(
    client: &reqwest::blocking::Client,
    url: &str,
    path: &Path,
) -> Result<u64, String> {
    let mut response = client
        .get(url)
        .send()
        .map_err(|e| e.without_url().to_string())?
        .error_for_status()
        .map_err(|e| e.without_url().to_string())?;
    let mut file = fs::File::create(path).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 262144];
    let mut done = 0u64;
    loop {
        let n = response.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        done += n as u64;
    }
    file.flush().map_err(|e| e.to_string())?;
    Ok(done)
}

fn port_open(port: u16) -> bool {
    let Ok(addr) = format!("127.0.0.1:{port}").parse::<SocketAddr>() else {
        return false;
    };
    TcpStream::connect_timeout(&addr, Duration::from_millis(400)).is_ok()
}

fn free_port(start: u16) -> u16 {
    (start..=start.saturating_add(50))
        .find(|p| TcpListener::bind(("127.0.0.1", *p)).is_ok())
        .unwrap_or(start)
}

fn wait_http(url: &str, secs: u64) -> bool {
    let Ok(client) = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
    else {
        return false;
    };
    let until = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Ok(r) = client.get(url).send() {
            if r.status().is_success() || r.status() == reqwest::StatusCode::UNAUTHORIZED {
                return true;
            }
        }
        if Instant::now() >= until {
            return false;
        }
        thread::sleep(Duration::from_millis(700));
    }
}

fn pipe(reader: impl Read + Send + 'static, app: AppHandle, tag: &'static str, sink: Arc<Mutex<String>>) {
    thread::spawn(move || {
        for line in BufReader::new(reader).lines().map_while(Result::ok) {
            let line = line.trim_end().to_string();
            if line.is_empty() {
                continue;
            }
            emit(&app, tag, &line);
            if let Ok(mut buf) = sink.lock() {
                buf.push_str(&line);
                buf.push('\n');
                if buf.len() > 65536 {
                    let mut cut = buf.len() - 32768;
                    while !buf.is_char_boundary(cut) {
                        cut += 1;
                    }
                    buf.drain(..cut);
                }
            }
        }
    });
}

// 跑一个子进程，边跑边把输出发到运行日志，返回（退出状态，全部输出）
fn run_capture(
    cmd: &mut Command,
    app: &AppHandle,
    tag: &'static str,
    limit: Duration,
) -> Result<(std::process::ExitStatus, String), String> {
    let sink = Arc::new(Mutex::new(String::new()));
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let Some(out) = child.stdout.take() {
        pipe(out, app.clone(), tag, sink.clone());
    }
    if let Some(err) = child.stderr.take() {
        pipe(err, app.clone(), tag, sink.clone());
    }
    let until = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() < until => thread::sleep(Duration::from_millis(400)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                let text = sink.lock().map(|b| b.clone()).unwrap_or_default();
                return Err(format!("等待超时，已中止。最后的输出：{}", tail(&text, 400)));
            }
        }
    };
    thread::sleep(Duration::from_millis(250));
    let text = sink.lock().map(|b| b.clone()).unwrap_or_default();
    Ok((status, text))
}

// ------------------------------------------------------------------ Strata

// 已安装的 Strata：优先用桌面/终端版自带的控制组件（python + strata.py），
// 没有就用 PATH 里的 strata 命令
struct Strata {
    program: PathBuf,
    prefix: Vec<String>,
    path: String,
}

impl Strata {
    fn command(&self, args: &[String]) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.args(&self.prefix).args(args);
        hidden(&mut cmd);
        cmd
    }
    fn output(&self, args: &[String]) -> Option<std::process::Output> {
        self.command(args)
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .stdout(Stdio::piped())
            .output()
            .ok()
    }
    fn json(&self, args: &[String]) -> Option<Value> {
        let out = self.output(args)?;
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        last_json(&text)
    }
    fn version(&self) -> Option<String> {
        let out = self.output(&["--version".to_string()])?;
        if !out.status.success() {
            return None;
        }
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        parse_version(&text)
    }
}

fn strata() -> Option<Strata> {
    if let Some(base) = env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        let control = base.join("Strata").join("components").join("control");
        let mut dirs: Vec<PathBuf> = Vec::new();
        if let Ok(text) = fs::read_to_string(control.join("active.json")) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                if let Some(folder) = v["folder"].as_str() {
                    dirs.push(control.join(folder));
                }
            }
        }
        if let Ok(read) = fs::read_dir(&control) {
            let mut rest: Vec<PathBuf> = read
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            rest.sort();
            rest.reverse();
            dirs.extend(rest);
        }
        for dir in dirs {
            let script = dir.join("strata.py");
            let python = if cfg!(windows) {
                dir.join("python").join("python.exe")
            } else {
                dir.join("python").join("bin").join("python3")
            };
            if script.is_file() && python.is_file() {
                return Some(Strata {
                    path: script.display().to_string(),
                    program: python,
                    prefix: vec![script.display().to_string()],
                });
            }
        }
    }
    ["strata.cmd", "strata.exe", "strata"]
        .iter()
        .find_map(|name| which(name))
        .map(|p| Strata {
            path: p.display().to_string(),
            program: p,
            prefix: Vec::new(),
        })
}

fn strata_latest(refresh: bool) -> Option<String> {
    if !refresh {
        if let Some((at, v)) = &*STRATA_LATEST.lock().unwrap() {
            if at.elapsed() < Duration::from_secs(900) {
                return v.clone();
            }
        }
    }
    let client = http(20).ok()?;
    let tag = github(&client, &format!("/repos/{STRATA_REPO}/releases/latest"))
        .ok()
        .and_then(|v| v["tag_name"].as_str().map(str::to_string))
        .map(|t| t.trim_start_matches(['v', 'V']).to_string());
    *STRATA_LATEST.lock().unwrap() = Some((Instant::now(), tag.clone()));
    tag
}

// `strata launch --status --output json` 是官方给机器读的口径：{"ok":true,"running":[...]}
fn strata_running(cli: &Strata) -> Value {
    let Some(v) = cli.json(&[
        "launch".to_string(),
        "--status".to_string(),
        "--output".to_string(),
        "json".to_string(),
    ]) else {
        return json!({"running": false});
    };
    let rows = v["running"].as_array().cloned().unwrap_or_default();
    let first = rows.first().cloned().unwrap_or(Value::Null);
    json!({
        "running": !rows.is_empty(),
        "count": rows.len(),
        "port": first["port"],
        "url": first["url"],
        "model": first["model"],
        "state": first["state"],
        "name": first["name"],
        "context": first["context"],
    })
}

fn strata_info(refresh: bool) -> Value {
    let cli = strata();
    let version = cli.as_ref().and_then(|c| c.version());
    let running = cli
        .as_ref()
        .map(strata_running)
        .unwrap_or_else(|| json!({"running": false}));
    json!({
        "installed": cli.is_some(),
        "version": version,
        "latest": strata_latest(refresh),
        "path": cli.as_ref().map(|c| c.path.clone()),
        "port": STRATA_PORT,
        "repo": STRATA_REPO,
        "running": running,
    })
}

// 官方安装脚本先下载到本地、核对发行版的 SHA-256，再执行（不 irm | iex 直通）
fn install_strata(ctx: &Ctx, app: &AppHandle) -> Reply {
    let client = http(30)?;
    let release = github(&client, &format!("/repos/{STRATA_REPO}/releases/latest"))?;
    let asset = release["assets"]
        .as_array()
        .and_then(|list| list.iter().find(|a| a["name"] == "install.ps1"))
        .cloned()
        .ok_or("最新发行版里没有 install.ps1")?;
    let url = proxied(
        ctx,
        asset["browser_download_url"]
            .as_str()
            .ok_or("安装脚本缺少下载地址")?,
    );
    let dir = env::temp_dir().join("mymoxing-accel");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = dir.join("strata-install.ps1");
    emit(app, "strata", "正在下载 Strata 官方安装脚本…");
    let size = download_file(&http(300)?, &url, &file)?;
    if let Some(expected) = asset["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")) {
        if sha256_of(&file)? != expected {
            let _ = fs::remove_file(&file);
            return Err("安装脚本 SHA-256 校验失败，已停止".into());
        }
    }
    emit(
        app,
        "strata",
        format!("已下载 {size} 字节并校验，正在运行安装脚本（可能需要几分钟）…"),
    );
    let mut cmd = Command::new("powershell.exe");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
    ])
    .arg(&file);
    let (status, text) = run_capture(&mut cmd, app, "strata", Duration::from_secs(1800))?;
    if !status.success() {
        return Err(format!("安装脚本返回错误：{}", tail(&text, 500)));
    }
    emit(app, "strata", "安装脚本已结束。");
    Ok(strata_info(true))
}

fn strata_run(ctx: &Ctx, app: &AppHandle, a: &Value) -> Reply {
    let cli = strata().ok_or("尚未安装 Strata，请先点「安装」")?;
    let mut args: Vec<String> = vec!["launch".into()];
    if let Some(path) = a["path"].as_str().filter(|s| !s.is_empty()) {
        args.extend(["--model-path".into(), path.into()]);
    } else {
        let model = a["model"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("缺少要运行的模型")?;
        let family = a["family"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("缺少模型家族")?;
        args.extend(["--model".into(), model.into(), "--family".into(), family.into()]);
    }
    if let Some(dir) = a["data_dir"].as_str().filter(|s| !s.is_empty()) {
        args.extend(["--data-dir".into(), dir.into()]);
    }
    if let Some(n) = a["ctx"].as_u64().filter(|n| *n > 0) {
        args.extend(["--context".into(), n.to_string()]);
    }
    // 同一个端口只能有一个实例：--restart 会先停掉正在服务的那个再按这些选择启动
    let port = free_port(a["port"].as_u64().unwrap_or(STRATA_PORT as u64) as u16);
    args.extend(["--port".into(), port.to_string()]);
    let lan = ctx
        .settings()
        .ok()
        .is_some_and(|s| s["lan_access"] == true);
    args.extend(["--access".into(), if lan { "lan".into() } else { "local".into() }]);
    args.extend([
        "--tune".into(),
        if a["tune"] == true { "quick".into() } else { "skip".into() },
    ]);
    args.extend(["--no-tui".into(), "--yes".into(), "--restart".into(), "--output".into(), "json".into()]);
    emit(app, "strata", format!("strata {}", shell_words::join(&args)));
    let mut cmd = cli.command(&args);
    let (status, text) = run_capture(&mut cmd, app, "strata", Duration::from_secs(3600))?;
    if let Some(v) = last_json(&text) {
        if v["ok"] != true {
            let message = v["error"]["message"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Strata 拒绝了这次启动");
            return Err(message.to_string());
        }
        if v["serving"] == false {
            return Err(v["message"]
                .as_str()
                .unwrap_or("Strata 没有开始服务")
                .to_string());
        }
        let url = v["urls"]
            .as_array()
            .and_then(|list| list.first())
            .and_then(Value::as_str)
            .or_else(|| v["url"].as_str())
            .map(str::to_string)
            .unwrap_or_else(|| format!("http://127.0.0.1:{port}"));
        if !wait_http(&format!("{url}/v1/models"), 180) {
            return Err(format!("Strata 已返回，但 {url} 没有响应，看运行日志"));
        }
        return Ok(json!({
            "engine": "strata", "ok": true, "port": port, "url": url,
            "base": format!("{url}/v1"), "tuned": v["tuned"], "profile": v["profile"],
        }));
    }
    if !status.success() {
        return Err(format!("Strata 启动失败：{}", tail(&text, 600)));
    }
    if !wait_http(&format!("http://127.0.0.1:{port}/v1/models"), 120) {
        return Err("Strata 已返回，但端口没有响应，看运行日志".into());
    }
    Ok(json!({
        "engine": "strata", "ok": true, "port": port,
        "base": format!("http://127.0.0.1:{port}/v1"),
    }))
}

fn strata_stop(app: &AppHandle) -> Reply {
    if let Some(cli) = strata() {
        let _ = cli.output(&["launch".to_string(), "--stop".to_string()]);
        emit(app, "strata", "已请求停止 Strata 服务。");
    }
    Ok(strata_info(false))
}

// ------------------------------------------------------------------ Strata 专用模型（Hugging Face 实际文件清单）

struct Pack {
    id: &'static str,
    title: &'static str,
    model: &'static str,
    files: &'static [&'static str],
}

struct Repo {
    repo: &'static str,
    family: &'static str,
    side: &'static [&'static str],
    packs: &'static [Pack],
}

const QWEN4_SIDE: &[&str] = &[
    "Qwen4-35B-A3B-PLE-Q4.gguf",
    "Qwen4-35B-A3B-Vision.strata",
    // Strata 认的本地名是 Qwen4-35B-A3B-MTP.strata；仓库里新版换了名字
    "Qwen4-35B-A3B-MTP-ptq-e45bb9529f2e.strata",
];

const MUSE_SIDE: &[&str] = &["mmproj-Muse-Glimmer-1.5-30B-Q8_0.gguf"];

const DSV41_SIDE: &[&str] = &["mmproj-DeepSeek-V4.1-Flash-1214-Q8_0.gguf"];

const DSV41_IQ1_S: &[&str] = &[
    "DeepSeek-V4.1-Flash-1214-GSQ-RCO-IQ1_S-00001-of-00005.gguf",
    "DeepSeek-V4.1-Flash-1214-GSQ-RCO-IQ1_S-00002-of-00005.gguf",
    "DeepSeek-V4.1-Flash-1214-GSQ-RCO-IQ1_S-00003-of-00005.gguf",
    "DeepSeek-V4.1-Flash-1214-GSQ-RCO-IQ1_S-00004-of-00005.gguf",
    "DeepSeek-V4.1-Flash-1214-GSQ-RCO-IQ1_S-00005-of-00005.gguf",
];

const DSV41_IQ1_M: &[&str] = &[
    "DeepSeek-V4.1-Flash-1214-GSQ-RCO-IQ1_M-00001-of-00005.gguf",
    "DeepSeek-V4.1-Flash-1214-GSQ-RCO-IQ1_M-00002-of-00005.gguf",
    "DeepSeek-V4.1-Flash-1214-GSQ-RCO-IQ1_M-00003-of-00005.gguf",
    "DeepSeek-V4.1-Flash-1214-GSQ-RCO-IQ1_M-00004-of-00005.gguf",
    "DeepSeek-V4.1-Flash-1214-GSQ-RCO-IQ1_M-00005-of-00005.gguf",
];

const DSV41_IQ2_XXS: &[&str] = &[
    "DeepSeek-V4.1-Flash-1214-GSQ-RCO-IQ2_XXS-00001-of-00005.gguf",
    "DeepSeek-V4.1-Flash-1214-GSQ-RCO-IQ2_XXS-00002-of-00005.gguf",
    "DeepSeek-V4.1-Flash-1214-GSQ-RCO-IQ2_XXS-00003-of-00005.gguf",
    "DeepSeek-V4.1-Flash-1214-GSQ-RCO-IQ2_XXS-00004-of-00005.gguf",
    "DeepSeek-V4.1-Flash-1214-GSQ-RCO-IQ2_XXS-00005-of-00005.gguf",
];

const STRATA_REPOS: &[Repo] = &[
    Repo {
        repo: "strata-engine/Qwen4-35B-A3B-Strata",
        family: "qwen4-35b-a3b",
        side: QWEN4_SIDE,
        packs: &[
            Pack {
                id: "qwen4-balanced",
                title: "Qwen4-35B-A3B · Balanced（v3）",
                model: "Balanced",
                files: &["Qwen4-35B-A3B-Balanced-v3.strata"],
            },
            Pack {
                id: "qwen4-compact",
                title: "Qwen4-35B-A3B · Compact（v3）",
                model: "Compact",
                files: &["Qwen4-35B-A3B-Compact-v3.strata"],
            },
            Pack {
                id: "qwen4-ultra",
                title: "Qwen4-35B-A3B · Ultra",
                model: "Ultra",
                files: &["Qwen4-35B-A3B-Ultra.strata"],
            },
        ],
    },
    Repo {
        repo: "ISTA-DASLab/Muse-Glimmer-1.5-30B-GSQ-RCO-GGUF",
        family: "glimmer",
        side: MUSE_SIDE,
        packs: &[
            Pack {
                id: "glimmer-iq3_s",
                title: "Muse-Glimmer 1.5 30B · IQ3_S",
                model: "IQ3_S",
                files: &["Muse-Glimmer-1.5-30B-GSQ-RCO-IQ3_S.gguf"],
            },
            Pack {
                id: "glimmer-iq3_xxs",
                title: "Muse-Glimmer 1.5 30B · IQ3_XXS",
                model: "IQ3_XXS",
                files: &["Muse-Glimmer-1.5-30B-GSQ-RCO-IQ3_XXS.gguf"],
            },
            Pack {
                id: "glimmer-iq2_s",
                title: "Muse-Glimmer 1.5 30B · IQ2_S",
                model: "IQ2_S",
                files: &["Muse-Glimmer-1.5-30B-GSQ-RCO-IQ2_S.gguf"],
            },
            Pack {
                id: "glimmer-iq2_xs",
                title: "Muse-Glimmer 1.5 30B · IQ2_XS",
                model: "IQ2_XS",
                files: &["Muse-Glimmer-1.5-30B-GSQ-RCO-IQ2_XS.gguf"],
            },
        ],
    },
    Repo {
        repo: "ISTA-DASLab/DeepSeek-V4.1-Flash-1214-GSQ-RCO-GGUF",
        family: "deepseek41",
        side: DSV41_SIDE,
        packs: &[
            Pack {
                id: "dsv41-iq1_s",
                title: "DeepSeek-V4.1-Flash · IQ1_S",
                model: "IQ1_S",
                files: DSV41_IQ1_S,
            },
            Pack {
                id: "dsv41-iq1_m",
                title: "DeepSeek-V4.1-Flash · IQ1_M",
                model: "IQ1_M",
                files: DSV41_IQ1_M,
            },
            Pack {
                id: "dsv41-iq2_xxs",
                title: "DeepSeek-V4.1-Flash · IQ2_XXS",
                model: "IQ2_XXS",
                files: DSV41_IQ2_XXS,
            },
        ],
    },
];

// Strata 在自己目录里认的是本地规范名。Qwen4 的 v3 包和 MTP 在仓库里换了文件名，
// 下载后要存成它认的名字（见 strata_control/qwen4_family.py 的 REMOTE_NAMES）
fn local_name(remote: &str) -> &str {
    match remote {
        "Qwen4-35B-A3B-Balanced-v3.strata" => "Qwen4-35B-A3B-Balanced.strata",
        "Qwen4-35B-A3B-Compact-v3.strata" => "Qwen4-35B-A3B-Compact.strata",
        "Qwen4-35B-A3B-MTP-ptq-e45bb9529f2e.strata" => "Qwen4-35B-A3B-MTP.strata",
        other => other,
    }
}

fn pack_dir(ctx: &Ctx, repo: &str, id: &str) -> PathBuf {
    ctx.root
        .join("strata-models")
        .join(format!("{}--{id}", repo.replace('/', "--")))
}

fn file_size(value: &Value) -> u64 {
    value["size"]
        .as_u64()
        .or_else(|| value["lfs"]["size"].as_u64())
        .unwrap_or(0)
}

fn catalog(ctx: &Ctx, refresh: bool) -> Reply {
    if !refresh {
        if let Some((at, v)) = &*CATALOG.lock().unwrap() {
            if at.elapsed() < Duration::from_secs(600) {
                return Ok(v.clone());
            }
        }
    }
    let routes = crate::models::routes::Routes::new(ctx)?;
    let mut items = Vec::new();
    for repo in STRATA_REPOS {
        let (response, _) = routes.fetch(
            true,
            &["models", repo.repo],
            &[("blobs", "true")],
            None,
        )?;
        let listing: Value = response
            .json()
            .map_err(|e| e.without_url().to_string())?;
        let siblings = listing["siblings"]
            .as_array()
            .ok_or("模型仓库的文件清单无效")?;
        for pack in repo.packs {
            let mut files = Vec::new();
            let mut bytes = 0u64;
            let mut complete = true;
            for name in pack.files.iter().chain(repo.side.iter()) {
                let found = siblings.iter().find(|f| f["rfilename"] == *name);
                if found.is_none() {
                    complete = false;
                }
                let size = found.map(file_size).unwrap_or(0);
                bytes += size;
                files.push(json!({
                    "name": name,
                    "local": local_name(name),
                    "bytes": size,
                    "sha256": found.and_then(|f| f["lfs"]["sha256"].as_str()),
                }));
            }
            let dir = pack_dir(ctx, repo.repo, pack.id);
            let installed = complete
                && files.iter().all(|f| {
                    let path = dir.join(f["local"].as_str().unwrap_or_default());
                    path.is_file()
                        && path.metadata().map(|m| m.len()).unwrap_or(0)
                            == f["bytes"].as_u64().unwrap_or(0)
                });
            items.push(json!({
                "id": pack.id,
                "repo": repo.repo,
                "family": repo.family,
                "model": pack.model,
                "title": pack.title,
                "bytes": bytes,
                "files": files,
                "incomplete": !complete,
                "installed": installed,
                "dir": dir,
            }));
        }
    }
    let value = json!(items);
    *CATALOG.lock().unwrap() = Some((Instant::now(), value.clone()));
    Ok(value)
}

fn download(ctx: &Ctx, app: &AppHandle, a: &Value) -> Reply {
    let id = a["id"].as_str().filter(|s| !s.is_empty()).ok_or("缺少模型 id")?;
    let items = catalog(ctx, false)?;
    let item = items
        .as_array()
        .and_then(|list| list.iter().find(|i| i["id"] == id))
        .cloned()
        .ok_or("没有这个专用模型")?;
    if item["incomplete"] == true {
        return Err("这个模型的文件清单不完整，稍后再试".into());
    }
    let repo = item["repo"].as_str().ok_or("模型仓库无效")?.to_string();
    let dir = PathBuf::from(item["dir"].as_str().ok_or("模型目录无效")?);
    let files: Vec<Value> = item["files"]
        .as_array()
        .cloned()
        .ok_or("模型文件清单无效")?;
    let job = format!("accel:strata:{id}");
    // 已经按本地名落好的文件不重下；剩下的一起交给模型层的下载器
    let mut pending: Vec<Value> = Vec::new();
    for file in &files {
        let local = local_name(file["name"].as_str().unwrap_or_default());
        let path = dir.join(local);
        let done = path.is_file()
            && path.metadata().map(|m| m.len()).unwrap_or(0) == file["bytes"].as_u64().unwrap_or(0);
        if !done {
            pending.push(file.clone());
        }
    }
    let mut downloaded = Vec::new();
    if !pending.is_empty() {
        let flag = Arc::new(AtomicBool::new(false));
        {
            let mut jobs = JOBS.lock().map_err(|e| e.to_string())?;
            if jobs.contains_key(&job) {
                return Err("这个模型正在下载".into());
            }
            jobs.insert(job.clone(), flag.clone());
        }
        let result = crate::models::fetch_files(
            ctx,
            &repo,
            &pending,
            &dir,
            &job,
            &flag,
            |progress| {
                let _ = app.emit("download-progress", progress);
            },
        );
        JOBS.lock().map_err(|e| e.to_string())?.remove(&job);
        let _ = app.emit("download-progress", json!({"id": job, "status": "reset"}));
        downloaded = result?;
    }
    // 仓库名和 Strata 的本地名不一样时改回后者
    for file in &pending {
        let remote = file["name"].as_str().unwrap_or_default();
        let local = local_name(remote);
        if remote == local {
            continue;
        }
        let from = dir.join(remote);
        let to = dir.join(local);
        if from.is_file() {
            let _ = fs::remove_file(&to);
            fs::rename(&from, &to).map_err(|e| format!("重命名 {remote} 失败：{e}"))?;
        }
    }
    // 清单缓存作废：下次打开时按磁盘上的实际文件重新判断「已下载」
    *CATALOG.lock().map_err(|e| e.to_string())? = None;
    Ok(json!({
        "engine": "strata",
        "dir": dir,
        "files": files.len(),
        "downloaded": downloaded.len(),
        "bytes": item["bytes"],
    }))
}

pub(crate) fn cancel_job(id: &str) -> Reply {
    if let Some(flag) = JOBS.lock().map_err(|e| e.to_string())?.get(id) {
        flag.store(true, Ordering::Relaxed);
    }
    Ok(Value::Null)
}

fn cancel(a: &Value) -> Reply {
    let id = a["id"].as_str().filter(|s| !s.is_empty()).ok_or("缺少下载 id")?;
    cancel_job(id)
}

// ------------------------------------------------------------------ Magnitude

struct Mag {
    child: Child,
    port: u16,
}

static MAG: LazyLock<Mutex<Option<Mag>>> = LazyLock::new(|| Mutex::new(None));

fn mag_exe() -> Option<PathBuf> {
    let home = home()?;
    let root = home.join(".magnitude").join("cli");
    if let Ok(current) = fs::read_to_string(root.join("current")) {
        let version = current.trim();
        let name = if cfg!(windows) { "magnitude.exe" } else { "magnitude" };
        let exe = root.join(version).join(name);
        if !version.is_empty() && exe.is_file() {
            return Some(exe);
        }
    }
    if let Some(base) = env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        let exe = base
            .join("Programs")
            .join("Magnitude CLI")
            .join(if cfg!(windows) { "magnitude.exe" } else { "magnitude" });
        if exe.is_file() {
            return Some(exe);
        }
    }
    which("magnitude.exe").or_else(|| which("magnitude"))
}

fn mag_cli(exe: &Path, args: &[String]) -> Result<(bool, String), String> {
    let mut cmd = Command::new(exe);
    cmd.args(args);
    hidden(&mut cmd);
    let out = cmd
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .output()
        .map_err(|e| e.to_string())?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok((out.status.success(), text))
}

fn mag_version(exe: &Path) -> Option<String> {
    let (ok, text) = mag_cli(exe, &["--version".to_string()]).ok()?;
    if !ok {
        return None;
    }
    parse_version(&text)
}

fn mag_manifest(package: &str) -> Result<Value, String> {
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };
    let os = match env::consts::OS {
        "macos" => "macos",
        "linux" => "linux",
        _ => "windows",
    };
    get_json(
        &http(25)?,
        &format!("{MAG_ORIGIN}/api/installer?os={os}&arch={arch}&package={package}&offer=1"),
    )
}

fn mag_latest(refresh: bool) -> Option<String> {
    if !refresh {
        if let Some((at, v)) = &*MAG_LATEST.lock().unwrap() {
            if at.elapsed() < Duration::from_secs(900) {
                return v.clone();
            }
        }
    }
    let version = mag_manifest("cli-only")
        .ok()
        .and_then(|v| v["release"]["version"].as_str().map(str::to_string));
    *MAG_LATEST.lock().unwrap() = Some((Instant::now(), version.clone()));
    version
}

fn mag_running() -> Value {
    let mut guard = MAG.lock().unwrap();
    if let Some(running) = guard.as_mut() {
        if let Ok(Some(_)) = running.child.try_wait() {
            *guard = None;
            return json!({"running": false});
        }
        let port = running.port;
        return json!({
            "running": true,
            "ready": port_open(port),
            "port": port,
            "base": format!("http://127.0.0.1:{port}/inference/v1"),
        });
    }
    json!({"running": false})
}

fn mag_info(refresh: bool) -> Value {
    let exe = mag_exe();
    let version = exe.as_ref().and_then(|p| mag_version(p));
    json!({
        "installed": exe.is_some(),
        "version": version,
        "latest": mag_latest(refresh),
        "path": exe.map(|p| p.display().to_string()),
        "port": MAG_PORT,
        "base": format!("http://127.0.0.1:{MAG_PORT}/inference/v1"),
        "origin": MAG_ORIGIN,
        "running": mag_running(),
    })
}

// 官方清单接口给的是 GitHub 直链和 SHA-256；下载到本地、校验后解包到 ~/.magnitude/cli/<版本>
fn install_mag(ctx: &Ctx, app: &AppHandle) -> Reply {
    let offer = mag_manifest("cli-only")?;
    let version = offer["release"]["version"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() < 96)
        .ok_or("清单里的版本号无效")?
        .to_string();
    let download_url = offer["download"]
        .as_str()
        .filter(|u| u.starts_with("https://github.com/magnitudedev/magnitude/releases/download/"))
        .ok_or("清单里的下载地址不是官方发行包")?;
    let expected = offer["release"]["sha256"]
        .as_str()
        .ok_or("清单里没有 SHA-256")?
        .to_string();
    let bytes = offer["release"]["bytes"].as_u64().unwrap_or(0);
    let root = home()
        .ok_or("找不到用户目录")?
        .join(".magnitude")
        .join("cli");
    fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let target = root.join(&version);
    let exe_name = if cfg!(windows) { "magnitude.exe" } else { "magnitude" };
    if target.join(exe_name).is_file() {
        emit(app, "magnitude", format!("Magnitude {version} 已经装好了。"));
        let _ = fs::write(root.join("current"), &version);
        return Ok(mag_info(true));
    }
    emit(app, "magnitude", format!("正在下载 Magnitude {version}…"));
    let dir = env::temp_dir().join("mymoxing-accel");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let archive = dir.join(format!("magnitude-{version}.tar.gz"));
    download_file(&http(900)?, &proxied(ctx, download_url), &archive)?;
    let size = archive.metadata().map(|m| m.len()).unwrap_or(0);
    if bytes > 0 && size != bytes {
        let _ = fs::remove_file(&archive);
        return Err("Magnitude 安装包大小不对，已停止".into());
    }
    if sha256_of(&archive)? != expected {
        let _ = fs::remove_file(&archive);
        return Err("Magnitude 安装包 SHA-256 校验失败，已停止".into());
    }
    let staging = root.join(format!(".staging-{version}"));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
    let file = fs::File::open(&archive).map_err(|e| e.to_string())?;
    tar::Archive::new(flate2::read::GzDecoder::new(file))
        .unpack(&staging)
        .map_err(|e| format!("解包安装包失败：{e}"))?;
    if !staging.join(exe_name).is_file() {
        let _ = fs::remove_dir_all(&staging);
        return Err("安装包里没有 magnitude 命令".into());
    }
    let _ = fs::remove_dir_all(&target);
    fs::rename(&staging, &target).map_err(|e| format!("把安装包放到 {target:?} 失败：{e}"))?;
    fs::write(root.join("current"), &version).map_err(|e| e.to_string())?;
    let _ = fs::remove_file(&archive);
    emit(app, "magnitude", format!("Magnitude {version} 安装完成。"));
    Ok(mag_info(true))
}

fn mag_stop() {
    if let Some(mut running) = MAG.lock().unwrap().take() {
        let _ = running.child.kill();
        let _ = running.child.wait();
    }
}

fn model_id_for(list: &Value, file: &Path) -> Option<String> {
    let name = file.file_name()?.to_str()?;
    for model in list["models"].as_array()? {
        let Some(id) = model["modelId"].as_str() else {
            continue;
        };
        if serde_json::to_string(model)
            .map(|text| text.contains(name))
            .unwrap_or(false)
        {
            return Some(id.to_string());
        }
    }
    None
}

fn mag_run(ctx: &Ctx, app: &AppHandle, a: &Value) -> Reply {
    let exe = mag_exe().ok_or("尚未安装 Magnitude，请先点「安装」")?;
    mag_stop();
    let port = a["port"].as_u64().map(|p| p as u16).unwrap_or(MAG_PORT);
    let mut cmd = Command::new(&exe);
    cmd.arg("serve")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if port != MAG_PORT {
        cmd.env("MAGNITUDE_PORT", port.to_string());
    }
    if let Some(dir) = home() {
        cmd.current_dir(dir);
    } else {
        cmd.current_dir(&ctx.root);
    }
    hidden(&mut cmd);
    let sink = Arc::new(Mutex::new(String::new()));
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动 Magnitude 失败：{e}"))?;
    if let Some(out) = child.stdout.take() {
        pipe(out, app.clone(), "magnitude", sink.clone());
    }
    if let Some(err) = child.stderr.take() {
        pipe(err, app.clone(), "magnitude", sink.clone());
    }
    let until = Instant::now() + Duration::from_secs(180);
    loop {
        if port_open(port) {
            break;
        }
        if let Ok(Some(_)) = child.try_wait() {
            let text = sink.lock().map(|b| b.clone()).unwrap_or_default();
            return Err(format!("Magnitude 启动后立刻退出了：{}", tail(&text, 500)));
        }
        if Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            let text = sink.lock().map(|b| b.clone()).unwrap_or_default();
            return Err(format!(
                "Magnitude 启动超时，{port} 端口没有起来：{}",
                tail(&text, 500)
            ));
        }
        thread::sleep(Duration::from_millis(600));
    }
    emit(app, "magnitude", format!("服务已在 127.0.0.1:{port} 启动。"));
    let mut loaded = Value::Null;
    if let Some(path) = a["path"].as_str().filter(|s| !s.is_empty()) {
        let file = PathBuf::from(path);
        let dir = file
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| file.clone());
        emit(
            app,
            "magnitude",
            format!("把模型所在的文件夹交给 Magnitude：{}", dir.display()),
        );
        let _ = mag_cli(
            &exe,
            &[
                "models".to_string(),
                "folders".to_string(),
                "add".to_string(),
                dir.display().to_string(),
            ],
        );
        let until = Instant::now() + Duration::from_secs(240);
        let mut found = None;
        while Instant::now() < until {
            if let Ok((true, text)) = mag_cli(
                &exe,
                &[
                    "models".to_string(),
                    "list".to_string(),
                    "--json".to_string(),
                ],
            ) {
                if let Ok(list) = serde_json::from_str::<Value>(text.trim()) {
                    if let Some(id) = model_id_for(&list, &file) {
                        found = Some(id);
                        break;
                    }
                    if list["preparation"]["discovery"]["complete"] == true
                        && list["preparation"]["assessment"]["complete"] == true
                    {
                        break;
                    }
                }
            }
            thread::sleep(Duration::from_secs(2));
        }
        match found {
            Some(id) => {
                emit(app, "magnitude", format!("正在加载模型 {id}…"));
                match mag_cli(
                    &exe,
                    &[
                        "models".to_string(),
                        "load".to_string(),
                        id.clone(),
                        "--json".to_string(),
                    ],
                ) {
                    Ok((true, _)) => loaded = json!(id),
                    Ok((false, text)) => {
                        emit(app, "magnitude", format!("加载模型失败：{}", tail(&text, 400)))
                    }
                    Err(e) => emit(app, "magnitude", e),
                }
            }
            None => emit(
                app,
                "magnitude",
                "Magnitude 还在评估这个模型（大模型第一次要等几分钟），评估完会自动出现在模型列表里。",
            ),
        }
    }
    *MAG.lock().unwrap() = Some(Mag { child, port });
    Ok(json!({
        "engine": "magnitude", "ok": true, "port": port,
        "base": format!("http://127.0.0.1:{port}/inference/v1"),
        "model": loaded,
    }))
}

// ------------------------------------------------------------------ 命令入口

fn status(refresh: bool) -> Value {
    json!({"strata": strata_info(refresh), "magnitude": mag_info(refresh)})
}

fn install(ctx: &Ctx, app: &AppHandle, a: &Value) -> Reply {
    match a["engine"].as_str().unwrap_or("strata") {
        "magnitude" => install_mag(ctx, app),
        _ => install_strata(ctx, app),
    }
}

fn run(ctx: &Ctx, app: &AppHandle, a: &Value) -> Reply {
    match a["engine"].as_str().unwrap_or("strata") {
        "magnitude" => mag_run(ctx, app, a),
        _ => strata_run(ctx, app, a),
    }
}

fn stop(app: &AppHandle, a: &Value) -> Reply {
    match a["engine"].as_str().unwrap_or("strata") {
        "magnitude" => {
            mag_stop();
            Ok(json!({"magnitude": mag_info(false)}))
        }
        _ => strata_stop(app),
    }
}

pub fn handle(cmd: &str, a: &Value, ctx: &Ctx, app: &AppHandle) -> Option<Reply> {
    Some(match cmd {
        "accel_info" => Ok(status(false)),
        "accel_check" => Ok(status(true)),
        "accel_install" => install(ctx, app, a),
        "accel_models" => catalog(ctx, a["refresh"] == true),
        "accel_download" => download(ctx, app, a),
        "accel_cancel" => cancel(a),
        "accel_run" => run(ctx, app, a),
        "accel_stop" => stop(app, a),
        "accel_status" => Ok(json!({
            "strata": strata()
                .map(|c| strata_running(&c))
                .unwrap_or_else(|| json!({"running": false})),
            "magnitude": mag_running(),
        })),
        _ => return None,
    })
}
