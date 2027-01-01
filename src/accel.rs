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
// 和官方运行页显示的地址一致：Strata 服务默认起在 18000（官方用它避开 8080 上常见的冲突）
const STRATA_PORT: u16 = 18000;
const MAG_ORIGIN: &str = "https://magnitude.dev";
const MAG_PORT: u16 = 10100;
const UA: &str = "mymoxing/1.0";

static STRATA_LATEST: LazyLock<Mutex<Option<(Instant, Option<String>)>>> =
    LazyLock::new(|| Mutex::new(None));
static MAG_LATEST: LazyLock<Mutex<Option<(Instant, Option<String>)>>> =
    LazyLock::new(|| Mutex::new(None));
// 清单缓存带上数据目录：设置里换了模型目录，缓存立刻作废
static CATALOG: LazyLock<Mutex<Option<(Instant, PathBuf, Value)>>> =
    LazyLock::new(|| Mutex::new(None));
static JOBS: LazyLock<Mutex<HashMap<String, Arc<AtomicBool>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
// 家族 + 型号 => Strata 的数据目录里对应的文件夹（每组只问一次 CLI）
static FOLDERS: LazyLock<Mutex<HashMap<String, PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
// `strata models explain` 只有较新的 CLI 有：问一次，不支持就不再问
static EXPLAIN: LazyLock<Mutex<Option<bool>>> = LazyLock::new(|| Mutex::new(None));
// strata launch 会一直挂在前台跟着模型服务，句柄留着，停止时一起收拾
static STRATA_CHILD: LazyLock<Mutex<Option<Child>>> = LazyLock::new(|| Mutex::new(None));
// `strata launch --status` 每次都要起一个 CLI 进程：界面轮询和对话页查询共用一份缓存
static STRATA_NOW: LazyLock<Mutex<Option<(Instant, Value)>>> = LazyLock::new(|| Mutex::new(None));
// 本程序启动时选的端口：CLI 里同时列出几个实例时，状态只看自己这一个
static STRATA_PORT_HINT: LazyLock<Mutex<Option<u16>>> = LazyLock::new(|| Mutex::new(None));
// 这次启动有没有让 Strata 带看图（--vision on/off）：对话页据此决定能不能发图片
static STRATA_VISION: LazyLock<Mutex<Option<bool>>> = LazyLock::new(|| Mutex::new(None));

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
    crate::hidden(cmd)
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
// 界面上的提示只显示一行：把多行输出压成一行，失败原因一眼能看完
fn tail_line(text: &str, max: usize) -> String {
    let joined = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" / ");
    tail(&joined, max)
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
    app: Option<&AppHandle>,
) -> Result<u64, String> {
    let mut response = client
        .get(url)
        .send()
        .map_err(|e| e.without_url().to_string())?
        .error_for_status()
        .map_err(|e| e.without_url().to_string())?;
    let total = response.content_length().unwrap_or(0);
    let mut file = fs::File::create(path).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 262144];
    let mut done = 0u64;
    let mut last_report = Instant::now();
    loop {
        let n = response.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        done += n as u64;
        // 进度上报：最多每 0.5 秒一条，免得刷爆日志
        if let Some(app) = app {
            if last_report.elapsed() >= Duration::from_millis(500) {
                last_report = Instant::now();
                let pct = if total > 0 {
                    format!("（{:.0}%）", done as f64 * 100.0 / total as f64)
                } else {
                    String::new()
                };
                emit(
                    app,
                    "strata",
                    format!("下载中 {} / {}{}", fmt_bytes(done), fmt_bytes(total), pct),
                );
            }
        }
    }
    file.flush().map_err(|e| e.to_string())?;
    Ok(done)
}

fn fmt_bytes(n: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} {}", UNITS[0])
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

// 下载 / 查版本失败时统一给人的提示：先说网络，再给镜像的出路
fn net_err(e: String) -> String {
    format!("网络连接有问题：{e}。检查网络后重试；也可以在 设置 → 高级设置 里填 GitHub 下载前缀（镜像站）再试。")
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

// CLI 报的是服务根地址，OpenAI 兼容接口挂在 /v1 上（Magnitude 是 /inference/v1，不走这里）
fn v1_base(url: &str) -> String {
    let base = url.trim().trim_end_matches('/');
    if base.ends_with("/v1") {
        base.to_string()
    } else {
        format!("{base}/v1")
    }
}

// /v1/models 是引擎自己报的实况：有 id 说明模型挂上了，status.value == loaded 才算真就绪。
// 探测用的地址和界面展示、对话转发是同一个（base 里已经带 /v1）
fn models_probe(base: &str) -> Option<(String, bool)> {
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .user_agent(UA)
        .build()
        .ok()?;
    let value = get_json(&client, &format!("{base}/models")).ok()?;
    let first = value["data"].as_array()?.first()?.clone();
    let id = first["id"].as_str()?.to_string();
    let loaded = first["status"]["value"]
        .as_str()
        .is_some_and(|s| s.eq_ignore_ascii_case("loaded"));
    Some((id, loaded))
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
                return Err(format!("等待超时，已中止。最后的输出：{}", tail_line(&text, 400)));
            }
        }
    };
    thread::sleep(Duration::from_millis(250));
    let text = sink.lock().map(|b| b.clone()).unwrap_or_default();
    Ok((status, text))
}

// ------------------------------------------------------------------ Strata

// 已安装的 Strata：优先用官方安装脚本装好的 Terminal（%LOCALAPPDATA%\Strata\terminal），
// 其次是早期桌面版自带的控制组件（python + strata.py），最后才是 PATH 里的 strata 命令
struct Strata {
    program: PathBuf,
    prefix: Vec<String>,
    path: String,
}

impl Strata {
    fn batch(&self) -> bool {
        self.program
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
    }
    fn command(&self, args: &[String]) -> Command {
        let mut cmd = if self.batch() {
            // .cmd / .bat 不能直接 CreateProcess，交给 cmd.exe 执行（同样不弹窗口）
            let mut c = Command::new("cmd.exe");
            c.args(["/d", "/s", "/c"]).arg(&self.program);
            c
        } else {
            Command::new(&self.program)
        };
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

// 官方 install.ps1 装出来的命令行：%LOCALAPPDATA%\Strata\terminal\<版本>\bin\strata.cmd
fn strata_terminal(base: &Path) -> Option<Strata> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(base.join("terminal"))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs.reverse();
    for dir in dirs {
        let bin = dir.join("bin");
        for name in ["strata.exe", "strata.cmd", "strata"] {
            let program = bin.join(name);
            if program.is_file() {
                return Some(Strata {
                    path: program.display().to_string(),
                    program,
                    prefix: Vec::new(),
                });
            }
        }
    }
    None
}

fn strata_control(base: &Path) -> Option<Strata> {
    let control = base.join("components").join("control");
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
    dirs.into_iter().find_map(|dir| {
        let script = dir.join("strata.py");
        let python = if cfg!(windows) {
            dir.join("python").join("python.exe")
        } else {
            dir.join("python").join("bin").join("python3")
        };
        (script.is_file() && python.is_file()).then(|| Strata {
            path: script.display().to_string(),
            program: python,
            prefix: vec![script.display().to_string()],
        })
    })
}

fn strata() -> Option<Strata> {
    if let Some(base) = env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        let base = base.join("Strata");
        if let Some(cli) = strata_terminal(&base) {
            return Some(cli);
        }
        if let Some(cli) = strata_control(&base) {
            return Some(cli);
        }
    }
    ["strata.exe", "strata.cmd", "strata"]
        .iter()
        .find_map(|name| which(name))
        .map(|p| Strata {
            path: p.display().to_string(),
            program: p,
            prefix: Vec::new(),
        })
}

