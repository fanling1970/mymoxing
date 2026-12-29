// 本地知识库：把文档放进数据目录下的 knowledge 文件夹，对话里用「查知识库」按关键词找
use super::{err, files, Reply};
use serde_json::json;
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::UNIX_EPOCH,
};

const MAX_FILE: u64 = 8 * 1024 * 1024; // 单个文件最多 8 MiB
const MAX_FILES: usize = 400; // 最多看 400 个文件

// 提取过的文字按 修改时间 缓存，PDF/Word 不用每次都重新解析
static CACHE: LazyLock<Mutex<HashMap<PathBuf, (u64, String)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) fn dir(root: &Path) -> PathBuf {
    let d = root.join("knowledge");
    let _ = fs::create_dir_all(&d);
    d
}

fn text_of(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return None;
    }
    let stamp = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Some((s, text)) = CACHE.lock().unwrap().get(path) {
        if *s == stamp {
            return Some(text.clone());
        }
    }
    let text = files::document(path).unwrap_or_default();
    CACHE
        .lock()
        .unwrap()
        .insert(path.to_path_buf(), (stamp, text.clone()));
    Some(text)
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    if out.len() >= MAX_FILES {
        return;
    }
    let Ok(items) = fs::read_dir(dir) else {
        return;
    };
    let mut dirs = Vec::new();
    for item in items.flatten() {
        let name = item.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let path = item.path();
        if path.is_dir() {
            dirs.push(path);
        } else {
            out.push(path);
        }
        if out.len() >= MAX_FILES {
            return;
        }
    }
    for d in dirs {
        walk(&d, out);
    }
}

fn keywords(query: &str) -> Vec<String> {
    query
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | '，' | '、' | ';' | '；'))
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

pub(super) fn search(root: &Path, query: &str) -> Reply {
    let terms = keywords(query);
    if terms.is_empty() {
        return Err("请给几个要找的关键词".into());
    }
    let base = dir(root);
    let mut docs = Vec::new();
    walk(&base, &mut docs);
    docs.retain(|p| text_of(p).is_some_and(|t| !t.trim().is_empty()));
    if docs.is_empty() {
        return Ok(json!(
            "知识库还是空的：把文件放进设置页「知识库」里的文件夹，或者点「添加文档」加进来。"
        ));
    }
    let mut hits: Vec<(usize, String)> = Vec::new();
    for path in &docs {
        let Some(text) = text_of(path) else {
            continue;
        };
        let rel = path
            .strip_prefix(&base)
            .unwrap_or(path)
            .display()
            .to_string();
        for (i, line) in text.lines().enumerate() {
            let low = line.to_lowercase();
            let score = terms.iter().filter(|t| low.contains(t.as_str())).count();
            if score == 0 {
                continue;
            }
            let snippet = line.trim();
            if snippet.is_empty() {
                continue;
            }
            let snippet: String = snippet.chars().take(240).collect();
            hits.push((score, format!("{rel}:{}: {snippet}", i + 1)));
        }
    }
    if hits.is_empty() {
        return Ok(json!(format!(
            "知识库里没有找到「{query}」（已查找 {} 个文档）。",
            docs.len()
        )));
    }
    // 命中关键词多的排前面，同一行只留一次
    hits.sort_by(|a, b| b.0.cmp(&a.0));
    let mut seen = std::collections::HashSet::new();
    hits.retain(|(_, line)| seen.insert(line.clone()));
    let total = hits.len();
    let out: Vec<&str> = hits.iter().take(12).map(|(_, l)| l.as_str()).collect();
    Ok(json!(format!(
        "知识库里有 {total} 处相关（共 {} 个文档），下面是最相关的 {} 处：\n{}",
        docs.len(),
        out.len(),
        out.join("\n")
    )))
}

pub(super) fn info(root: &Path) -> Reply {
    let base = dir(root);
    let mut docs = Vec::new();
    walk(&base, &mut docs);
    Ok(json!({"dir":base,"count":docs.len()}))
}

// 选文件复制进知识库（同名的不覆盖，名字后面加序号）
pub(super) fn add(root: &Path) -> Reply {
    let picked = rfd::FileDialog::new()
        .add_filter(
            "文档",
            &[
                "txt", "md", "csv", "json", "log", "pdf", "docx", "pptx", "xlsx", "xls", "html",
            ],
        )
        .pick_files()
        .unwrap_or_default();
    let base = dir(root);
    let mut added = 0usize;
    for src in picked {
        let Some(name) = src.file_name() else {
            continue;
        };
        let mut dst = base.join(name);
        if dst.exists() {
            let stem = src
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "文档".into());
            let ext = src
                .extension()
                .map(|s| format!(".{}", s.to_string_lossy()))
                .unwrap_or_default();
            let mut n = 2;
            while dst.exists() {
                dst = base.join(format!("{stem} ({n}){ext}"));
                n += 1;
            }
        }
        if fs::copy(&src, &dst).is_ok() {
            added += 1;
        }
    }
    Ok(json!(added))
}

pub(super) fn open(root: &Path) -> Reply {
    open::that(dir(root)).map_err(err)?;
    Ok(json!(null))
}
