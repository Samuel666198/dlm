# dlm

一个 Windows 本地下载器：**多连接分段下载内核 + 命令行 + 原生桌面窗口 + 浏览器扩展**。

把大文件切成多段并行下载，支持断点续传、限速、配额、完成后动作；
浏览器里右键或点悬浮球就能把下载交给它，桌面窗口统一看进度。

**当前发布版：0.7.10** ——
[下载](https://github.com/Samuel666198/dlm/releases/latest) ·
[更新清单](https://raw.githubusercontent.com/Samuel666198/dlm/main/latest.json)
（内核 `0.1.0` / 扩展 `0.2.21`）

```
cargo build --release --bins
target/release/dlm.exe --url https://example.com/big.iso --out-dir D:/dl
```

## macOS 试用版

[下载 0.7.10（Apple 芯片 DMG）](https://github.com/Samuel666198/dlm/releases/download/v0.7.10/dlm-0.7.10-macos-arm64.dmg)

macOS 版本使用 DMG 安装和更新。打开 DMG，把 `DLM.app` 拖到窗口里的「应用程序」，再从应用程序文件夹启动。更新前先退出 DLM，用新版 DMG 里的 `DLM.app` 替换旧版。队列和设置保存在 `~/Library/Application Support/dlm`，下载文件默认保存在 `~/Downloads`，覆盖应用时会保留这些数据。

在 Mac 上构建需要 Rust stable 和 Xcode 命令行工具。脚本按本机架构生成 `dlm-<版本>-macos-<架构>.dmg`。后续 macOS 发版使用该 DMG。

```sh
packaging/build-macos.sh /绝对路径/输出目录
```

默认使用临时签名，供本机试用。对外发布时通过 `DLM_MACOS_SIGN_IDENTITY` 指定 Developer ID Application 签名身份，再将生成的 DMG 提交 Apple 公证并附加公证票据。

命令行程序在 `DLM.app/Contents/MacOS/dlm`。需要视频下载时可另外安装 `yt-dlp` 和 `ffmpeg`。首版支持分段续传、任务队列、Finder 定位和菜单栏入口。登录自启、剪贴板自动监视、完成后关机或休眠、Defender 扫描、应用自动更新和 MCP 自动安装暂缺。

浏览器扩展是可选组件。先将应用移到固定位置，再运行以下命令。其中 `chrome` 可替换为 `edge`。

```sh
app="/Applications/DLM.app"
"$app/Contents/Resources/install-browser-host.sh" chrome "$app"
```

宿主注册脚本需要 Python 3。打开浏览器的扩展管理页，启用开发者模式，加载 `DLM.app/Contents/Resources/extension`。从其他目录迁入「应用程序」后，重新注册宿主并从新路径加载扩展。以后在原路径替换 DLM 时，注册路径仍然有效，按需在浏览器中重新加载扩展。带登录 Cookie 的请求由独立下载进程处理，可在扩展内看进度。公开直链可直接进入桌面队列。

## 它由四部分组成

| 部分 | 可执行文件 | 做什么 |
|---|---|---|
| 下载内核 | `dlm.exe` | 分段下载引擎：多连接、断点续传、限速、配额、HLS、完成后动作。同时是完整 CLI |
| 桌面窗口 | `dlm-gui.exe` | 原生窗口（eframe/egui）+ 系统托盘 + 设置页 + 任务队列。**同时是扩展的后端** |
| 浏览器宿主 | `dlm-native-host.exe` | Native Messaging 宿主，把扩展的请求转给内核或队列 |
| 浏览器扩展 | `browser/extension/` | 右键菜单、页内悬浮球、媒体/文件嗅探、HLS 直链 |
| MCP 桥（**按需另装**） | `dlm-mcp.exe` | 把本地控制口包成 MCP 工具，给 Codex / Claude 之类的 Agent 用。**不在主包里**，单独下载 |

界面分三层，别混淆：`dlm-gui` 的 HTTP 服务是**产品接口**（扩展依赖它），不是"旧 Web UI 的残留"。
HTTP 只绑 `127.0.0.1`，所有路径都要 `?t=<token>`。

`dlm-mcp.exe` 单独下载是刻意的：不用 Agent 的人不必为一个用不上的 exe 买单，
而它**只通过 HTTP 跟 `dlm-gui` 说话**、不碰队列文件，所以不装它完全不影响其余功能
（设置页「Agent 接入」里那个复制按钮会自动置灰）。代价是两边版本可能不一致 ——
所以它启动先握一次手（`GET /api/agent/hello`），界面太旧会直接告诉你"请升级 dlm"。

## 核心能力

**下载**
- 多连接分段（默认 8，可配 1–32），按最大剩余段中点劈分
- 断点续传：断点文件是 `<目标>.dlm.json`。复用已写入的区间需要相同的强 ETag；无法确认文件一致时保留目标文件和断点，确认从头下载可使用 `--no-resume`。
- 桌面暂停：普通下载保存最后确认的区间后停止；视频下载停止 yt-dlp 进程树，保留工具的部分文件。
- 限速：全任务共享一个速率上限
- 配额：固定窗口内的字节预算，到量暂停、下窗续跑
- 校验：`--sha256` 完成后校验
- HLS：明文 m3u8 分片顺序下载并合并（不支持加密、DASH/DRM）
- 完成后动作：`open` / `run:<exe>` / `shutdown:<秒>`
- **代理**：`http://host:port` 或 `socks5://host:port`（必须带端口；空 = 直连），
  下载子进程与视频子进程都走它；本机回环（GUI 的 API）永远绕过
- **视频下载**（`--video`）：把地址交给外部 `yt-dlp`，先取标题与体积再下；
  落点名字钉死成队列认得的那个（没扩展名补 `.mp4`），下完桌面端能认领。
  **浏览器带来的 Cookie 会交给 yt-dlp**（B 站高清 / 抖音 / 小红书这类要登录的站点才下得动），
  以 Netscape cookies 临时文件的方式传入，用完立即删除；
  yt-dlp 的进度会写回队列，所以列表里有大小与百分比，右栏也能画曲线
- **网页不是文件**：响应是 `text/html` 而落点名字不像网页时直接拒绝并说明原因
  （`--allow-html` 是显式退路）；视频页 / BV 号 / 分享短链走 `--video` 才对

**浏览器**
- 右键「Download with dlm」
- 页内悬浮球：投递当前页、看进度、停止/继续
- 媒体与文件嗅探：自动识别页面里的 HLS 直链、音视频、附件
- 无 Cookie 的公开直链进队列，带 Cookie 的走直连
- **复制下载链接**（兜底）：链接列表每行、确认框、投递失败那一行都能复制
- 悬浮菜单显示**文件大小**（后台探测，只探看得见的前 8 条，失败显示「—」）
- 视频页投递时打「视频」标记，桌面端据此走 `--video`
- **队列任务显示整体进度条**：进桌面端的那单在插件里能看到
  「已加入队列 42% · 12.3 MB / 29.4 MB」（由宿主代问 `GET /api/tasks`，
  只在面板打开且确有队列任务时才查）
- 队列任务的操作是「打开」（把桌面端窗口叫到前台），不是「继续」——
  任务已经在跑，继续没有意义

**桌面**
- 原生窗口 + 托盘（关窗不退出，收进托盘继续跑）
- 任务队列、全局配额、分类筛选；外部下载（浏览器直连 / HLS）作为只读行并进列表，
  带「外部」标签、**不计入**任何计数
- 详情右栏：分块进度（缺口地图）、覆盖整个下载的速度曲线、平均速度与用时、
  落点与 URL 横向滚动、日志尾部
- 设置页：连接数、**同时下载的任务数**（1..=8，默认 2；设 1 就是排队一个个下，
  改完立刻生效）、每 host 上限、限速、代理、剪贴板监视、完成后动作
- 剪贴板监视：复制下载链接会弹提示（默认关）
- 批量：`F3` 快速添加支持多行链接与 **IDM 式区间通配**（`f[001-100].zip`，
  保留前导零；一行多处区间取笛卡尔积；单行上限 500 条，超限整行跳过并提示）
- **导出诊断日志**（设置 → 高级）：环境 / 设置（代理口令脱敏）/ 队列摘要 /
  最近任务日志 / 外部依赖 / 浏览器扩展状态 / 更新日志，写成一个文本文件，
  **不上传**、只留在本机
- 开机自启（可选）

## 退出码

| 码 | 含义 |
|---|---|
| `0` | 下载完成；`--help`/`--version`；`--no-start`（只登记、不发请求） |
| `1` | 跑到一个结论但**没下完**（退避到顶、校验不符、对端把体掐断、整份那一枪没拿全） |
| `2` | 参数档：边界形状校验失败，**且** clap 自己的用法错误 |
| `3` | `--max-bytes` 到量且没下完：断点保留，再跑一次会继续；任务在预算内下完仍退 0 |
| `4` | 桌面任务已暂停并完成收尾 |

## 常用选项

```
--url <URL>                     下载 URL（必填，仅 http/https）
--out-dir <DIR>                 输出目录（默认当前目录）
--out-name <NAME>               输出文件名（不给取 URL 末段）
--connections <N>               并发连接数（默认 8）
--max-speed <BYTES_PER_SEC>     速率上限（0 = 不限）
--max-bytes <BYTES>             本次最多新交付多少字节（到量即停并保留断点）
--cookie <COOKIE>               原样发送 Cookie
--cookie-stdin                  从 stdin 读 Cookie（避免出现在进程列表）
--referer <URL>                 原样发送 Referer
--user / --password             Basic 认证（仅 https）
--sha256 <HEX>                  完成后校验
--hls                           把 URL 当 HLS 播放列表
--proxy <URL>                   http://host:port 或 socks5://host:port（空 = 直连）
--video                         把 URL 交给外部 yt-dlp 下视频
--allow-html                    允许保存 text/html 响应（默认拒绝，避免把网页当文件）
--on-complete <ACTION>          open / run:<exe> / shutdown:<秒>
--no-resume                     无视断点，从头下载
--keep-state                    完成后保留断点文件
--quiet                         关掉逐拍进度行
--no-start                      只打摘要，不发请求
```

斜杠别名（`/d` `/p` `/f` `/n` `/a`）在进解析器之前就地替换成对应长选项，
所以必填性、值类型、报错文案两种写法完全一致。表以外的斜杠写法会直接报错。

## 版本号（两套，各自独立）

- **内核 / CLI / GUI**：`Cargo.toml` 的 `version`，当前 **0.1.0**。`dlm --version`、`User-Agent: dlm/<版本>` 与包名都用它。
- **浏览器扩展**：`browser/extension/manifest.json` 的 `version`，当前 **0.2.21**。Service Worker 文件名带版本号（`background-<version>.js`）—— 换版本时**必须同时改文件名**，否则浏览器的模块缓存会让旧 SW 继续跑。

两者**不要求相等**：扩展可以独立迭代，内核也可以独立发版。

## 构建

依赖 8 个 crate：内核侧 `clap` derive、`reqwest` blocking+rustls、`serde`、`serde_json`、
`anyhow`、`sha2`；原生外壳另加 `eframe 0.37`（glow + `default_fonts` + `clipboard`）与
`tray-icon 0.21`。两者都必须 `default-features = false`，否则会拉进 GTK/macOS 依赖。

`std::thread` 并发、每段一条阻塞连接、无 tokio。工具链由 `rust-toolchain.toml` 指定为本机 stable。Windows 打包使用 MSVC 工具链。

## 打包（Windows x64）

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File packaging/build-package.ps1
```

产物 `target/package/dlm-<version>-win-x64.zip`，内含三个 exe、`browser/extension`、
`install.ps1` / `uninstall.ps1`（用户级，不需要管理员）、`START-HERE.txt`、说明文档。

`dlm-mcp.exe` **不进主包**：它是第二个产物（同一个 Release 里单独一个附件，或
`dlm-mcp-<version>-win-x64.zip`），谁要用 Agent 谁才下。它要求 `dlm-gui` 支持
Agent 接口（`api >= 2`，即 0.6.0+），装错版本会在第一次调用时明确报出来。`dlm-mcp --version` 可直接查版本。

扩展仍需在浏览器开发者模式里"加载已解压"。详见 [`packaging/README.md`](packaging/README.md)。

## 测试与门禁

一条命令跑全部门禁：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\gates.ps1
```

```
cargo fmt --check                            # 退出码 0
cargo test --lib                             # 350 通过
cargo test --bins                            # 4 通过
cargo test --test integration                # 121 通过（真发 HTTP，对端是自己写的 node 服务器）
cargo clippy --all-targets -- -D warnings     # 退出码 0
node browser/test/check-extension-static.mjs  # 扩展版本/SW 文件名/两份后缀正则一致
```

**门禁数字是地板不是天花板**：只许增，不许删测试、不许改判据方向。

`tests/harness/probe-server.mjs` 是测试用的对端，能演：诚实头 + 掐断 body、限速、
不认 `Range`、只服务试探那一枪。

## 已知限制

不是"偷偷没做"，都是做过裁定并写进勘误的：

| 限制 | 说明 |
|---|---|
| 不处理 Ctrl-C | 承诺是"任意时刻被杀都能续"（实测成立），不含优雅收尾 |
| HLS 不可续传 | 失败保留已完成的半截文件，重来从头 |
| 进程被系统强制终止 | 从上一份安全断点继续，尚未记录的字节可能重新下载 |
| 队列不透传限速 | 配额与 `--max-speed` 是两件事 |
| HTTPS 用本机证书存储 | 不是随二进制分发的根 |
| 站点抓取不做 | 整站爬取是独立产品级功能 |
| 视频只走单条 URL | `--video` 不做播放列表（写死 `--no-playlist`） |
| 视频格式固定 | `bv*+ba/b` 合并成 mp4，还没有 `--video-format` 开关 |
| 视频只有整体进度 | 视频任务的进度来自 yt-dlp 的百分比，**没有分块信息**（右栏的缺口地图对它为空） |
| 批量不分文件类型 | 快速添加只按行收 `http(s)`，不判断落点是不是文件 |

## 依赖（可选）

- **yt-dlp**：只有 `--video` / 界面里勾「作为视频下载」时才需要。**不随包分发**
  （它更新很勤，随包等于把一个会过期的二进制焊进发布物）。查找顺序：
  `DLM_YTDLP` 环境变量 → `dlm.exe` 同目录 → `PATH`
- **ffmpeg**：yt-dlp 合并音视频（`bv*+ba`）时要它，在 `PATH` 里即可

两者都缺也不影响普通下载；视频任务会直接报 `[TOOL_MISSING]` 并说明怎么装。

## 浏览器扩展装在哪个目录（重要）

扩展固定从 **`%LOCALAPPDATA%\dlm\extension`** 加载，**不要**从安装目录
（如 `E:\Tool\dlm\browser\extension`）加载 —— 安装目录会被整包替换，
一旦那个目录消失，浏览器会把"已解压扩展"**从列表里直接移除**（不是禁用、不报错），
看起来就是"插件不见了"。

换版本后要在扩展管理页点一次「重新加载」；若列表里已经没有它，
点「加载解压缩的扩展」重新选上面那个目录 —— manifest 里有固定 `key`，
扩展 id 不变，不会丢设置。

## 文档

**完整索引见 [`docs/INDEX.md`](docs/INDEX.md)**；接手先读 [`docs/2026-11-11-交接-HANDOVER.md`](docs/2026-11-11-交接-HANDOVER.md)。

| 位置 | 是什么 |
|---|---|
| [`docs/INDEX.md`](docs/INDEX.md) | 文档总索引：阅读顺序、编号释义、每篇文档状态 |
| [`docs/2026-11-11-交接-HANDOVER.md`](docs/2026-11-11-交接-HANDOVER.md) | 当前交接：现状、五分钟跑起来、架构坑、欠账、硬纪律 |
| [`docs/superpowers/specs/`](docs/superpowers/specs/) | 设计稿（内核、产品层、配额队列、HLS、媒体嗅探、原生外壳） |
| [`docs/superpowers/plans/`](docs/superpowers/plans/) | 实现计划（含各阶段勘误，**与正文冲突时以勘误为准**） |
| [`docs/evidence/`](docs/evidence/) | 一次性实测记录（数字都来自真跑） |
| [`browser/README.md`](browser/README.md) | 扩展结构与 Native Messaging 协议 |
| [`packaging/README.md`](packaging/README.md) | 打包与安装器 |
| [`gates.ps1`](gates.ps1) | 一条命令跑全部门禁，失败退 1 |

## 设计取向

分段调度那一层是**不依赖网络与磁盘的纯状态机**，可以逐条钉死测试 ——
这是整个项目最容易出错也最值得测的部分，所以把它与 IO 彻底分开。

宁可自己定义并注明"不兼容"，也不假装复刻别人的私有行为：
取不到证的东西（某些位义、某些别名）一律显式声明，不猜。
