# mymoxing

mymoxing 是一个本地大模型桌面启动器（Tauri 2 + 原生 JS 前端）。它不自己实现推理，而是帮你把
[llama.cpp](https://github.com/ggml-org/llama.cpp)（文字对话）和
[stable-diffusion.cpp](https://github.com/leejet/stable-diffusion.cpp)（画图 / 视频）跑起来：
检测本机显卡和内存、估算模型放不放得下、下载 GGUF 模型、按硬件自动生成启动参数、在软件里直接对话。

这是本机自用的独立项目，与任何商业发行版无关，也没有账号、会员、支付或在线更新功能。

## 功能

- 硬件检测：显存 / 内存 / 磁盘容量，给出每个模型「能全部放进显卡 / 放进内存 / 需要换页」的判断
- 模型下载：从 HuggingFace 官方源或你在设置里填的镜像站下载 GGUF（支持断点续传、分卷、看图组件）
- 本地导入：选择已有的 `.gguf` 文件（分卷选第一卷；同目录的 `mmproj` 自动识别为看图组件）
- 运行与对话：自动生成 llama-server 启动参数，流式对话、代码高亮、预览
- Agent：在指定工作文件夹里读写文件、跑命令、查网页
- 画图 / 视频：stable-diffusion.cpp 本地生成，支持 LoRA
- 多语言界面（简体 / 繁体 / English / 日本語 / 한국어）

## 构建

需要 Rust（stable）、Node 不是必需的（前端是纯静态文件，没有 package.json），以及 Tauri 2 的
Windows 依赖（MSVC 工具链 + WebView2）。

```bash
cargo tauri build --bundles nsis
```

仓库自带 GitHub Actions 工作流 [.github/workflows/build.yml](.github/workflows/build.yml)：
推送到 `main` 后会在 `windows-latest` 上构建 NSIS 安装包，产物名为 `mymoxing-windows-nsis`
（同时在 `target/release/bundle` 下生成 `mymoxing_1.0.0_x64-setup.exe`）。

没有本地 Rust 环境时，直接推送让 CI 构建即可。

## 数据目录

| 内容 | 位置 |
| --- | --- |
| 设置、模型索引、对话记录等 | `%APPDATA%\local.mymoxing`（由 `identifier` 决定） |
| 默认模型目录 | 数据目录下的 `models`，可在设置里改到别的磁盘 |
| 画图 / 视频作品 | 默认 `图片\mymoxing`，可在设置里改 |

> 数据目录随 `identifier` 变化：`local.mymoxing`。以前用其它标识符运行过的话，数据不会自动迁移，
> 旧目录也不会被删除，需要的话手动把 `settings.json`、`model_index.json` 等复制过来。

便携模式：在可执行文件同目录放一个 `mymoxing.txt`（或同名目录），或建一个 `mymoxingData` 目录，
数据就写到 exe 旁边的 `mymoxingData` 里。调试时也可以用环境变量 `MYMOXING_DATA_DIR` 指定数据目录。

## 首次使用要自己准备的东西

1. **推理引擎**：在「设置 → 推理引擎」点「一键安装」（从 llama.cpp 官方 Releases 下载对应显卡的包），
   或点「用已有的 llama.cpp」指向本机已有的 `llama-server`。
2. **模型**：任一 GGUF 模型。可以在「模型」页搜索下载，或「导入本地 GGUF」。
3. 画图 / 视频还要另外装 stable-diffusion.cpp 引擎和对应的 safetensors 模型（在「画图」页里操作）。

模型、对话和生成结果都只保存在本机，不上传。

## 目录结构

```
src/            Rust 后端（Tauri 命令、引擎管理、模型下载、媒体生成、Agent）
frontend/       纯静态前端（index.html + 若干 .js/.css，无需打包）
assets/         内置模型目录与硬件探测脚本
icons/          应用图标（png / ico / icns）
tests/          桌面端集成测试（真实 WebView + IPC）
tauri.conf.json Tauri 配置（productName / identifier / 窗口 / 打包）
```

## 关于第三方链接

软件里保留的第三方地址只有这些开源项目自己的下载与搜索页：llama.cpp 与 stable-diffusion.cpp 的
GitHub Releases、HuggingFace 与 hf-mirror、网页搜索（Bing / DuckDuckGo），以及你自己配置的
第三方 API 预设。设置页和页脚里的「访问官网」是占位链接 `https://example.com`。