// 设置里的模型目录：和「模型」页下载的普通模型同一个根
fn models_dir(ctx: &Ctx) -> PathBuf {
    ctx.settings()
        .ok()
        .and_then(|s| s["models_dir"].as_str().filter(|s| !s.is_empty()).map(PathBuf::from))
        .unwrap_or_else(|| ctx.root.join("models"))
}

// Strata 的数据目录跟在设置里的模型目录下面：<模型目录>/strata，它自己再按
// <数据目录>/models/<家族> 放文件（下载和启动都用 --data-dir 明确告诉它，两边始终一致）。
// 这里不读 Strata 桌面版 app-settings.json 里记的 data_dir：那是它自己上次选的文件夹，
// 用户在我们这里把模型目录改到别的盘以后，它会照旧往老地方下，模型目录里就找不到文件。
fn strata_data_dir(ctx: &Ctx) -> PathBuf {
    models_dir(ctx).join("strata")
}

// 上一版跟着 Strata 桌面版记的 data_dir 走，文件落在了那里：只用来找旧文件，不再往那里写
fn strata_recorded_dir() -> Option<PathBuf> {
    let base = env::var_os("LOCALAPPDATA").map(PathBuf::from)?;
    let text = fs::read_to_string(base.join("Strata").join("app-settings.json")).ok()?;
    serde_json::from_str::<Value>(&text)
        .ok()?
        .get("data_dir")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

// `strata models explain <型号> --family <家族> --output json` 是较新 CLI 给机器读的口径，
// 里面直接给出一族模型在本机应该放在哪个文件夹（不同家族的命名规则不一样）
fn strata_folder(cli: Option<&Strata>, data: &Path, family: &str, model: &str) -> PathBuf {
    let key = format!("{}\u{1}{family}\u{1}{model}", data.display());
    if let Some(dir) = FOLDERS.lock().ok().and_then(|m| m.get(&key).cloned()) {
        return dir;
    }
    let unsupported = EXPLAIN.lock().map(|v| *v == Some(false)).unwrap_or(true);
    let mut dir = None;
    if let Some(cli) = cli.filter(|_| !unsupported) {
        if let Some(v) = cli.json(&[
            "models".to_string(),
            "explain".to_string(),
            model.to_string(),
            "--family".to_string(),
            family.to_string(),
            "--data-dir".to_string(),
            data.display().to_string(),
            "--output".to_string(),
            "json".to_string(),
        ]) {
            for candidate in [&v["folder"], &v["tried"][0]["path"]] {
                if let Some(path) = candidate.as_str().filter(|s| !s.is_empty()) {
                    dir = Some(PathBuf::from(path));
                    break;
                }
            }
        }
        if let Ok(mut flag) = EXPLAIN.lock() {
            *flag = Some(dir.is_some());
        }
    }
    // 没装 Strata（或 CLI 没有 explain）时按官方规则兜底：<数据目录>/models/<家族>
    // （glimmer、deepseek41、qwen4-35b-a3b 都是这一条，见 strata_control 里各家族的 FAMILY）
    let dir = dir.unwrap_or_else(|| data.join("models").join(family));
    if let Ok(mut map) = FOLDERS.lock() {
        map.insert(key, dir.clone());
    }
    dir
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

// `strata launch --status --output json` 是官方给机器读的口径：{"ok":true,"running":[...]}。
// 这里把「是否真在跑」统一成 running / ready / base，界面、状态栏和对话页都只看这一份
fn strata_running(cli: &Strata) -> Value {
    if let Ok(cache) = STRATA_NOW.lock() {
        if let Some((at, value)) = cache.as_ref() {
            if at.elapsed() < Duration::from_secs(3) {
                return value.clone();
            }
        }
    }
    let value = read_strata_status(cli);
    if let Ok(mut cache) = STRATA_NOW.lock() {
        *cache = Some((Instant::now(), value.clone()));
    }
    value
}

fn read_strata_status(cli: &Strata) -> Value {
    let Some(v) = cli.json(&[
        "launch".to_string(),
        "--status".to_string(),
        "--output".to_string(),
        "json".to_string(),
    ]) else {
        return json!({"running": false, "ready": false});
    };
    let rows = v["running"].as_array().cloned().unwrap_or_default();
    let hint = STRATA_PORT_HINT.lock().ok().and_then(|p| p.as_ref().copied());
    let first = hint
        .and_then(|port| {
            rows.iter()
                .find(|row| row["port"].as_u64() == Some(port as u64))
                .cloned()
        })
        .or_else(|| rows.first().cloned());
    let Some(first) = first else {
        return json!({"running": false, "ready": false});
    };
    let state = first["state"].as_str().unwrap_or_default().to_string();
    let port = first["port"]
        .as_u64()
        .unwrap_or(STRATA_PORT as u64)
        .min(u16::MAX as u64) as u16;
    let url = first["url"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("http://127.0.0.1:{port}"));
    let base = v1_base(&url);
    // CLI 只报 name（启动档案名），真正的模型 id 在 /v1/models 里；探测同时确认接口真的能用
    let probe = models_probe(&base);
    let ready = match probe.as_ref().map(|(_, loaded)| *loaded) {
        Some(loaded) => loaded,
        None => matches!(state.as_str(), "ready" | "running") && port_open(port),
    };
    // 看图：CLI 自己报的优先（外部启动的实例），否则用这次启动时给的选择；
    // 两者都不知道时按 Strata 的默认（有看图组件就开）
    let vision = first["vision"]
        .as_bool()
        .or_else(|| first["settings"]["vision"].as_bool())
        .or_else(|| STRATA_VISION.lock().ok().and_then(|v| *v))
        .unwrap_or(true);
    json!({
        "running": true,
        "ready": ready,
        "count": rows.len(),
        "port": port,
        "url": url,
        "base": base,
        "state": state,
        "vision": vision,
        "model": probe
            .map(|(id, _)| id)
            .or_else(|| first["name"].as_str().map(str::to_string)),
        "name": first["name"],
        "profile": first["profile"],
        "context": first["context"],
    })
}

// 停止 / 启动以后立刻重读，不要让 3 秒缓存把旧状态留给界面
fn forget_strata_status() {
    if let Ok(mut cache) = STRATA_NOW.lock() {
        *cache = None;
    }
}

fn strata_info(ctx: &Ctx, refresh: bool) -> Value {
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
        "data_dir": strata_data_dir(ctx),
        "port": STRATA_PORT,
        "repo": STRATA_REPO,
        "running": running,
    })
}

// 官方安装脚本先下载到本地、核对发行版的 SHA-256，再执行（不 irm | iex 直通）
fn install_strata(ctx: &Ctx, app: &AppHandle) -> Reply {
    let client = http(30)?;
    let release = github(&client, &format!("/repos/{STRATA_REPO}/releases/latest"))
        .map_err(net_err)?;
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
    let size = download_file(&http(300)?, &url, &file, Some(app)).map_err(net_err)?;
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
    // 安装脚本会用同一个组件目录做 `strata update --check`；有服务在跑时它会直接报
    // 「another update is already running」，所以先停掉正在跑的实例
    if let Some(cli) = strata() {
        let _ = cli.output(&["launch".to_string(), "--stop".to_string()]);
        emit(app, "strata", "已先停掉正在运行的 Strata 实例，避免安装时组件目录被占用。");
        thread::sleep(Duration::from_millis(800));
    }
    let mut cmd = Command::new("powershell.exe");
    cmd.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
    ])
    .arg(&file);
    hidden(&mut cmd);
    let (status, text) = run_capture(&mut cmd, app, "strata", Duration::from_secs(1800))?;
    if !status.success() {
        return Err(format!("安装脚本返回错误：{}", tail_line(&text, 600)));
    }
    // 脚本可能「正常退出」但没有装成（例如 PATH 还没生效）：这里以磁盘上的实际文件为准
    let Some(cli) = strata() else {
        return Err(format!(
            "安装脚本已结束，但没找到装好的 Strata（看运行日志）。最后的输出：{}",
            tail_line(&text, 600)
        ));
    };
    emit(
        app,
        "strata",
        format!("安装脚本已结束，已找到 {}", cli.path),
    );
    *STRATA_LATEST.lock().unwrap() = None;
    // 装好后清单缓存作废：目标文件夹和 CLI 的能力可能都变了（新版本换了目录规则）
    *CATALOG.lock().unwrap() = None;
    *EXPLAIN.lock().unwrap() = None;
    if let Ok(mut map) = FOLDERS.lock() {
        map.clear();
    }
    Ok(strata_info(ctx, true))
}

