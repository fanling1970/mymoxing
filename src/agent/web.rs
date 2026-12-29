use super::{err, Reply};
use reqwest::{blocking::Client, Url};
use scraper::{Html, Selector};
use serde_json::json;
use std::{
    io::Read,
    path::PathBuf,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn get(url: Url) -> Result<(String, String), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("仅支持 HTTP 或 HTTPS".into());
    }
    let response = Client::builder()
        .timeout(Duration::from_secs(25))
        .user_agent("Mozilla/5.0 (compatible; mymoxing/1.0)")
        .build()
        .map_err(err)?
        .get(url)
        .send()
        .map_err(err)?
        .error_for_status()
        .map_err(err)?;
    let mime = response
        .headers()
        .get("content-type")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("")
        .to_lowercase();
    let mut data = Vec::new();
    response
        .take(4_000_000)
        .read_to_end(&mut data)
        .map_err(err)?;
    Ok((mime, String::from_utf8_lossy(&data).into_owned()))
}
// 把 HTML 变成纯文字：优先取正文区域，去掉脚本、样式里的内容
fn text_of(html: &str) -> String {
    let doc = Html::parse_document(html);
    let root = doc
        .select(&Selector::parse("main,article").unwrap())
        .next()
        .or_else(|| doc.select(&Selector::parse("body").unwrap()).next())
        .unwrap_or(doc.root_element());
    root.descendants()
        .filter_map(|n| {
            let t = n.value().as_text()?;
            if n.ancestors()
                .filter_map(|p| p.value().as_element())
                .any(|e| matches!(e.name(), "script" | "style" | "noscript"))
            {
                return None;
            }
            let s = t.trim();
            (!s.is_empty()).then_some(s)
        })
        .collect::<Vec<_>>()
        .join("\n")
}
pub(super) fn fetch(url: &str) -> Reply {
    let (mime, data) = get(Url::parse(url).map_err(err)?)?;
    let content = if mime.contains("html") {
        text_of(&data)
    } else {
        data
    };
    Ok(json!(content.chars().take(60000).collect::<String>()))
}
// 本机的 Edge / Chrome（用来跑脚本渲染页面）
fn browser() -> Option<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    #[cfg(windows)]
    {
        for base in [
            std::env::var_os("ProgramFiles(x86)"),
            std::env::var_os("ProgramFiles"),
            std::env::var_os("LOCALAPPDATA"),
        ]
        .into_iter()
        .flatten()
        {
            let base = PathBuf::from(base);
            found.push(base.join("Microsoft/Edge/Application/msedge.exe"));
            found.push(base.join("Google/Chrome/Application/chrome.exe"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        found.push("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".into());
        found.push("/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge".into());
        found.push("/Applications/Chromium.app/Contents/MacOS/Chromium".into());
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        for p in [
            "/usr/bin/google-chrome",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/usr/bin/microsoft-edge",
        ] {
            found.push(p.into());
        }
    }
    found.into_iter().find(|p| p.is_file())
}
// 后台浏览器：无界面打开网页，等脚本跑完（最多 8 秒虚拟时间）再把 DOM 取回来
pub(super) fn browse(url: &str) -> Reply {
    let parsed = Url::parse(url).map_err(err)?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("仅支持 HTTP 或 HTTPS".into());
    }
    let Some(exe) = browser() else {
        // 机器上没有 Edge/Chrome：退回普通抓取，至少能给点内容
        return fetch(url);
    };
    let profile = tempfile::Builder::new()
        .prefix("mymoxing-browse-")
        .tempdir()
        .map_err(err)?;
    let mut child = Command::new(exe)
        .args([
            "--headless",
            "--disable-gpu",
            "--no-first-run",
            "--no-default-browser-check",
            "--virtual-time-budget=8000",
            "--window-size=1280,1600",
            "--user-data-dir",
        ])
        .arg(profile.path())
        .args(["--dump-dom", url])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("打不开浏览器：{e}"))?;
    let mut stdout = child.stdout.take().ok_or("浏览器没有输出")?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(8_000_000).read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });
    // 浏览器卡住时最多等 30 秒，超时就杀掉，别让对话一直转圈
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }
    let html = reader.join().unwrap_or_default();
    drop(profile);
    if html.trim().is_empty() {
        return fetch(url);
    }
    Ok(json!(text_of(&html).chars().take(60000).collect::<String>()))
}
pub(super) fn search(query: &str, engine: &str) -> Reply {
    if engine == "duckduckgo" {
        if let Ok(r) = duckduckgo(query) {
            return r;
        }
        return bing(query);
    }
    match bing(query) {
        Ok(r) => r,
        Err(e) => duckduckgo(query).map_err(|_| e),
    }
}
fn bing(query: &str) -> Reply {
    let url = Url::parse_with_params(
        "https://www.bing.com/search",
        &[("format", "rss"), ("count", "10"), ("q", query)],
    )
    .map_err(err)?;
    if let Ok((_, rss)) = get(url) {
        let mut reader = quick_xml::Reader::from_str(&rss);
        use quick_xml::events::Event;
        let mut in_item = false;
        let mut field = false;
        let mut parts = Vec::new();
        loop {
            match reader.read_event() {
                Ok(Event::Start(e)) => match e.name().as_ref() {
                    b"item" => in_item = true,
                    b"title" | b"link" | b"description" => field = in_item,
                    _ => {}
                },
                Ok(Event::Text(t)) if field => parts.push(t.decode().map_err(err)?.into_owned()),
                Ok(Event::CData(t)) if field => parts.push(t.decode().map_err(err)?.into_owned()),
                Ok(Event::End(e)) => {
                    field = false;
                    if e.name().as_ref() == b"item" {
                        in_item = false;
                        parts.push(String::new());
                    }
                }
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
        }
        if !parts.is_empty() {
            return Ok(json!(parts.join("\n")));
        }
    }
    duckduckgo(query)
}
fn duckduckgo(query: &str) -> Reply {
    let url = Url::parse_with_params("https://html.duckduckgo.com/html/", &[("q", query)])
        .map_err(err)?;
    let (_, html) = get(url)?;
    let doc = Html::parse_document(&html);
    let title = Selector::parse(".result__a").unwrap();
    let snippet = Selector::parse(".result__snippet").unwrap();
    let results = doc
        .select(&Selector::parse(".result").unwrap())
        .filter_map(|entry| {
            let link = entry.select(&title).next()?;
            let href = Url::parse("https://duckduckgo.com")
                .ok()?
                .join(link.attr("href")?)
                .ok()?;
            let url = href
                .query_pairs()
                .find(|(k, _)| k == "uddg")
                .map(|(_, v)| v.into_owned())
                .unwrap_or_else(|| href.to_string());
            Some(format!(
                "{}\n{url}\n{}",
                link.text().collect::<String>(),
                entry
                    .select(&snippet)
                    .next()
                    .map(|n| n.text().collect::<String>())
                    .unwrap_or_default()
            ))
        })
        .take(10)
        .collect::<Vec<_>>();
    if results.is_empty() {
        return Err("搜索服务未返回结果".into());
    }
    Ok(json!(results.join("\n\n")))
}
