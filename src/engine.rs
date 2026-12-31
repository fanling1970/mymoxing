use crate::{Ctx, Reply};
use reqwest::blocking::Client;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        LazyLock, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use tauri::{AppHandle, Emitter};

struct Running {
    child: Child,
    path: String,
    port: u16,
    ready: bool,
    since: Instant,
    last_log: String,
    gpu_error: bool,
}
#[derive(Default)]
struct Service {
    running: Option<Running>,
    crash: Value,
}
static SERVICE: LazyLock<Mutex<Service>> = LazyLock::new(Default::default);
const EXE: &str = if cfg!(windows) {
    "llama-server.exe"
} else {
    "llama-server"
};

fn find_in(dir: &Path, depth: usize) -> Option<PathBuf> {
    if dir.join(EXE).is_file() {
        return Some(dir.join(EXE));
    }
    if depth == 0 {
        return None;
    }
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .find_map(|e| find_in(&e.path(), depth - 1))
}
pub fn executable(ctx: &Ctx) -> Option<PathBuf> {
    let saved = ctx.read("engine", Value::Null).ok()?;
    saved["server_path"]
        .as_str()
        .or_else(|| saved.as_str())
        .map(PathBuf::from)
        .into_iter()
        .chain(env::var_os("MYMOXING_LLAMA_SERVER").map(PathBuf::from))
        .chain(env::split_paths(&env::var_os("PATH").unwrap_or_default()).map(|d| d.join(EXE)))
        .chain(["/opt/homebrew/bin", "/usr/local/bin"].map(|d| Path::new(d).join(EXE)))
        .find(|p| p.is_file())
        .and_then(|p| p.canonicalize().ok())
}
pub fn info(ctx: &Ctx) -> Value {
    let Some(p) = executable(ctx) else {
        return Value::Null;
    };
    if let Ok(v) = ctx.read("engine", Value::Null) {
        if v["server_path"].as_str().map(Path::new) == Some(&p) {
            return v;
        }
    }
    json!({"server_path":p,"variant":"auto","tag":"系统引擎"})
}
fn register(ctx: &Ctx, path: PathBuf, tag: &str, variant: &str) -> Reply {
    ctx.write("engine",&json!({"server_path":path.canonicalize().map_err(|e|e.to_string())?,"tag":tag,"variant":variant}))?;
    Ok(info(ctx))
}
fn install_archive(ctx: &Ctx, file: &Path, zip: bool, tag: &str, variant: &str) -> Reply {
    let root = ctx.root.join("engines");
    fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let temp = tempfile::tempdir_in(root).map_err(|e| e.to_string())?;
    let input = fs::File::open(file).map_err(|e| e.to_string())?;
    if zip {
        zip::ZipArchive::new(input)
            .map_err(|e| e.to_string())?
            .extract(temp.path())
            .map_err(|e| e.to_string())?;
    } else {
        tar::Archive::new(flate2::read::GzDecoder::new(input))
            .unpack(temp.path())
            .map_err(|e| e.to_string())?;
    }
    let path = find_in(temp.path(), 4).ok_or("压缩包里没有 llama-server")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    let result = register(ctx, path, tag, variant)?;
    let _ = temp.keep();
    Ok(result)
}
static CANCEL: AtomicBool = AtomicBool::new(false);
static INSTALL: Mutex<()> = Mutex::new(());
fn install(ctx: &Ctx, app: &AppHandle, force: bool) -> Reply {
    let _lock = INSTALL.lock().unwrap();
    CANCEL.store(false, Ordering::Release);

    let pattern = match (env::consts::OS, env::consts::ARCH) {
        ("macos", "aarch64") => "bin-macos-arm64",
        ("macos", "x86_64") => "bin-macos-x64",
        ("windows", "x86_64") if ctx.settings()?["engine_cpu"] != true => "bin-win-vulkan-x64",
        ("windows", "x86_64") => "bin-win-cpu-x64",
        ("linux", "x86_64") => "bin-ubuntu-x64",
        _ => return Err("请从设置导入适合本平台的 llama.cpp 引擎目录".into()),
    };
    let client = Client::builder()
        .user_agent("mymoxing")
        .timeout(Duration::from_secs(600))
        .build()
        .map_err(|e| e.to_string())?;
    let releases: Value = client
        .get("https://api.github.com/repos/ggml-org/llama.cpp/releases?per_page=4")
        .send()
        .and_then(|r| r.error_for_status())
        .and_then(|r| r.json())
        .map_err(|e| e.to_string())?;
    let (tag, asset) = releases
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|rel| {
            let asset = rel["assets"].as_array()?.iter().find(|a| {
                a["name"].as_str().is_some_and(|n| {
                    n.starts_with("llama-")
                        && n.contains(pattern)
                        && (n.ends_with(".zip") || n.ends_with(".tar.gz"))
                })
            })?;
            Some((rel["tag_name"].as_str()?, asset))
        })
        .ok_or("当前发行版无适配包，请导入引擎目录")?;
    let variant = if pattern.contains("vulkan") {
        "vulkan"
    } else if pattern.contains("macos") {
        "metal"
    } else {
        "cpu"
    };
    let current = info(ctx);
    if !force && current["tag"] == tag && current["variant"] == variant {
        return Ok(current);
    }
    let official = asset["browser_download_url"]
        .as_str()
        .ok_or("发行包缺少地址")?;
    let cfg = ctx.settings()?;
    let prefix = cfg["github_mirror"]
        .as_str()
        .unwrap_or("")
        .trim_end_matches('/');
    let url = if prefix.is_empty() {
        official.to_owned()
    } else {
        format!("{prefix}/{official}")
    };
    let expected = asset["digest"]
        .as_str()
        .and_then(|s| s.strip_prefix("sha256:"))
        .ok_or("GitHub 没有提供发行包 SHA-256")?;
    let mut digest = Sha256::new();
    let mut archive = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
    let mut body = client
        .get(&url)
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|e| e.to_string())?;
    let total = body.content_length();
    let mut done = 0;
    let mut last = Instant::now();
    let began = Instant::now();
    let mut buf = [0; 65536];
    loop {
        if CANCEL.load(Ordering::Acquire) {
            return Err("安装下载已取消".into());
        }
        let n = body.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
        archive.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        done += n as u64;
        if last.elapsed() > Duration::from_millis(250) {
            let _=app.emit("download-progress",json!({"id":"engine","status":"downloading","done":done,"total":total,"speed":done as f64/began.elapsed().as_secs_f64(),"file_index":0,"file_count":1}));
            last = Instant::now();
        }
    }
    if total.is_some_and(|size| size != done) {
        return Err("引擎包下载不完整".into());
    }
    if format!("{:x}", digest.finalize()) != expected {
        return Err("引擎包 SHA-256 校验失败".into());
    }
    install_archive(ctx, archive.path(), url.ends_with(".zip"), tag, variant)
}
fn status(s: &Service) -> Value {
    match s.running.as_ref() {
        None => json!({"running":false,"ready":false}),
        Some(r) => {
            json!({"running":true,"ready":r.ready,"model_path":r.path,"model_name":Path::new(&r.path).file_stem(),"port":r.port})
        }
    }
}
pub fn stop() {
    if let Some(mut r) = SERVICE.lock().unwrap().running.take() {
        let _ = r.child.kill();
        let _ = r.child.wait();
    }
}
pub fn pid() -> Option<u32> {
    SERVICE
        .lock()
        .unwrap()
        .running
        .as_ref()
        .map(|r| r.child.id())
}
fn log_pipe(pipe: impl Read + Send + 'static, app: AppHandle, pid: u32) {
    thread::spawn(move || {
        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
            let mut s = SERVICE.lock().unwrap();
            let Some(r) = s.running.as_mut().filter(|r| r.child.id() == pid) else {
                break;
            };
            let lower = line.to_ascii_lowercase();
            r.gpu_error |= [
                "cuda error",
                "metal error",
                "vulkan error",
                "out of device memory",
                "ggml_cuda_error",
            ]
            .iter()
            .any(|s| lower.contains(s));
            r.last_log = line.clone();
            drop(s);
            let _ = app.emit("server-log", line);
        }
    });
}
fn monitor(pid: u32, app: AppHandle) {
    thread::spawn(move || loop {
        thread::sleep(Duration::from_millis(500));
        let mut s = SERVICE.lock().unwrap();
        let Some(r) = s.running.as_mut().filter(|r| r.child.id() == pid) else {
            break;
        };
        let Ok(Some(exit)) = r.child.try_wait() else {
            continue;
        };
        s.crash = json!({"model_path":r.path,"gpu_error":r.gpu_error,"message":format!("llama-server {exit}\n{}",r.last_log)});
        s.running = None;
        let crash = s.crash.clone();
        let st = status(&s);
        drop(s);
        let _ = app.emit("server-status", st);
        let _ = app.emit("server-crashed", crash);
        break;
    });
}
fn custom(input: &str) -> Result<(Vec<String>, Vec<String>), String> {
    let tokens = shell_words::split(input).map_err(|e| e.to_string())?;
    let mut it = tokens.into_iter();
    let mut keep = Vec::new();
    let mut dropped = Vec::new();
    while let Some(t) = it.next() {
        let flag = t.split('=').next().unwrap();
        if matches!(flag, "-m" | "--model" | "--mmproj" | "--host" | "--port") {
            let paired = !t.contains('=');
            dropped.push(t);
            if paired {
                if let Some(v) = it.next() {
                    dropped.push(v)
                }
            }
        } else {
            keep.push(t);
        }
    }
    Ok((keep, dropped))
}
/// Windows 的 canonicalize 会带 \\?\ 长路径前缀：llama-server 用普通路径就够了，
/// 和官方启动命令也保持一致，拼参数时去掉
fn clean_path(p: &str) -> String {
    p.strip_prefix("\\\\?\\").unwrap_or(p).to_string()
}
/// 显存卸载（和官方命令一致）：MoE 模型 -ngl 999 全上显卡、放不下的专家层用
/// --n-cpu-moe 挪到 CPU；稠密模型只有显存放得下才 -ngl 999，否则维持默认（CPU）避免分配失败
pub(crate) fn offload(size: u64, blocks: u64, experts: u64, vram: u64) -> (Option<u64>, Option<u64>) {
    if vram == 0 || size == 0 || blocks == 0 {
        return (None, None);
    }
    if size <= vram {
        return (Some(999), None);
    }
    if experts > 0 {
        // 留 1/3 显存 + 1 GB 给 KV、计算缓冲和桌面（和官方一样保守，
        // 26.8 GB 模型配 16 GB 卡算出来约 25 层专家留 CPU，和官方一致）
        let eff = vram.saturating_sub(vram / 3).saturating_sub(1u64 << 30);
        let k = if size > eff {
            ((size - eff) * blocks / size).clamp(1, blocks)
        } else {
            0
        };
        (Some(999), if k > 0 { Some(k) } else { None })
    } else {
        (None, None)
    }
}
#[allow(clippy::too_many_arguments)]
pub fn launch_args(
    cfg: &Value,
    path: &str,
    ctx_size: u64,
    port: u16,
    level: u64,
    mmproj: Option<&str>,
    custom_args: &str,
    ngl: Option<u64>,
    cpu_moe: Option<u64>,
    moe: bool,
) -> Result<Vec<String>, String> {
    let (extra, _) = custom(custom_args)?;
    let has = |names: &[&str]| {
        extra
            .iter()
            .any(|s| names.contains(&s.split('=').next().unwrap()))
    };
    let host = if cfg["lan_access"] == true {
        "0.0.0.0"
    } else {
        "127.0.0.1"
    };
    let model_path = clean_path(path);
    // 参数顺序和官方命令一致：-m --mmproj -ngl --n-cpu-moe -c -np -fa --jinja -b -ub --host --port
    let mut args = vec!["-m".into(), model_path.clone()];
    if let Some(p) = mmproj.filter(|p| !p.is_empty() && level < 4) {
        args.extend(["--mmproj".into(), clean_path(p)]);
    }
    // 显存卸载（和官方命令一致）：-ngl 999 + 必要时 --n-cpu-moe
    if cfg["engine_cpu"] != true {
        if let Some(n) = ngl {
            if !has(&["-ngl", "--gpu-layers", "--n-gpu-layers"]) {
                args.extend(["-ngl".into(), n.to_string()]);
            }
        }
        if let Some(k) = cpu_moe {
            if !has(&["--n-cpu-moe"]) {
                args.extend(["--n-cpu-moe".into(), k.to_string()]);
            }
        }
    }
    if !has(&["-c", "--ctx-size"]) {
        args.extend(["-c".into(), ctx_size.to_string()]);
    }
    if cfg["engine_cpu"] == true && !has(&["-ngl", "--gpu-layers", "--n-gpu-layers"]) {
        args.extend(["-ngl".into(), "0".into()]);
    }
    // 同时处理几个请求（-np）：默认 1，和官方截图一致；设了就按设置走
    if !has(&["-np", "--parallel"]) {
        let np = cfg["parallel"].as_u64().unwrap_or(1).clamp(1, 4);
        args.extend(["-np".into(), np.to_string()]);
    }
    let fa = cfg["perf_fa"] != "off" && level < 2;
    if !has(&["-fa", "--flash-attn"]) {
        // 和官方一致：开着就写 auto（让 llama.cpp 按后端能力决定），关了才写 off
        args.extend(["-fa".into(), if fa { "auto" } else { "off" }.into()]);
    }
    // Jinja 模板：让新版聊天模板（Qwen / Gemma 等）按官方命令带上
    if !has(&["--jinja"]) {
        args.push("--jinja".into());
    }
    // KV 缓存精度，和官方同一套规则（固定、不随设置变）：MoE 模型用 f16
    // （llama.cpp 默认值，不写）；稠密模型用 q8_0（显式写出来）
    let kv = if level >= 1 || moe { "f16" } else { "q8_0" };
    if kv != "f16" && !has(&["-ctk", "--cache-type-k"]) {
        args.extend([
            "--cache-type-k".into(),
            kv.into(),
            "--cache-type-v".into(),
            kv.into(),
        ]);
    }
    if level >= 5 {
        args.extend(["-b".into(), "128".into(), "-ub".into(), "64".into()]);
    } else if moe && !has(&["-b", "--batch-size", "-ub", "--ubatch-size"]) {
        // 和官方一致：批大小 2048 只给 MoE 模型加
        args.extend(["-b".into(), "2048".into(), "-ub".into(), "2048".into()]);
    }
    if let Some(devices) = cfg["gpu_devices"]
        .as_array()
        .filter(|v| !v.is_empty() && cfg["engine_cpu"] != true)
    {
        if !has(&["-dev", "--device"]) {
            args.extend([
                "--device".into(),
                devices
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(","),
            ]);
        }
    }
    // 加载方式：never = --no-mmap（整文件读进内存）；auto = 小模型（≤16 GB）不走映射，
    // 大模型保留默认映射，避免内存不够时启动失败；always = 始终用映射
    let no_mmap = match cfg["load_mode"].as_str().unwrap_or("auto") {
        "never" => true,
        "always" => false,
        _ => std::fs::metadata(&model_path)
            .map(|m| m.len() <= 16 * 1024 * 1024 * 1024)
            .unwrap_or(false),
    };
    if no_mmap && !has(&["--no-mmap", "--mmap"]) {
        args.push("--no-mmap".into());
    }
    args.extend(["--host".into(), host.into(), "--port".into(), port.to_string()]);
    args.extend(extra);
    Ok(args)
}
fn start(ctx: &Ctx, app: &AppHandle, a: &Value) -> Reply {
    let path = a["path"].as_str().ok_or("缺少模型路径")?;
    let model = crate::models::lookup(ctx, path)?;
    let exe = executable(ctx).ok_or("尚未安装 llama.cpp，请先安装或导入引擎")?;
    let cfg = ctx.settings()?;
    let preferred = cfg["port"].as_u64().unwrap_or(8686) as u16;
    let levels = ctx.read("safe_levels", json!({}))?;
    let level = a["safe"]
        .as_u64()
        .or_else(|| levels[path].as_u64())
        .unwrap_or(0)
        .min(5);
    let len = a["ctx"]
        .as_u64()
        .filter(|v| *v > 0)
        .unwrap_or_else(|| model["plan"]["ctx"].as_u64().unwrap_or(32768));
    let saved = ctx.read("custom_args", json!({}))?;
    custom(saved[path].as_str().unwrap_or(""))?;
    stop();
    let mut s = SERVICE.lock().unwrap();
    if s.running.is_some() {
        return Err("请先停止当前运行的模型".into());
    }
    let port = (preferred..=preferred.saturating_add(100))
        .find(|n| TcpListener::bind(("127.0.0.1", *n)).is_ok())
        .ok_or("没有可用端口")?;
    let mut cmd = Command::new(exe);
    let mm = model["mmproj"]
        .as_str()
        .filter(|p| !p.is_empty() && level < 4 && a["vision"] != false);
    let (ngl, cpu_moe) = {
        let info = &model["info"];
        offload(
            info["total_bytes"].as_u64().unwrap_or(0),
            info["block_count"].as_u64().unwrap_or(0),
            info["expert_count"].as_u64().unwrap_or(0),
            crate::hardware::total_gpu_vram(ctx),
        )
    };
    let moe = model["info"]["expert_count"].as_u64().unwrap_or(0) > 0;
    let args = launch_args(
        &cfg,
        path,
        len,
        port,
        level,
        mm,
        saved[path].as_str().unwrap_or(""),
        ngl,
        cpu_moe,
        moe,
    )?;
    crate::media::stop();
    if level >= 3 {
        cmd.env("GGML_CUDA_DISABLE_GRAPHS", "1");
    }
    let mut child = crate::hidden(&mut cmd)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("启动 llama-server 失败：{e}"))?;
    let id = child.id();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    s.running = Some(Running {
        child,
        path: path.into(),
        port,
        ready: false,
        since: Instant::now(),
        last_log: String::new(),
        gpu_error: false,
    });
    s.crash = Value::Null;
    let _ = app.emit("server-status", status(&s));
    drop(s);
    log_pipe(stdout, app.clone(), id);
    log_pipe(stderr, app.clone(), id);
    let http = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(|e| e.to_string())?;
    let until = Instant::now() + Duration::from_secs(600);
    loop {
        let healthy = http
            .get(format!("http://127.0.0.1:{port}/health"))
            .send()
            .is_ok_and(|r| r.status().is_success());
        let mut s = SERVICE.lock().unwrap();
        let r = s
            .running
            .as_mut()
            .filter(|r| r.child.id() == id)
            .ok_or("模型启动已取消")?;
        if let Some(exit) = r.child.try_wait().map_err(|e| e.to_string())? {
            let err = format!("加载模型失败（{exit}）：{}", r.last_log);
            s.crash = json!({"message":err,"model_path":path,"gpu_error":r.gpu_error});
            s.running = None;
            let _ = app.emit("server-status", status(&s));
            return Err(err);
        }
        if healthy {
            r.ready = true;
            let _ = app.emit("server-status", status(&s));
            drop(s);
            monitor(id, app.clone());
            ctx.update("safe_levels", json!({}), |v| {
                v[path] = json!(level);
                Ok(())
            })?;
            return Ok(
                json!({"ctx":len,"safe_level":level,"vision":mm.is_some(),"model_repo":model["repo"],"vision_off":if mm.is_some(){Value::Null}else if model["mmproj"].is_string(){json!("safe")}else{json!("none")}}),
            );
        }
        if Instant::now() >= until {
            let _ = r.child.kill();
            let _ = r.child.wait();
            s.running = None;
            let _ = app.emit("server-status", status(&s));
            return Err("引擎加载超时".into());
        }
        drop(s);
        thread::sleep(Duration::from_millis(200));
    }
}
fn check_engine(ctx: &Ctx) -> Reply {
    let exe = executable(ctx).ok_or("未检测到引擎")?;
    let mut cmd = Command::new(exe);
    crate::hidden(&mut cmd);
    let output = cmd
        .arg("--list-devices")
        .output()
        .map_err(|e| e.to_string())?;
    let devices = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let gpus: Vec<_> = devices
        .lines()
        .filter_map(|line| {
            let (id, tail) = line.trim().split_once(": ")?;
            if !tail.contains("MiB") || id.contains(char::is_whitespace) {
                return None;
            }
            let (name, capacity) = tail.rsplit_once(" (")?;
            let mib = capacity.split_whitespace().next()?.parse::<u64>().ok();
            Some(json!({"id":id,"name":name,"mib":mib}))
        })
        .collect();
    Ok(
        json!({"bad_arch":[],"unknown":!output.status.success(),"gpu_ok":!gpus.is_empty(),"devices":devices,"gpus":gpus}),
    )
}
fn save_args(ctx: &Ctx, a: &Value) -> Reply {
    let path = a["path"].as_str().ok_or("缺少路径")?;
    let (kept, dropped) = custom(a["args"].as_str().unwrap_or(""))?;
    ctx.update("custom_args", json!({}), |m| {
        m[path] = json!(shell_words::join(kept));
        Ok(())
    })?;
    Ok(json!(dropped))
}
fn import_directory(ctx: &Ctx) -> Reply {
    let Some(dir) = rfd::FileDialog::new().pick_folder() else {
        return Ok(Value::Null);
    };
    let file = find_in(&dir, 3).ok_or("未找到 llama-server")?;
    register(ctx, file, "手动导入", "auto")
}
pub fn handle(cmd: &str, a: &Value, ctx: &Ctx, app: &AppHandle) -> Option<Reply> {
    Some(match cmd {
        "cancel_download" if a["id"] == "engine" => {
            CANCEL.store(true, Ordering::Release);
            Ok(Value::Null)
        }
        "install_engine" => install(ctx, app, a["force"].as_bool().unwrap_or(false)),
        "import_engine_zip" => match rfd::FileDialog::new()
            .add_filter("llama.cpp", &["zip"])
            .pick_file()
        {
            Some(p) => install_archive(ctx, &p, true, "手动导入", "auto"),
            None => Ok(Value::Null),
        },
        "import_engine_dir" => import_directory(ctx),
        "server_status" => Ok(status(&SERVICE.lock().unwrap())),
        "start_model" => start(ctx, app, a),
        "stop_model" => {
            stop();
            let _ = app.emit("server-status", status(&SERVICE.lock().unwrap()));
            Ok(Value::Null)
        }
        "last_crash" => Ok(SERVICE.lock().unwrap().crash.clone()),
        "load_progress" => {
            let s = SERVICE.lock().unwrap();
            Ok(match &s.running {
                Some(r) => {
                    json!({"running":true,"stage":if r.ready{"已就绪"}else{"读取模型权重"},"fraction":-1,"elapsed_s":r.since.elapsed().as_secs(),"last_log":r.last_log})
                }
                None => json!({"running":false}),
            })
        }
        "engine_check" => check_engine(ctx),
        "set_custom_args" => save_args(ctx, a),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn engine_manages_port_model_and_vision_once() {
        let args = launch_args(
            &json!({"lan_access":false}),
            "/tmp/my model",
            4096,
            9000,
            4,
            Some("vision file"),
            "--host=0.0.0.0 -m injected --mmproj bad --ctx-size 512",
            None,
            None,
            false,
        )
        .unwrap();
        assert!(!args
            .iter()
            .any(|a| ["injected", "bad", "0.0.0.0", "-c", "--mmproj"].contains(&a.as_str())));
        assert_eq!(args.iter().filter(|a| *a == "--ctx-size").count(), 1);
        assert!(args.iter().any(|s| s == "/tmp/my model"));
    }
}