fn strata_run(ctx: &Ctx, app: &AppHandle, a: &Value) -> Reply {
    let cli = strata().ok_or("尚未安装 Strata，请先点「安装」")?;
    let data = strata_data_dir(ctx);
    let mut args: Vec<String> = vec!["launch".into()];
    let family = a["family"].as_str().filter(|s| !s.is_empty());
    let model = a["model"].as_str().filter(|s| !s.is_empty());
    // 文件还在旧目录（上一版的 strata-models、Strata 桌面版的 data_dir，或用户自己搬进
    // 模型目录的官方目录）里时，先改名归位到 Strata 认的文件夹；跨盘搬不动就把主文件
    // 路径交给 --model-path 原地读，绝不复制几十 GB
    let mut stray = None;
    if let (Some(family), Some(model)) = (family, model) {
        if let Some((repo, pack)) = find_pack(family, model) {
            let target = strata_folder(Some(&cli), &data, family, model);
            stray = adopt_pack(ctx, repo, pack, &target);
            if stray.is_none() && pack_main_file(pack, &target).is_some() {
                emit(app, "strata", format!("模型文件已就位：{}", target.display()));
            }
        }
    }
    if let Some(path) = stray {
        emit(
            app,
            "strata",
            format!("模型不在 Strata 的文件夹里，直接按路径启动：{}", path.display()),
        );
        args.extend(["--model-path".into(), path.display().to_string()]);
    } else if let (Some(family), Some(model)) = (family, model) {
        // 专用模型按家族 + 型号启动：Strata 到自己数据目录的对应文件夹里取文件
        args.extend(["--model".into(), model.into(), "--family".into(), family.into()]);
    } else if let Some(path) = a["path"].as_str().filter(|s| !s.is_empty()) {
        args.extend(["--model-path".into(), path.into()]);
    } else {
        return Err("缺少要运行的模型".into());
    }
    let dir = a["data_dir"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| data.display().to_string());
    args.extend(["--data-dir".into(), dir]);
    // 上下文长度：官方运行页给 8K–512K，直接交给 --context（CLI 收 32k 或 token 数）
    if let Some(n) = a["ctx"].as_u64().filter(|n| *n > 0) {
        args.extend(["--context".into(), n.to_string()]);
    }
    // KV 缓存格式：不传就走引擎为该模型选的默认值
    if let Some(v) = a["kv"].as_str().filter(|s| !s.is_empty()) {
        args.extend(["--kv".into(), v.into()]);
    }
    // 思考模式（官方五档）：关 = 先不想；默认 = 交给引擎；低 / 中 / 高 = 引擎的三档 effort。
    // 「中」用引擎的 high，「高」用 xhigh —— CLI 的 --effort 只有 off/low/high/xhigh 四档
    match a["think"].as_str().unwrap_or_default() {
        "off" => args.extend(["--thinking".into(), "off".into()]),
        "low" => args.extend(["--effort".into(), "low".into()]),
        "mid" => args.extend(["--effort".into(), "high".into()]),
        "high" => args.extend(["--effort".into(), "xhigh".into()]),
        _ => (),
    }
    // 看图：模型文件夹里有看图组件（mmproj / Vision 包）才传；不传就走引擎默认。
    // gpu / cpu 是官方的手动指定档（大显存用显卡跑看图，小显存用 CPU）
    if let Ok(mut flag) = STRATA_VISION.lock() {
        *flag = None;
    }
    if let Some(v) = a["vision"].as_str().filter(|v| matches!(*v, "on" | "off" | "gpu" | "cpu")) {
        args.extend(["--vision".into(), v.into()]);
        if let Ok(mut flag) = STRATA_VISION.lock() {
            *flag = Some(matches!(v, "on" | "gpu" | "cpu"));
        }
    }
    // 同时处理几个请求：不传就走官方的「按显存自动」
    if let Some(n) = a["parallel"].as_u64().filter(|n| *n > 0) {
        args.extend(["--parallel".into(), n.to_string()]);
    }
    // MTP 草稿层：不传走引擎默认（开）
    if let Some(v) = a["mtp"].as_str().filter(|v| matches!(*v, "on" | "off")) {
        args.extend(["--mtp".into(), v.into()]);
    }
    // 多张显卡时用哪几张（逗号分隔的卡号）
    if let Some(g) = a["gpu"].as_str().filter(|s| !s.is_empty()) {
        args.extend(["--gpu".into(), g.into()]);
    }
    // 自定义引擎参数：每行一个 KEY=VALUE，原样交给 --set（键名不对 CLI 会警告但不拒绝）
    if let Some(list) = a["set"].as_array() {
        for s in list.iter().filter_map(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
            args.extend(["--set".into(), s.to_string()]);
        }
    }
    // 同一个端口只能有一个实例：--restart 会先停掉正在服务的那个再按这些选择启动
    let port = free_port(a["port"].as_u64().unwrap_or(STRATA_PORT as u64) as u16);
    if let Ok(mut hint) = STRATA_PORT_HINT.lock() {
        *hint = Some(port);
    }
    args.extend(["--port".into(), port.to_string()]);
    let lan = ctx
        .settings()
        .ok()
        .is_some_and(|s| s["lan_access"] == true);
    args.extend(["--access".into(), if lan { "lan".into() } else { "local".into() }]);
    // 调优：官方三档 跳过 / 快速（约 20 分钟）/ 彻底（最多 2 小时）；兼容旧的布尔值（true = quick）
    let tune = a["tune"]
        .as_str()
        .filter(|s| matches!(*s, "skip" | "quick" | "thorough"))
        .map(str::to_string)
        .unwrap_or_else(|| if a["tune"] == true { "quick".to_string() } else { "skip".to_string() });
    args.extend(["--tune".into(), tune]);
    args.extend(["--no-tui".into(), "--yes".into(), "--restart".into(), "--output".into(), "json".into()]);
    emit(app, "strata", format!("strata {}", shell_words::join(&args)));
    forget_strata_status();
    let mut cmd = cli.command(&args);
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("启动 Strata 失败：{e}"))?;
    let sink = Arc::new(Mutex::new(String::new()));
    if let Some(out) = child.stdout.take() {
        pipe(out, app.clone(), "strata", sink.clone());
    }
    if let Some(err) = child.stderr.take() {
        pipe(err, app.clone(), "strata", sink.clone());
    }
    if let Some(mut old) = STRATA_CHILD.lock().map_err(|e| e.to_string())?.replace(child) {
        let _ = old.kill();
        let _ = old.wait();
    }
    // strata launch 会一直挂在前后台等模型服务结束，所以不能等它退出：
    // 盯着端口 / 就绪日志，一能连上就立刻把地址交给页面
    let base = format!("http://127.0.0.1:{port}");
    let deadline = Instant::now() + Duration::from_secs(1800);
    loop {
        let text = sink.lock().map(|t| t.clone()).unwrap_or_default();
        if port_open(port) || text.contains("ready: http") {
            let v1 = format!("{base}/v1");
            return Ok(json!({
                "engine": "strata", "ok": true, "port": port,
                "url": base.as_str(), "base": v1,
            }));
        }
        let exited = STRATA_CHILD.lock().ok().and_then(|mut guard| match guard.as_mut() {
            Some(c) => c.try_wait().ok().flatten(),
            None => None,
        });
        if let Some(status) = exited {
            if let Some(v) = last_json(&text) {
                if v["ok"] == true {
                    let url = v["urls"]
                        .as_array()
                        .and_then(|list| list.first())
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| base.clone());
                    let v1 = format!("{url}/v1");
                    return Ok(json!({
                        "engine": "strata", "ok": true, "port": port,
                        "url": url.as_str(), "base": v1,
                        "tuned": v["tuned"], "profile": v["profile"],
                    }));
                }
                let message = v["error"]["message"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Strata 拒绝了这次启动");
                return Err(message.to_string());
            }
            return Err(format!("Strata 启动失败（{status}）：{}", tail_line(&text, 600)));
        }
        if Instant::now() > deadline {
            return Err(format!(
                "Strata 启动超时（等不到 {base}）：{}",
                tail_line(&text, 400)
            ));
        }
        thread::sleep(Duration::from_millis(1500));
    }
}

