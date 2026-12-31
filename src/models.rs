mod gguf;
mod hub;
pub(crate) mod routes;
use crate::{Ctx, Reply};
use serde_json::{json, Map, Value};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

const GIB: u64 = 1 << 30;
fn argument<'a>(a: &'a Value, key: &str) -> Result<&'a str, String> {
    a[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("缺少参数 {key}"))
}
fn index(ctx: &Ctx) -> Reply {
    ctx.read("model_index", json!({}))
}
fn update(ctx: &Ctx, op: impl FnOnce(&mut Value) -> Result<(), String>) -> Result<(), String> {
    ctx.update("model_index", json!({}), op).map(|_| ())
}
fn base(ctx: &Ctx) -> Result<PathBuf, String> {
    Ok(ctx.settings()?["models_dir"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| ctx.root.join("models")))
}
struct Capacity {
    ram: u64,
    gpu: u64,
}
impl Capacity {
    fn read(ctx: &Ctx) -> Result<Self, String> {
        let s = ctx.settings()?;
        let mut sys = sysinfo::System::new();
        sys.refresh_memory();
        let gpu = if s["engine_cpu"] == true {
            0
        } else {
            crate::hardware::capacity_gpu(ctx)
        };
        let mut ram = crate::hardware::available_ram(&sys).saturating_sub(GIB);
        if crate::hardware::gpu_memory_is_shared(ctx) {
            ram = ram.saturating_sub(gpu)
        }
        Ok(Self { ram, gpu })
    }
    fn plan(&self, size: u64, ctx: u64) -> Value {
        let kv = ctx.saturating_mul(128 * 1024);
        let gpu = size.min(self.gpu.saturating_sub(kv.saturating_add(GIB / 2)));
        let ram = (size - gpu).min(self.ram.saturating_sub(if gpu == 0 { kv } else { 0 }));
        let disk = size - gpu - ram;
        let (tier, label) = if disk > 0 {
            ("slow", "需要磁盘换页")
        } else if gpu == size {
            ("fast", "显存可容纳")
        } else {
            ("ok", "内存可容纳")
        };
        let seconds = (gpu as f64 / 180. + ram as f64 / 24. + disk as f64 / 0.3) / GIB as f64;
        json!({"tier":tier,"tier_label":label,"summary":format!("按可用内存估算。{label}。"),"ctx":ctx,"kv_bytes":kv,
               "gpu_bytes":gpu,"ram_bytes":ram,"disk_bytes":disk,"gpu_note":"按可用显存容量估算","ram_note":"预留系统和缓存空间","disk_note":"超出容量时按需读取","est_tps":1./seconds.max(0.01)})
    }
}
// 文件没变（大小 + 修改时间一致）就用索引里缓存的描述，不再打开 GGUF 文件头；
// 只有文件真的变了才重新解析元数据（启动时的扫描因此不再逐个读文件）
fn sig(path: &Path) -> Option<Value> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    Some(json!({"size": meta.len(), "mtime": mtime}))
}
fn same_sig(row: &Value, path: &Path) -> bool {
    let Some(now) = sig(path) else {
        return false;
    };
    row["sig"]["size"] == now["size"] && row["sig"]["mtime"] == now["mtime"]
}
fn cached(row: &Value) -> Option<Value> {
    row["cached"].is_object().then(|| row["cached"].clone())
}
fn describe_row(row: &Value, path: &Path) -> Result<Value, String> {
    if same_sig(row, path) {
        if let Some(mut hit) = cached(row) {
            // 看图组件可能是后来才放进同一文件夹的：这里只看一眼目录，不读文件头
            if hit["mmproj"].is_null() {
                if let Some(projector) = gguf::auto_projector(path) {
                    hit["mmproj"] = json!(projector);
                }
            }
            return Ok(hit);
        }
    }
    gguf::describe(
        path,
        row["imported"].as_bool().unwrap_or(true),
        &row["repo"],
        &row["mmproj"],
    )
}
fn with_plan(mut m: Value, cap: &Capacity, n: u64) -> Value {
    let max = m["info"]["ctx_max"].as_u64().unwrap_or(0);
    // 自动（0）按官方的来：32768
    let context = if n == 0 { 32768 } else { n };
    let context = if max > 0 { context.min(max) } else { context };
    m["plan"] = cap.plan(m["info"]["total_bytes"].as_u64().unwrap_or(0), context);
    m
}
fn get_model(row: &Value, p: &Path, cap: &Capacity, n: u64) -> Reply {
    Ok(with_plan(describe_row(row, p)?, cap, n))
}
// 设置里的模型目录换了以后，旧目录里的模型不能继续出现在列表里
fn under(base: &Path, path: &Path) -> bool {
    let norm = |p: &Path| p.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    let dir = norm(base);
    let dir = dir.trim_end_matches('\\');
    let file = norm(path);
    file == dir || file.starts_with(&format!("{dir}\\"))
}
pub fn lookup(ctx: &Ctx, path: &str) -> Reply {
    get_model(
        &index(ctx)?[path],
        Path::new(path),
        &Capacity::read(ctx)?,
        0,
    )
}
fn register(
    ctx: &Ctx,
    p: &Path,
    imported: bool,
    repo: Value,
    projector: Option<&Path>,
    manual: bool,
) -> Reply {
    let path = fs::canonicalize(p).map_err(|e| e.to_string())?;
    if gguf::is_projector(&path) {
        return Err("请选择主模型 GGUF 文件".into());
    }
    let path = gguf::shards(&path).map_err(|e| e.to_string())?.remove(0);
    let key = path.to_str().ok_or("模型路径不是 UTF-8")?;
    let mut row = json!({"imported":imported,"repo":repo});
    // 手动导入的模型可能在模型目录外面：列表照样显示（否则「导入」看起来什么都没发生）
    if manual {
        row["manual"] = json!(true);
    }
    let cap = Capacity::read(ctx)?;
    let mut result = Value::Null;
    update(ctx, |rows| {
        if !rows[key].is_null() {
            row = rows[key].clone()
        }
        if let Some(file) = projector {
            row["mmproj"] = json!(file);
            row["owned_projector"] = json!(file);
        }
        let m = gguf::describe(
            &path,
            row["imported"].as_bool().unwrap_or(true),
            &row["repo"],
            &row["mmproj"],
        )?;
        // 描述和文件签名一起存进索引：下次列表直接复用，不再读文件头
        row["sig"] = sig(&path).unwrap_or(Value::Null);
        row["cached"] = m.clone();
        result = with_plan(m, &cap, 0);
        rows[key] = row;
        Ok(())
    })?;
    Ok(result)
}
fn list(ctx: &Ctx) -> Reply {
    let rows = index(ctx)?;
    let cap = Capacity::read(ctx)?;
    let dir = base(ctx)?;
    let base = fs::canonicalize(&dir).unwrap_or(dir);
    let mut out = Vec::new();
    // 列表过程中补写回索引的（大小/修改时间变了、缓存对不上）描述
    let mut fresh: Vec<(String, Value, Value)> = Vec::new();
    if let Some(obj) = rows.as_object() {
        for (p, r) in obj {
            let path = Path::new(p);
            let visible = under(&base, path) || r["manual"] == true;
            if !visible || !path.is_file() {
                continue;
            }
            let m = describe_row(r, path)?;
            if !same_sig(r, path) {
                if let Some(now) = sig(path) {
                    fresh.push((p.clone(), now, m.clone()));
                }
            }
            out.push(with_plan(m, &cap, 0));
        }
    }
    if !fresh.is_empty() {
        update(ctx, |rows| {
            for (key, now, m) in fresh {
                let row = &mut rows[key];
                if row.is_null() {
                    continue;
                }
                row["sig"] = now;
                row["cached"] = m;
            }
            Ok(())
        })?;
    }
    Ok(json!(out))
}