fn strata_stop(ctx: &Ctx, app: &AppHandle) -> Reply {
    if let Some(mut child) = STRATA_CHILD.lock().ok().and_then(|mut guard| guard.take()) {
        let _ = child.kill();
        let _ = child.wait();
    }
    if let Some(cli) = strata() {
        let _ = cli.output(&["launch".to_string(), "--stop".to_string()]);
        emit(app, "strata", "已请求停止 Strata 服务。");
    }
    if let Ok(mut hint) = STRATA_PORT_HINT.lock() {
        *hint = None;
    }
    if let Ok(mut flag) = STRATA_VISION.lock() {
        *flag = None;
    }
    forget_strata_status();
    Ok(strata_info(ctx, false))
}

// ------------------------------------------------------------------ 对话接到正在跑的引擎
// 没起 llama-server 时，对话页用哪个 OpenAI 兼容地址：谁在跑就是谁的（Strata /v1、Magnitude /inference/v1）。
// 状态栏、停止按钮和这里的地址都来自同一个 running / base，不会出现「状态在 A、对话在 B」
fn endpoint() -> Value {
    if let Some(cli) = strata() {
        let running = strata_running(&cli);
        if running["running"] == true {
            return json!({
                "engine": "strata",
                "running": true,
                "ready": running["ready"],
                "base": running["base"],
                "port": running["port"],
                "model": running["model"],
                "vision": running["vision"],
            });
        }
    }
    let running = mag_running();
    if running["running"] == true {
        return json!({
            "engine": "magnitude",
            "running": true,
            "ready": running["ready"],
            "base": running["base"],
            "port": running["port"],
            "model": running["model"],
        });
    }
    json!({"engine": Value::Null, "running": false, "ready": false})
}

// 加速引擎不返回 CORS 头，前端直接 fetch 会被浏览器拦下：对话请求由后端代转，
// 流式结果仍走 api-stream 事件（和第三方 API 共用前端那套读取逻辑），中止走 api_abort
fn stream(app: &AppHandle, a: &Value) -> Reply {
    let id = a["reqId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("缺少请求编号")?
        .to_string();
    let target = endpoint();
    if target["running"] != true {
        return Err("加速引擎还没运行，先在「运行」页启动模型".into());
    }
    let base = target["base"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("引擎地址无效")?;
    let mut body = a["body"].clone();
    if !body.is_object() {
        return Err("请求体必须为对象".into());
    }
    if let Some(model) = target["model"].as_str().filter(|s| !s.is_empty()) {
        body["model"] = json!(model);
    }
    body["stream"] = json!(true);
    let rx = crate::agent::api::reserve(&id)?;
    let reply = crate::agent::api::forward(
        format!("{base}/chat/completions"),
        None,
        body,
        rx,
        |kind, text| {
            app.emit(
                "api-stream",
                json!({"id": id, "kind": kind, "text": text}),
            )
            .map_err(|e| e.to_string())
        },
    );
    crate::agent::api::release(&id);
    reply
}

// ------------------------------------------------------------------ Strata 专用模型（Hugging Face 实际文件清单）

struct Pack {
    id: &'static str,
    title: &'static str,
    model: &'static str,
    files: &'static [&'static str],
    vram: u8,
}

struct Repo {
    repo: &'static str,
    family: &'static str,
    // 下载表里的分组名（和原版一样按模型家族分组）
    group: &'static str,
    side: &'static [&'static str],
    packs: &'static [Pack],
}

const QWEN4_SIDE: &[&str] = &[
    "Qwen4-35B-A3B-PLE-Q4.gguf",
    "Qwen4-35B-A3B-Vision.strata",
    // Strata 认的本地名是 Qwen4-35B-A3B-MTP.strata；仓库里新版换了名字
    "Qwen4-35B-A3B-MTP-ptq-e45bb9529f2e.strata",
];

// mmproj 是看图组件，dflash 是 Draft-2 草稿层：Strata 启动时缺哪个都会自己下，这里一次下全
const MUSE_SIDE: &[&str] = &[
    "mmproj-Muse-Glimmer-1.5-30B-Q8_0.gguf",
    "dflash-Muse-Glimmer-1.5-30B-Q4_K.gguf",
];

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

const NEMO_SIDE: &[&str] = &[
    "mmproj-NemoChonk-Nano-95B-A7B-Preview-BF16.gguf",
    "mmproj-NemoChonk-Nano-95B-A7B-Preview-Q8_0.gguf",
    "mtp-NemoChonk-Nano-95B-A7B-Preview-MXFP4.gguf",
];

static STRATA_REPOS: &[Repo] = &[
    Repo {
        repo: "strata-engine/Qwen4-35B-A3B-Strata",
        family: "qwen4-35b-a3b",
        group: "Qwen4-35B-A3B",
        side: QWEN4_SIDE,
        packs: &[
            Pack {
                id: "qwen4-balanced",
                title: "Qwen4-35B-A3B · Balanced（v3）",
                model: "Balanced",
                files: &["Qwen4-35B-A3B-Balanced-v3.strata"],
                vram: 16,
            },
            Pack {
                id: "qwen4-compact",
                title: "Qwen4-35B-A3B · Compact（v3）",
                model: "Compact",
                files: &["Qwen4-35B-A3B-Compact-v3.strata"],
                vram: 12,
            },
            Pack {
                id: "qwen4-ultra",
                title: "Qwen4-35B-A3B · Ultra",
                model: "Ultra",
                files: &["Qwen4-35B-A3B-Ultra.strata"],
                vram: 24,
            },
        ],
    },
    Repo {
        repo: "ISTA-DASLab/Muse-Glimmer-1.5-30B-GSQ-RCO-GGUF",
        family: "glimmer",
        group: "Muse-Glimmer 1.5 30B",
        side: MUSE_SIDE,
        packs: &[
            Pack {
                id: "glimmer-iq3_s",
                title: "Muse-Glimmer 1.5 30B · IQ3_S",
                model: "GSQ-RCO-IQ3_S",
                files: &["Muse-Glimmer-1.5-30B-GSQ-RCO-IQ3_S.gguf"],
                vram: 16,
            },
            Pack {
                id: "glimmer-iq3_xxs",
                title: "Muse-Glimmer 1.5 30B · IQ3_XXS",
                model: "GSQ-RCO-IQ3_XXS",
                files: &["Muse-Glimmer-1.5-30B-GSQ-RCO-IQ3_XXS.gguf"],
                vram: 12,
            },
            Pack {
                id: "glimmer-iq2_s",
                title: "Muse-Glimmer 1.5 30B · IQ2_S",
                model: "GSQ-RCO-IQ2_S",
                files: &["Muse-Glimmer-1.5-30B-GSQ-RCO-IQ2_S.gguf"],
                vram: 12,
            },
            Pack {
                id: "glimmer-iq2_xs",
                title: "Muse-Glimmer 1.5 30B · IQ2_XS",
                model: "GSQ-RCO-IQ2_XS",
                files: &["Muse-Glimmer-1.5-30B-GSQ-RCO-IQ2_XS.gguf"],
                vram: 12,
            },
        ],
    },
    Repo {
        repo: "ISTA-DASLab/DeepSeek-V4.1-Flash-1214-GSQ-RCO-GGUF",
        family: "deepseek41",
        group: "DeepSeek-V4.1-Flash",
        side: DSV41_SIDE,
        packs: &[
            Pack {
                id: "dsv41-iq1_s",
                title: "DeepSeek-V4.1-Flash · IQ1_S",
                model: "GSQ-RCO-IQ1_S",
                files: DSV41_IQ1_S,
                vram: 12,
            },
            Pack {
                id: "dsv41-iq1_m",
                title: "DeepSeek-V4.1-Flash · IQ1_M",
                model: "GSQ-RCO-IQ1_M",
                files: DSV41_IQ1_M,
                vram: 16,
            },
            Pack {
                id: "dsv41-iq2_xxs",
                title: "DeepSeek-V4.1-Flash · IQ2_XXS",
                model: "GSQ-RCO-IQ2_XXS",
                files: DSV41_IQ2_XXS,
                vram: 24,
            },
        ],
    },
    Repo {
        repo: "ISTA-DASLab/NemoChonk-Nano-95B-A7B-Preview-GSQ-RCO-GGUF",
        family: "nemochonk",
        group: "Mistral 5 NemoChonk Nano",
        side: NEMO_SIDE,
        packs: &[
            Pack {
                id: "nemo-iq3_s",
                title: "Mistral 5 NemoChonk Nano · GSQ-RCO-IQ3_S",
                model: "Preview-GSQ-RCO-IQ3_S",
                files: &["NemoChonk-Nano-95B-A7B-Preview-GSQ-RCO-IQ3_S.gguf"],
                vram: 24,
            },
            Pack {
                id: "nemo-iq3_xxs",
                title: "Mistral 5 NemoChonk Nano · GSQ-RCO-IQ3_XXS",
                model: "Preview-GSQ-RCO-IQ3_XXS",
                files: &["NemoChonk-Nano-95B-A7B-Preview-GSQ-RCO-IQ3_XXS.gguf"],
                vram: 16,
            },
            Pack {
                id: "nemo-iq2_s",
                title: "Mistral 5 NemoChonk Nano · GSQ-RCO-IQ2_S",
                model: "Preview-GSQ-RCO-IQ2_S",
                files: &["NemoChonk-Nano-95B-A7B-Preview-GSQ-RCO-IQ2_S.gguf"],
                vram: 16,
            },
            Pack {
                id: "nemo-iq2_xs",
                title: "Mistral 5 NemoChonk Nano · GSQ-RCO-IQ2_XS",
                model: "Preview-GSQ-RCO-IQ2_XS",
                files: &["NemoChonk-Nano-95B-A7B-Preview-GSQ-RCO-IQ2_XS.gguf"],
                vram: 16,
            },
            Pack {
                id: "nemo-iq2_xxs",
                title: "Mistral 5 NemoChonk Nano · GSQ-RCO-IQ2_XXS",
                model: "Preview-GSQ-RCO-IQ2_XXS",
                files: &["NemoChonk-Nano-95B-A7B-Preview-GSQ-RCO-IQ2_XXS.gguf"],
                vram: 12,
            },
        ],
    },
    Repo {
        repo: "strata-engine/NemoChonk-Nano-95B-A7B-Preview-Strata",
        family: "nemochonk",
        group: "Mistral 5 NemoChonk Nano",
        side: &["NemoChonk-Nano-95B-A7B-Vision.strata"],
        packs: &[
            Pack {
                id: "nemo-compact",
                title: "Mistral 5 NemoChonk Nano · Compact",
                model: "Compact",
                files: &["NemoChonk-Nano-95B-A7B-Compact.strata"],
                vram: 24,
            },
            Pack {
                id: "nemo-ultra",
                title: "Mistral 5 NemoChonk Nano · Ultra",
                model: "Ultra",
                files: &["NemoChonk-Nano-95B-A7B-Ultra.strata"],
                vram: 24,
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

// 一个包可能落在哪些文件夹：第一项是新位置（Strata 的文件夹规则），后面是旧版本落过盘的地方
// 和用户把官方下载的 models 目录手动搬进模型目录的情况
fn pack_dirs(ctx: &Ctx, repo: &Repo, pack: &Pack, target: &Path) -> Vec<PathBuf> {
    let data = strata_data_dir(ctx);
    let tag = format!("{}--{}", repo.repo.replace('/', "--"), pack.id);
    let mut bases = vec![models_dir(ctx), data.clone(), ctx.root.join("strata-models")];
    // 上一版跟着 Strata 桌面版的 data_dir 走，文件落在这里
    if let Some(old) = strata_recorded_dir() {
        if old != data {
            bases.push(old);
        }
    }
    let mut dirs = vec![target.to_path_buf()];
    for base in bases {
        for dir in [
            // 直接把文件散放在这个根目录（用户手动搬过来时最常见的放法）
            base.clone(),
            // 官方布局：<根>/models/<家族>；旧兜底规则：<根>/models/<家族>-<型号>
            base.join("models").join(repo.family),
            base.join("models").join(format!("{}-{}", repo.family, pack.model)),
            // 上一版落盘的位置：<根>/models/<仓库>--<包> 和 <根>/strata-models/<仓库>--<包>
            base.join("models").join(&tag),
            base.join(&tag),
            // 用户直接把官方下载的家族文件夹放进模型目录
            base.join(repo.family),
        ] {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    dirs
}

fn find_pack(family: &str, model: &str) -> Option<(&'static Repo, &'static Pack)> {
    STRATA_REPOS.iter().find_map(|repo| {
        (repo.family == family)
            .then(|| repo.packs.iter().find(|p| p.model == model).map(|p| (repo, p)))
            .flatten()
    })
}

fn pack_main_file(pack: &Pack, dir: &Path) -> Option<PathBuf> {
    for &name in pack.files {
        for candidate in [dir.join(local_name(name)), dir.join(name)] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

// 看图组件：官方仓库里 glimmer / deepseek 下的是 mmproj-*.gguf，qwen4 下的是 *-Vision.strata；
// `strata scan` 也把这些文件标成 role=vision。有组件才让「看图」开关可用
fn vision_in(dir: &Path) -> Option<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|entry| entry.path().is_file())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names.into_iter().find(|name| {
        let lower = name.to_ascii_lowercase();
        (lower.contains("mmproj") && lower.ends_with(".gguf"))
            || (lower.contains("vision") && lower.ends_with(".strata"))
    })
}

// mmproj / dflash 这类配套文件官方可能下的是别的量化版本：同前缀的 .gguf 也算，不卡大小
fn companion_in(dir: &Path, name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let Some(prefix) = ["mmproj-", "dflash-"]
        .into_iter()
        .find(|p| lower.starts_with(*p))
    else {
        return false;
    };
    let Ok(read) = fs::read_dir(dir) else {
        return false;
    };
    read.flatten().any(|entry| {
        let file = entry.file_name().to_string_lossy().to_ascii_lowercase();
        file.starts_with(prefix) && file.ends_with(".gguf")
    })
}

// 仓库里的名字和 Strata 的规范名不一样（Qwen4 的 v3 包、MTP），两个名字都认；
// 大小读不到时只要求文件在
fn file_matches(dir: &Path, remote: &str, local: &str, bytes: u64) -> bool {
    let sized = |name: &str| {
        let path = dir.join(name);
        path.is_file()
            && (bytes == 0 || path.metadata().map(|m| m.len()).unwrap_or(0) == bytes)
    };
    sized(local) || (local != remote && sized(remote)) || companion_in(dir, remote)
}

fn complete_in(dir: &Path, files: &[Value]) -> bool {
    files.iter().all(|f| {
        let remote = f["name"].as_str().unwrap_or_default();
        let local = f["local"].as_str().unwrap_or(remote);
        file_matches(dir, remote, local, f["bytes"].as_u64().unwrap_or(0))
    })
}

// ------------------------------------------------------------------ 磁盘扫描：已下载的 Strata 模型（不依赖 Hugging Face 的清单）
// Strata 本体也是这样扫盘：按目录把主模型文件归成一组，标出缺分片 / 缺看图组件
fn scan_main(name: &str) -> Option<(&'static str, String)> {
    // (家族, 变体)；mmproj / dflash / mtp 是配套文件，不是主模型
    let stem = name.rsplit('.').next().unwrap_or(name);
    if name.starts_with("Qwen4-35B-A3B-") && (name.ends_with(".gguf") || name.ends_with(".strata")) {
        if name.starts_with("Qwen4-35B-A3B-mmproj-") || name.starts_with("Qwen4-35B-A3B-mtp-") || name.starts_with("trunk40-") {
            return None;
        }
        return Some(("qwen4-35b-a3b", stem[14..].to_string()));
    }
    if name.starts_with("Muse-Glimmer-1.5-30B-") && name.ends_with(".gguf") {
        if name.starts_with("Muse-Glimmer-1.5-30B-mmproj-") || name.starts_with("Muse-Glimmer-1.5-30B-dflash-") {
            return None;
        }
        return Some(("glimmer", stem[21..].to_string()));
    }
    if name.starts_with("DeepSeek-V4.1-Flash-1214-") && name.ends_with(".gguf") {
        if name.starts_with("DeepSeek-V4.1-Flash-1214-mmproj-") {
            return None;
        }
        return Some(("deepseek41", stem[25..].to_string()));
    }
    if name.starts_with("NemoChonk-Nano-95B-A7B-") && (name.ends_with(".gguf") || name.ends_with(".strata")) {
        if name.contains("-Vision.strata") || name.starts_with("NemoChonk-Nano-95B-A7B-mtp-") {
            return None;
        }
        return Some(("nemochonk", stem[23..].to_string()));
    }
    None
}
fn shard_key(name: &str) -> (String, Option<u32>, Option<u32>) {
    // "-00001-of-00002" -> (去后缀的名字, 序号, 总数)
    let Some(idx) = name.find("-000") else {
        return (name.to_string(), None, None);
    };
    let Some(end) = name.find("-of-") else {
        return (name.to_string(), None, None);
    };
    if end <= idx {
        return (name.to_string(), None, None);
    }
    let n = name[idx + 1..end].parse::<u32>().ok();
    let total = name[end + 4..].split('.').next().and_then(|s| s.parse::<u32>().ok());
    (name[..idx].to_string(), n, total)
}
fn scan(ctx: &Ctx) -> Reply {
    let mut roots: Vec<PathBuf> = vec![models_dir(ctx), strata_data_dir(ctx), ctx.root.join("strata-models")];
    if let Some(old) = strata_recorded_dir() {
        if !roots.contains(&old) {
            roots.push(old);
        }
    }
    // 每个目录一个条目组：目录 -> 归并键 -> 文件
    let mut groups: Vec<(PathBuf, String, Vec<(String, u64)>)> = Vec::new();
    let mut vision_dirs: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    fn walk(dir: &Path, depth: u32, groups: &mut Vec<(PathBuf, String, Vec<(String, u64)>)>, vision_dirs: &mut std::collections::HashSet<PathBuf>) {
        let Ok(read) = fs::read_dir(dir) else { return };
        for entry in read.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            match entry.file_type() {
                Ok(t) if t.is_dir() => {
                    let lower = name.to_ascii_lowercase();
                    if lower == "image" || lower == "mtp" || lower == "assets" || lower == "tensor-allocation" || lower.starts_with(".") {
                        continue;
                    }
                    if depth > 0 {
                        walk(&path, depth - 1, groups, vision_dirs);
                    }
                }
                Ok(_) => {
                    let lower = name.to_ascii_lowercase();
                    if lower.starts_with("mmproj-") || lower.ends_with("-vision.strata") {
                        vision_dirs.insert(dir.to_path_buf());
                    }
                    let Some((family, _variant)) = scan_main(&name) else { continue };
                    let (key, _n, _t) = shard_key(&name);
                    let bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    let key2 = format!("{family}\u{1}{key}");
                    if let Some(existing) = groups.iter_mut().find(|g| g.0 == dir && g.1 == key2) {
                        existing.2.push((name.clone(), bytes));
                    } else {
                        groups.push((dir.to_path_buf(), key2, vec![(name.clone(), bytes)]));
                    }
                }
                Err(_) => {}
            }
        }
    }
    for root in &roots {
        walk(root, 4, &mut groups, &mut vision_dirs);
    }
    let mut out: Vec<Value> = Vec::new();
    let mut seen: std::collections::HashSet<(PathBuf, String)> = std::collections::HashSet::new();
    for (dir, key, mut files) in groups {
        let family = key.split('\u{1}').next().unwrap_or("");
        let base = key.split('\u{1}').nth(1).unwrap_or("");
        if !seen.insert((dir.clone(), key.clone())) {
            continue;
        }
        files.sort();
        let prefix = match family {
            "qwen4-35b-a3b" => 14,
            "glimmer" => 21,
            "deepseek41" => 25,
            "nemochonk" => 23,
            _ => 0,
        };
        let variant = if prefix > 0 && base.len() > prefix { &base[prefix..] } else { base };
        let label = match family {
            "qwen4-35b-a3b" => "Qwen4-35B-A3B",
            "glimmer" => "Muse-Glimmer 1.5 30B",
            "deepseek41" => "DeepSeek-V4.1-Flash",
            "nemochonk" => "Mistral 5 NemoChonk Nano",
            _ => family,
        };
        let title = if variant.starts_with("UD-") {
            format!("{label} · Unsloth · {variant}")
        } else {
            format!("{label} · {variant}")
        };
        let mut max_shard: u32 = 0;
        let mut have: Vec<u32> = Vec::new();
        for (name, _) in &files {
            let (_, n, t) = shard_key(name);
            if let Some(n) = n {
                have.push(n);
                max_shard = max_shard.max(t.unwrap_or(n));
            }
        }
        let complete = if max_shard > 0 {
            (1..=max_shard).all(|i| have.contains(&i))
        } else {
            true
        };
        let bytes: u64 = files.iter().map(|(_, b)| b).sum();
        out.push(json!({
            "id": format!("{}-{}", family, variant.to_ascii_lowercase()),
            "family": family,
            "model": variant,
            "title": title,
            "group": label,
            "dir": dir,
            "main_path": dir.join(&files[0].0),
            "bytes": bytes,
            "files": files.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>(),
            "complete": complete,
            "vision": vision_dirs.contains(&dir),
            "installed": true,
        }));
    }
    out.sort_by(|a, b| {
        a["dir"].as_str().unwrap_or("").cmp(b["dir"].as_str().unwrap_or(""))
            .then_with(|| a["title"].as_str().unwrap_or("").cmp(b["title"].as_str().unwrap_or("")))
    });
    Ok(json!(out))
}

// 只认自家下载器留下的续传文件：<名字>.<40 位版本号>.part（和它的 .etag），
// 别的工具的 <名字>.part 搬过来也没法续传，留着不动
fn is_own_part(name: &str, base: &str) -> bool {
    let Some(rest) = name
        .strip_prefix(base)
        .and_then(|r| r.strip_prefix('.'))
    else {
        return false;
    };
    let rev = rest
        .strip_suffix(".part.etag")
        .or_else(|| rest.strip_suffix(".part"));
    rev.is_some_and(|rev| rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit()))
}

// 把旧位置里的同名文件（连自家没下完的 .part 一起）改名搬进新目录：同一块盘上只是改目录项，
// 跨盘会直接失败，由调用方决定重新下载还是原地使用
fn adopt_file(from: &Path, to: &Path, names: &[&str]) -> bool {
    let Ok(read) = fs::read_dir(from) else {
        return false;
    };
    let mut moved = false;
    for entry in read.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !names.iter().any(|n| name == *n || is_own_part(name, n)) {
            continue;
        }
        if fs::rename(&path, to.join(name)).is_err() {
            return moved;
        }
        moved = true;
    }
    moved
}

// 主文件和同目录的配套文件一起改名搬进 Strata 认的文件夹；搬不动就返回主文件原路径，
// 由调用方交给 --model-path 原地读（不复制几十 GB）
fn adopt_pack(ctx: &Ctx, repo: &Repo, pack: &Pack, target: &Path) -> Option<PathBuf> {
    for dir in pack_dirs(ctx, repo, pack, target) {
        if dir.as_path() == target {
            continue;
        }
        let Some(main) = pack_main_file(pack, &dir) else {
            continue;
        };
        if fs::create_dir_all(target).is_err() {
            return Some(main);
        }
        for &name in pack.files.iter().chain(repo.side.iter()) {
            // 仓库名和规范名都认：文件可能是官方按仓库名下的
            adopt_file(&dir, target, &[local_name(name), name]);
        }
        return if target.join(local_name(pack.files[0])).is_file() {
            None
        } else {
            Some(main)
        };
    }
    None
}

fn file_size(value: &Value) -> u64 {
    value["size"]
        .as_u64()
        .or_else(|| value["lfs"]["size"].as_u64())
        .unwrap_or(0)
}

fn catalog(ctx: &Ctx, refresh: bool) -> Reply {
    let data = strata_data_dir(ctx);
    if !refresh {
        if let Some((at, dir, v)) = &*CATALOG.lock().unwrap() {
            if at.elapsed() < Duration::from_secs(600) && dir == &data {
                return Ok(v.clone());
            }
        }
    }
    let routes = crate::models::routes::Routes::new(ctx)?;
    let cli = strata();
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
            // 文件要放进 Strata 自己认的文件夹（<数据目录>/models/<家族>），它启动时才找得到。
            // 已经下在旧目录里的也算「已下载」：运行时自动归位，不用再下一遍。
            // 只看主模型文件：mmproj / dflash 这类配套文件缺了，Strata 启动时会自己补，
            // 不能因为少了它们就把用户的模型判成「没下过」（官方原版下载的目录也未必有）
            let target = strata_folder(cli.as_ref(), &data, repo.family, pack.model);
            let main = &files[..pack.files.len()];
            let found = pack_dirs(ctx, repo, pack, &target)
                .into_iter()
                .find(|dir| complete_in(dir, main));
            let installed = complete && found.is_some();
            let cached = found.as_ref().is_some_and(|dir| dir != &target);
            let vision = found.as_ref().and_then(|dir| vision_in(dir));
            items.push(json!({
                "id": pack.id,
                "repo": repo.repo,
                "family": repo.family,
                "group": repo.group,
                "model": pack.model,
                "title": pack.title,
                "vram": pack.vram,
                "bytes": bytes,
                "files": files,
                "incomplete": !complete,
                "installed": installed,
                "cached": cached,
                "vision": vision.is_some(),
                "vision_file": vision,
                "dir": found.unwrap_or_else(|| target.clone()),
                "target": target,
                "data_dir": data,
            }));
        }
    }
    let value = json!(items);
    *CATALOG.lock().unwrap() = Some((Instant::now(), data, value.clone()));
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
    let family = item["family"].as_str().ok_or("模型家族无效")?;
    let model = item["model"].as_str().ok_or("模型型号无效")?;
    let Some((pack_repo, pack)) = find_pack(family, model) else {
        return Err("没有这个专用模型".into());
    };
    // 新文件一律落在设置里模型目录下面的 Strata 文件夹（<模型目录>/strata/models/<家族>）
    let target = PathBuf::from(item["target"].as_str().ok_or("模型目录无效")?);
    let dir = target.clone();
    let sources: Vec<PathBuf> = pack_dirs(ctx, pack_repo, pack, &target)
        .into_iter()
        .filter(|d| d != &target)
        .collect();
    let files: Vec<Value> = item["files"]
        .as_array()
        .cloned()
        .ok_or("模型文件清单无效")?;
    let job = format!("accel:strata:{id}");
    // 已经按本地名落好的文件不重下；旧目录里同名的（含没下完的 .part）改名搬过来，
    // 剩下的一起交给模型层的下载器。跨盘改名会失败，那样就按缺的重新下
    let mut pending: Vec<Value> = Vec::new();
    for file in &files {
        let remote = file["name"].as_str().unwrap_or_default();
        let local = local_name(remote);
        let size = file["bytes"].as_u64().unwrap_or(0);
        if file_matches(&target, remote, local, size) {
            continue;
        }
        let short = if local == remote {
            vec![remote]
        } else {
            vec![local, remote]
        };
        let from = sources
            .iter()
            .find(|source| file_matches(source.as_path(), remote, local, size));
        let Some(from) = from else {
            pending.push(file.clone());
            continue;
        };
        if fs::create_dir_all(&target).is_err() || !adopt_file(from, &target, &short) {
            pending.push(file.clone());
        } else {
            emit(
                app,
                "strata",
                format!("已把 {} 里已有的 {local} 搬进 Strata 模型目录", from.display()),
            );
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
        fs::create_dir_all(&target).map_err(|e| e.to_string())?;
        // 旧目录里没下完的 .part 也搬过来，接着续传而不是从头再来
        for file in &pending {
            let remote = file["name"].as_str().unwrap_or_default();
            for source in &sources {
                adopt_file(source, &target, &[remote]);
            }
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
        // 暂停后盘上留下 .part，下次点下载会接着续传：界面停在「已暂停」而不是静默消失
        let paused = flag.load(Ordering::Relaxed);
        let _ = app.emit(
            "download-progress",
            if paused {
                json!({"id": job, "status": "cancelled"})
            } else {
                json!({"id": job, "status": "reset"})
            },
        );
        *CATALOG.lock().map_err(|e| e.to_string())? = None;
        if paused {
            return Err("已暂停下载，再点下载会接着续传".into());
        }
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
    let jobs = JOBS.lock().map_err(|e| e.to_string())?;
    if let Some(flag) = jobs.get(id) {
        flag.store(true, Ordering::Relaxed);
        return Ok(Value::Null);
    }
    // 界面上只有一条专用模型下载：id 对不上时把正在跑的都停掉，别让「暂停」点空
    for (key, flag) in jobs.iter() {
        if key.ends_with(id) || id.ends_with(key.as_str()) {
            flag.store(true, Ordering::Relaxed);
        }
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
    model: Value,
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
            "model": running.model,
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
    download_file(&http(900)?, &proxied(ctx, download_url), &archive, Some(app))
        .map_err(net_err)?;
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
    // 以磁盘上的实际文件为准：这里找不到命令就是没装成，不能只报「完成」
    if mag_exe().is_none() {
        return Err(format!(
            "Magnitude 安装包已解开，但没有找到 {exe_name}（{}）",
            target.display()
        ));
    }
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
            return Err(format!("Magnitude 启动后立刻退出了：{}", tail_line(&text, 500)));
        }
        if Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            let text = sink.lock().map(|b| b.clone()).unwrap_or_default();
            return Err(format!(
                "Magnitude 启动超时，{port} 端口没有起来：{}",
                tail_line(&text, 500)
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
    *MAG.lock().unwrap() = Some(Mag {
        child,
        port,
        model: loaded.clone(),
    });
    Ok(json!({
        "engine": "magnitude", "ok": true, "port": port,
        "base": format!("http://127.0.0.1:{port}/inference/v1"),
        "model": loaded,
    }))
}

// ------------------------------------------------------------------ 命令入口

fn status(ctx: &Ctx, refresh: bool) -> Value {
    json!({"strata": strata_info(ctx, refresh), "magnitude": mag_info(refresh)})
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

fn stop(ctx: &Ctx, app: &AppHandle, a: &Value) -> Reply {
    match a["engine"].as_str().unwrap_or("strata") {
        "magnitude" => {
            mag_stop();
            Ok(json!({"magnitude": mag_info(false)}))
        }
        _ => strata_stop(ctx, app),
    }
}

pub fn handle(cmd: &str, a: &Value, ctx: &Ctx, app: &AppHandle) -> Option<Reply> {
    Some(match cmd {
        "accel_info" => Ok(status(ctx, false)),
        "accel_check" => Ok(status(ctx, true)),
        "accel_install" => install(ctx, app, a),
        "accel_models" => catalog(ctx, a["refresh"] == true),
        "strata_scan" => scan(ctx),
        "accel_download" => download(ctx, app, a),
        "accel_cancel" => cancel(a),
        "accel_run" => run(ctx, app, a),
        "accel_stop" => stop(ctx, app, a),
        "accel_endpoint" => Ok(endpoint()),
        "accel_stream" => stream(app, a),
        "accel_status" => Ok(json!({
            "strata": strata()
                .map(|c| strata_running(&c))
                .unwrap_or_else(|| json!({"running": false})),
            "magnitude": mag_running(),
        })),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_identifies_main_models_and_skips_side_files() {
        assert_eq!(scan_main("Qwen4-35B-A3B-UD-Q4_K_XL-00001-of-00002.gguf"), Some(("qwen4-35b-a3b", "UD-Q4_K_XL-00001-of-00002".into())));
        assert_eq!(scan_main("Muse-Glimmer-1.5-30B-GSQ-RCO-IQ3_S.gguf"), Some(("glimmer", "GSQ-RCO-IQ3_S".into())));
        assert_eq!(scan_main("NemoChonk-Nano-95B-A7B-Preview-GSQ-RCO-IQ3_XXS.gguf"), Some(("nemochonk", "Preview-GSQ-RCO-IQ3_XXS".into())));
        assert_eq!(scan_main("NemoChonk-Nano-95B-A7B-Ultra.strata"), Some(("nemochonk", "Ultra".into())));
        assert_eq!(scan_main("mmproj-Qwen4-35B-A3B-BF16.gguf"), None);
        assert_eq!(scan_main("NemoChonk-Nano-95B-A7B-Vision.strata"), None);
        assert_eq!(shard_key("Qwen4-35B-A3B-UD-Q4_K_XL-00002-of-00002.gguf"), ("Qwen4-35B-A3B-UD-Q4_K_XL".into(), Some(2), Some(2)));
        assert_eq!(shard_key("Muse-Glimmer-1.5-30B-GSQ-RCO-IQ3_S.gguf"), ("Muse-Glimmer-1.5-30B-GSQ-RCO-IQ3_S.gguf".into(), None, None));
    }

    #[test]
    fn engine_address_always_points_at_the_openai_path() {
        // CLI 报的是根地址，界面展示和对话转发都用带 /v1 的那个
        assert_eq!(v1_base("http://127.0.0.1:8080"), "http://127.0.0.1:8080/v1");
        assert_eq!(v1_base("http://127.0.0.1:8080/"), "http://127.0.0.1:8080/v1");
        assert_eq!(v1_base("http://127.0.0.1:8080/v1"), "http://127.0.0.1:8080/v1");
    }

    #[test]
    fn strata_files_live_under_the_configured_model_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::new(tmp.path().join("state")).unwrap();
        let models = tmp.path().join("AI-Models");
        ctx.write(
            "settings",
            &json!({"models_dir": models.display().to_string()}),
        )
        .unwrap();
        let data = strata_data_dir(&ctx);
        assert_eq!(data, models.join("strata"));
        // 没装 CLI 时按官方规则落盘：<数据目录>/models/<家族>
        assert_eq!(
            strata_folder(None, &data, "glimmer", "GSQ-RCO-IQ2_XS"),
            data.join("models").join("glimmer")
        );
    }

    #[test]
    fn files_downloaded_to_the_old_layout_are_reused_not_redownloaded() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::new(tmp.path().join("state")).unwrap();
        let repo = &STRATA_REPOS[1];
        let pack = &repo.packs[0];
        // 上一版的位置：<数据目录>/strata-models/<仓库>--<包>
        let old = ctx
            .root
            .join("strata-models")
            .join(format!("{}--{}", repo.repo.replace('/', "--"), pack.id));
        fs::create_dir_all(&old).unwrap();
        let mut files = Vec::new();
        for name in pack.files.iter().chain(repo.side.iter()) {
            fs::write(old.join(name), b"x").unwrap();
            files.push(json!({"name": name, "local": local_name(name), "bytes": 1}));
        }
        let target = strata_data_dir(&ctx).join("models").join(repo.family);
        assert!(!complete_in(&target, &files));
        assert!(pack_dirs(&ctx, repo, pack, &target)
            .iter()
            .any(|dir| complete_in(dir, &files)));
        // 运行时归位：同盘只是改名，归位后 Strata 按家族 + 型号就能找到
        assert!(adopt_pack(&ctx, repo, pack, &target).is_none());
        assert!(pack_main_file(pack, &target).is_some());
    }

    #[test]
    fn repository_names_and_official_sidecars_are_recognised() {
        let dir = tempfile::tempdir().unwrap();
        // 仓库里的名字和 Strata 的规范名不一样（Qwen4 的 v3 包）
        fs::write(dir.path().join("Qwen4-35B-A3B-Balanced-v3.strata"), b"x").unwrap();
        assert!(file_matches(
            dir.path(),
            "Qwen4-35B-A3B-Balanced-v3.strata",
            "Qwen4-35B-A3B-Balanced.strata",
            1
        ));
        // 配套文件官方可能下成别的量化版本：同前缀也算，不卡大小
        fs::write(
            dir.path().join("mmproj-Muse-Glimmer-1.5-30B-F16.gguf"),
            b"x",
        )
        .unwrap();
        assert!(file_matches(
            dir.path(),
            "mmproj-Muse-Glimmer-1.5-30B-Q8_0.gguf",
            "mmproj-Muse-Glimmer-1.5-30B-Q8_0.gguf",
            999
        ));
    }

    #[test]
    fn picture_component_is_recognised_in_a_pack_folder() {
        let dir = tempfile::tempdir().unwrap();
        assert!(vision_in(dir.path()).is_none());
        // glimmer / deepseek：mmproj-*.gguf
        fs::write(dir.path().join("mmproj-Muse-Glimmer-1.5-30B-Q8_0.gguf"), b"x").unwrap();
        assert_eq!(
            vision_in(dir.path()).as_deref(),
            Some("mmproj-Muse-Glimmer-1.5-30B-Q8_0.gguf")
        );
        // qwen4：*-Vision.strata
        let qwen = tempfile::tempdir().unwrap();
        fs::write(qwen.path().join("Qwen4-35B-A3B-Vision.strata"), b"x").unwrap();
        assert_eq!(
            vision_in(qwen.path()).as_deref(),
            Some("Qwen4-35B-A3B-Vision.strata")
        );
    }
}