// 设置里的模型目录自动扫一遍：普通 GGUF（跳过分片后面的和看图组件）自动登记，
// 不用每次手动「导入本地 GGUF」。
// 目录 mtime 没变就不再 read_dir：直接用上次记下的文件清单（只有 stat，没有递归列目录）
fn dir_mtime(dir: &Path) -> u64 {
    fs::metadata(dir)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
fn walk_cached(
    dir: &Path,
    depth: usize,
    known: &Value,
    files_out: &mut Vec<PathBuf>,
    dirs_out: &mut Map<String, Value>,
) {
    let key = dir.to_string_lossy().to_string();
    let mtime = dir_mtime(dir);
    let hit = known
        .get(key.as_str())
        .and_then(Value::as_object)
        .filter(|entry| entry.get("mtime").and_then(Value::as_u64) == Some(mtime));
    if let Some(entry) = hit {
        if let Some(list) = entry["files"].as_array() {
            for file in list {
                if let Some(path) = file.as_str() {
                    files_out.push(PathBuf::from(path));
                }
            }
        }
        if let Some(list) = entry["subdirs"].as_array() {
            for sub in list {
                if let Some(path) = sub.as_str() {
                    walk_cached(Path::new(path), depth.saturating_sub(1), known, files_out, dirs_out);
                }
            }
        }
        dirs_out.insert(key, Value::Object(entry.clone()));
        return;
    }
    let mut files: Vec<String> = Vec::new();
    let mut subdirs: Vec<String> = Vec::new();
    if let Ok(read) = fs::read_dir(dir) {
        for entry in read.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => {
                    // Strata 自己的模型目录不按普通 GGUF 登记（那些文件只有 Strata 引擎认）
                    let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                    if depth == 0 || name == "strata" || name.starts_with("strata-") {
                        continue;
                    }
                    subdirs.push(path.to_string_lossy().to_string());
                }
                Ok(_) => {
                    let is_gguf = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("gguf"));
                    if is_gguf {
                        files.push(path.to_string_lossy().to_string());
                    }
                }
                Err(_) => (),
            }
        }
    }
    subdirs.sort();
    for sub in &subdirs {
        walk_cached(Path::new(sub), depth.saturating_sub(1), known, files_out, dirs_out);
    }
    files.sort();
    files_out.extend(files.iter().map(PathBuf::from));
    dirs_out.insert(
        key,
        json!({"mtime": mtime, "files": files, "subdirs": subdirs}),
    );
}
fn scan(ctx: &Ctx) -> Reply {
    let dir = base(ctx)?;
    // 上一次扫描记下的目录树：根目录变了（用户换了模型目录）就整份作废
    let text = dir.to_string_lossy().to_string();
    let saved = ctx.read("scan_dirs", json!({}))?;
    let known = if saved["dir"].as_str() == Some(text.as_str()) {
        saved["dirs"].clone()
    } else {
        json!({})
    };
    let mut files = Vec::new();
    let mut dirs = Map::new();
    walk_cached(&dir, 3, &known, &mut files, &mut dirs);
    let _ = ctx.write("scan_dirs", &json!({"dir": &text, "dirs": dirs}));
    files.sort();
    let base = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
    let rows = index(ctx)?;
    let mut found = 0usize;
    let mut keep: HashSet<String> = HashSet::new();
    let mut updates: Vec<(String, Value)> = Vec::new();
    for path in files {
        if gguf::is_projector(&path) {
            continue;
        }
        // 分片只登记第一片（gguf::shards 会把整组分片算进去）
        if gguf::shards(&path).map(|list| list.first() != Some(&path)).unwrap_or(true) {
            continue;
        }
        let Ok(path) = fs::canonicalize(&path) else {
            continue;
        };
        let Some(key) = path.to_str().map(str::to_string) else {
            continue;
        };
        keep.insert(key.clone());
        let row = rows
            .get(key.as_str())
            .filter(|r| !r.is_null())
            .cloned()
            .unwrap_or_else(|| json!({"imported":true,"repo":Value::Null}));
        // 已经登记过、文件也没变（大小 + 修改时间）：跳过 GGUF 文件头解析
        if same_sig(&row, &path) && cached(&row).is_some() {
            found += 1;
            continue;
        }
        let Ok(m) = gguf::describe(
            &path,
            row["imported"].as_bool().unwrap_or(true),
            &row["repo"],
            &row["mmproj"],
        ) else {
            continue;
        };
        let mut row = row;
        row["sig"] = sig(&path).unwrap_or(Value::Null);
        row["cached"] = m;
        updates.push((key, row));
        found += 1;
    }
    // 一次写入索引：新增/更新的条目；同时清掉不在当前模型目录里的旧条目
    // （设置里改了模型目录以后，旧目录的模型不能再跟着显示）
    update(ctx, |rows| {
        let obj = rows.as_object_mut().ok_or("模型索引损坏")?;
        for (key, row) in updates {
            obj.insert(key, row);
        }
        obj.retain(|key, row| {
            row["manual"] == true || (keep.contains(key) && under(&base, Path::new(key)))
        });
        Ok(())
    })?;
    Ok(json!({"dir": dir, "models": found}))
}
pub fn forget_moved(ctx: &Ctx, old_path: &Path) -> Result<(), String> {
    let Some(key) = old_path.to_str() else {
        return Ok(());
    };
    let rows = index(ctx)?;
    if rows.get(key).is_some() {
        update(ctx, |rows| {
            rows.as_object_mut().ok_or("模型索引损坏")?.remove(key);
            Ok(())
        })?
    }
    Ok(())
}
fn restore_vision(ctx: &Ctx, a: &Value) -> Reply {
    let key = argument(a, "path")?;
    if index(ctx)?[key].is_null() {
        return Err("模型未登记".into());
    }
    ctx.update("safe_levels", json!({}), |levels| {
        if levels[key].as_u64().unwrap_or(0) >= 4 {
            levels[key] = json!(3)
        }
        Ok(())
    })?;
    Ok(Value::Null)
}
fn remove(ctx: &Ctx, a: &Value) -> Reply {
    let key = argument(a, "path")?;
    update(ctx, |rows| {
        let row = &rows[key];
        if row.is_null() {
            return Err("模型未登记".into());
        }
        if a["deleteFiles"] == true && row["imported"] == false {
            let mut files = gguf::shards(Path::new(key)).map_err(|e| e.to_string())?;
            if let Some(projector) = row["owned_projector"].as_str() {
                files.push(PathBuf::from(projector));
            }
            for p in files {
                match fs::remove_file(&p) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
                    _ => (),
                }
            }
        }
        rows.as_object_mut().ok_or("模型索引损坏")?.remove(key);
        Ok(())
    })?;
    Ok(Value::Null)
}
/// 每种量化类型的每权重比特数（bpw）。按 Unsloth 官方实测数据校准
/// （Gemma 3 27B 各量化的文件大小换算，见 unsloth.ai 文档），取值略偏高，
/// 显存估算宁可保守一点。UD-（Unsloth 动态量化）敏感层保持高精度，比同级标准量化略大
fn quant_bpw(q: &str) -> f64 {
    let base = match q.trim_start_matches("UD-") {
        "F32" => 32.0,
        "F16" | "BF16" => 16.0,
        "Q8_0" | "Q8" => 8.5,
        "Q6_K" => 6.5,
        "Q5_K_XL" => 5.6,
        "Q5_K_M" | "Q5_K_S" | "Q5_0" | "Q5_1" => 5.5,
        "Q4_K_XL" | "Q4_K_M" => 4.8,
        "IQ4_XS" => 4.7,
        "Q4_K_S" | "Q4_0" | "Q4_1" => 4.6,
        "IQ3_XXS" => 3.1,
        "Q3_K_XL" => 3.8,
        "Q3_K_L" | "Q3_K_M" => 3.7,
        "Q3_K_S" => 3.4,
        "IQ2_M" => 2.8,
        "Q2_K_XL" => 3.0,
        "Q2_K" | "Q2_K_S" => 2.8,
        "IQ2_XS" | "IQ2_XXS" => 2.3,
        "IQ1_S" | "IQ1_M" | "TQ1_0" => 1.9,
        _ => 4.8,
    };
    if q.starts_with("UD-") { base + 0.2 } else { base }
}
pub fn catalog(ctx: &Ctx) -> Reply {
    let src: Value =
        serde_json::from_str(include_str!("../assets/catalog.json")).map_err(|e| e.to_string())?;
    let rows = index(ctx)?;
    let cap = Capacity::read(ctx)?;
    let mut out = Vec::new();
    for m in src["models"].as_array().ok_or("模型目录损坏")? {
        let mut best = None;
        for q in m["quants"].as_array().ok_or("量化列表损坏")? {
            let q = q.as_str().ok_or("量化名称无效")?;
            let bits = quant_bpw(q);
            let gb = m["size_gb"][q]
                .as_f64()
                .unwrap_or(m["params_b"].as_f64().unwrap_or(1.) * bits / 8.);
            let size = (gb * GIB as f64) as u64;
            let p = cap.plan(size, 8192);
            let quality = if bits <= 6. {
                bits
            } else {
                6. - (bits - 6.) * 0.1
            };
            let score = if size <= cap.gpu.saturating_sub(GIB) {
                300. + quality
            } else if size <= cap.ram + cap.gpu.saturating_sub(GIB) {
                200. + quality
            } else {
                100. - gb
            };
            if best.as_ref().is_none_or(|(s, _)| score > *s) {
                best = Some((score, json!({"model":m,"quant":q,"bytes":size,"plan":p})))
            }
        }
        if let Some((score, rec)) = best {
            let installed = rows
                .as_object()
                .and_then(|o| {
                    o.iter()
                        .find(|(p, r)| r["repo"] == m["repo"] && Path::new(p).is_file())
                })
                .map(|(p, _)| p);
            out.push((score, json!({"rec":rec,"installed_path":installed})))
        }
    }
    out.sort_by(|a, b| b.0.total_cmp(&a.0));
    Ok(json!(out.into_iter().map(|(_, v)| v).collect::<Vec<_>>()))
}
fn preview(ctx: &Ctx, a: &Value) -> Reply {
    let path = argument(a, "path")?;
    let m = get_model(
        &index(ctx)?[path],
        Path::new(path),
        &Capacity::read(ctx)?,
        a["ctx"].as_u64().unwrap_or(0),
    )?;
    let s = ctx.settings()?;
    let custom = ctx.read("custom_args", json!({}))?;
    let args = custom[path].as_str().unwrap_or("");
    let level = ctx.read("safe_levels", json!({}))?[path]
        .as_u64()
        .unwrap_or(0);
    let port = s["port"].as_u64().unwrap_or(8686) as u16;
    let (ngl, cpu_moe) = {
        let info = &m["info"];
        crate::engine::offload(
            info["total_bytes"].as_u64().unwrap_or(0),
            info["block_count"].as_u64().unwrap_or(0),
            info["expert_count"].as_u64().unwrap_or(0),
            crate::hardware::total_gpu_vram(ctx),
        )
    };
    let mut launch = crate::engine::launch_args(
        &s,
        path,
        m["plan"]["ctx"].as_u64().unwrap_or(32768),
        port,
        level,
        m["mmproj"].as_str().filter(|_| a["vision"] != false),
        args,
        ngl,
        cpu_moe,
        m["info"]["expert_count"].as_u64().unwrap_or(0) > 0,
    )?;
    let mut editable = Vec::new();
    let mut tokens = launch.iter();
    while let Some(token) = tokens.next() {
        if matches!(
            token.as_str(),
            "-m" | "--model" | "--mmproj" | "--host" | "--port"
        ) {
            tokens.next();
        } else {
            editable.push(token.as_str());
        }
    }
    let editable_args = shell_words::join(editable);
    launch.insert(0, "llama-server".into());
    // 显示用：和官方命令一样，路径不加引号（只有含空格的才加）
    let cmd = launch
        .iter()
        .map(|t| {
            if t.chars().any(|c| c.is_whitespace() || c == '"' || c == '\'') {
                format!("'{t}'")
            } else {
                t.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    Ok(
        json!({"model":m,"plan":m["plan"],"command":cmd,"custom_args":args,"editable_args":editable_args}),
    )
}
fn pick_projector(ctx: &Ctx, a: &Value) -> Reply {
    let key = argument(a, "path")?;
    let Some(p) = rfd::FileDialog::new()
        .add_filter("GGUF", &["gguf"])
        .pick_file()
    else {
        return Ok(Value::Null);
    };
    gguf::metadata(&p).map_err(|e| e.to_string())?;
    update(ctx, |rows| {
        if rows[key].is_null() {
            return Err("模型未登记".into());
        }
        rows[key]["mmproj"] = json!(p);
        // 看图组件换了：缓存的描述作废，下次列表重新解析
        rows[key]["sig"] = Value::Null;
        rows[key]["cached"] = Value::Null;
        Ok(())
    })?;
    Ok(json!(p))
}
pub(crate) fn fetch_files(
    ctx: &Ctx,
    repo: &str,
    files: &[Value],
    dir: &Path,
    id: &str,
    cancel: &std::sync::atomic::AtomicBool,
    progress: impl Fn(Value),
) -> Result<Vec<PathBuf>, String> {
    hub::fetch_files(ctx, repo, files, dir, id, cancel, progress)
}
// 用户自己的 .strata 模型文件（模型目录里、Strata 数据目录之外的）：
// Strata 运行页的「用自己的模型文件」列表和下拉框用它。Strata 数据目录里的文件
// 按专用模型（strata|id）管理，不在这里重复列出
fn strata_local_files(ctx: &Ctx) -> Reply {
    let root = base(ctx)?;
    let mut out = Vec::new();
    fn walk(dir: &Path, depth: u32, out: &mut Vec<Value>) {
        let Ok(read) = fs::read_dir(dir) else { return };
        let mut subdirs = Vec::new();
        for entry in read.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => {
                    let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                    if name == "strata" || name.starts_with("strata-") {
                        continue;
                    }
                    if depth > 0 {
                        subdirs.push(path);
                    }
                }
                Ok(_) => {
                    let is_strata = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("strata"));
                    if is_strata {
                        let bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                        out.push(json!({
                            "path": path.to_string_lossy(),
                            "name": path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                            "bytes": bytes,
                        }));
                    }
                }
                Err(_) => (),
            }
        }
        for sub in subdirs {
            walk(&sub, depth.saturating_sub(1), out);
        }
    }
    walk(&root, 3, &mut out);
    out.sort_by(|a, b| a["path"].as_str().unwrap_or("").cmp(b["path"].as_str().unwrap_or("")));
    Ok(json!(out))
}
pub fn handle(cmd: &str, a: &Value, ctx: &Ctx, app: &tauri::AppHandle) -> Option<Reply> {
    Some(match cmd {
        "get_catalog" => catalog(ctx),
        "list_local" => list(ctx),
        "scan_models" => scan(ctx),
        "remove_local" => remove(ctx, a),
        "strata_local_files" => strata_local_files(ctx),
        "pick_gguf" => Ok(json!(rfd::FileDialog::new()
            .add_filter("GGUF", &["gguf"])
            .pick_file())),
        "pick_strata_file" => Ok(json!(rfd::FileDialog::new()
            .add_filter("Strata 模型", &["strata", "gguf"])
            .pick_file())),
        "import_path" => {
            argument(a, "path").and_then(|p| register(ctx, Path::new(p), true, Value::Null, None, true))
        }
        "plan_model" => preview(ctx, a),
        "pick_mmproj_file" => pick_projector(ctx, a),
        "restore_vision" => restore_vision(ctx, a),
        "repo_quants" | "search_hf" | "download_model" | "cancel_download" | "fetch_mmproj" => {
            hub::handle(cmd, a, ctx, app)
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn importing_and_removing_a_split_model_preserves_source_files() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::new(tmp.path().join("state")).unwrap();
        // 文件就放在设置里的模型目录：列表只显示当前目录里的模型
        ctx.write("settings", &json!({"models_dir": tmp.path()}))
            .unwrap();
        let mut fixture = b"GGUF".to_vec();
        fixture.extend(3u32.to_le_bytes());
        fixture.extend(0u64.to_le_bytes());
        fixture.extend(0u64.to_le_bytes());
        let first = tmp.path().join("model-Q4_K_M-00001-of-00002.gguf");
        let second = tmp.path().join("model-Q4_K_M-00002-of-00002.gguf");
        fs::write(&first, &fixture).unwrap();
        assert!(register(&ctx, &first, true, Value::Null, None, false).is_err());
        fs::write(&second, &fixture).unwrap();
        let model = register(&ctx, &second, true, Value::Null, None, false).unwrap();
        assert_eq!(model["info"]["total_bytes"], 48);
        assert_eq!(model["info"]["file_type"], "Q4_K_M");
        assert_eq!(list(&ctx).unwrap().as_array().unwrap().len(), 1);
        let args = json!({"path":model["path"],"ctx":2048,"deleteFiles":true});
        ctx.write(
            "custom_args",
            &json!({(model["path"].as_str().unwrap()):"--alias 'Model With Spaces'"}),
        )
        .unwrap();
        let preview = preview(&ctx, &args).unwrap();
        assert_eq!(preview["plan"]["ctx"], 2048);
        let editable = shell_words::split(preview["editable_args"].as_str().unwrap()).unwrap();
        assert!(editable.iter().any(|s| s == "Model With Spaces"));
        assert!(!editable.iter().any(|s| s == "-m" || s == "--port"));
        ctx.write("safe_levels", &json!({(model["path"].as_str().unwrap()):5}))
            .unwrap();
        restore_vision(&ctx, &args).unwrap();
        assert_eq!(
            ctx.read("safe_levels", Value::Null).unwrap()[model["path"].as_str().unwrap()],
            3
        );
        remove(&ctx, &args).unwrap();
        assert!(first.exists() && second.exists());
        assert_eq!(list(&ctx).unwrap(), json!([]));
        assert_eq!(catalog(&ctx).unwrap().as_array().unwrap().len(), 16);
    }

    #[test]
    fn models_outside_the_configured_folder_are_hidden_and_pruned() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::new(tmp.path().join("state")).unwrap();
        let mut fixture = b"GGUF".to_vec();
        fixture.extend(3u32.to_le_bytes());
        fixture.extend(0u64.to_le_bytes());
        fixture.extend(0u64.to_le_bytes());
        let current = tmp.path().join("current");
        fs::create_dir_all(&current).unwrap();
        let old = tmp.path().join("old").join("model-Q4_K_M.gguf");
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        fs::write(&old, &fixture).unwrap();
        ctx.write("settings", &json!({"models_dir": &current}))
            .unwrap();
        // 上一版索引里留下的旧目录模型：不显示
        register(&ctx, &old, true, Value::Null, None, false).unwrap();
        assert_eq!(list(&ctx).unwrap(), json!([]));
        // 扫描按当前目录重建索引：旧目录的条目被清掉
        assert_eq!(scan(&ctx).unwrap()["models"], 0);
        assert!(index(&ctx).unwrap().as_object().unwrap().is_empty());
        // 手动导入的模型允许放在目录外（「导入本地 GGUF」不能看起来没反应）
        register(&ctx, &old, true, Value::Null, None, true).unwrap();
        assert_eq!(list(&ctx).unwrap().as_array().unwrap().len(), 1);
    }

    #[test]
    fn scanning_reuses_the_cached_description_until_the_file_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::new(tmp.path().join("state")).unwrap();
        let mut fixture = b"GGUF".to_vec();
        fixture.extend(3u32.to_le_bytes());
        fixture.extend(0u64.to_le_bytes());
        fixture.extend(0u64.to_le_bytes());
        let file = tmp.path().join("model-Q4_K_M.gguf");
        fs::write(&file, &fixture).unwrap();
        ctx.write("settings", &json!({"models_dir": tmp.path()}))
            .unwrap();
        assert_eq!(scan(&ctx).unwrap()["models"], 1);
        // 文件没变：第二次扫描直接用索引里的缓存，不再解析文件头
        let key = fs::canonicalize(&file).unwrap().to_str().unwrap().to_string();
        update(&ctx, |rows| {
            rows[key.as_str()]["cached"]["name"] = json!("缓存里的名字");
            Ok(())
        })
        .unwrap();
        assert_eq!(scan(&ctx).unwrap()["models"], 1);
        assert_eq!(list(&ctx).unwrap()[0]["name"], "缓存里的名字");
    }
}
