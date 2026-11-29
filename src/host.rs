//! B2 宿主：在 B1 的 stdio 帧上增加 `download`，spawn dlm 并把 Cookie 走 stdin。
//!
//! 配置解析顺序：`DLM_NATIVE_CONFIG` 环境变量 → `%LOCALAPPDATA%\dlm\native-host\config.json`；
//! 都没有就用默认：dlm.exe 与宿主同目录、下载到 `%USERPROFILE%\Downloads`、日志到
//! `%LOCALAPPDATA%\dlm\native-host\jobs`。测试用 `DLM_NATIVE_CONFIG` 指向临时目录。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::queue;
use crate::{native, platform};

#[derive(Debug, Clone)]
pub struct HostConfig {
    pub dlm_exe: PathBuf,
    pub download_dir: PathBuf,
    pub log_dir: PathBuf,
    /// B10：`dlm-gui` 写的端点文件；`None` = 不走队列。
    pub gui_endpoint: Option<PathBuf>,
    /// 桌面端 exe（`dlm-gui.exe`）。队列不可达时用它把窗口拉起来（2026-11-27 的决定）。
    pub gui_exe: PathBuf,
    /// 数据目录（`%LOCALAPPDATA%\dlm`）：读 `settings.json`、写 `gui/autolaunch.stamp`。
    pub data_dir: PathBuf,
}

#[derive(Debug, Default, Deserialize)]
struct ConfigFile {
    dlm_exe: Option<PathBuf>,
    download_dir: Option<PathBuf>,
    log_dir: Option<PathBuf>,
    gui_endpoint: Option<PathBuf>,
    gui_exe: Option<PathBuf>,
    data_dir: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct GuiEndpoint {
    port: u16,
    token: String,
}

/// 直连（不进队列）的原因 —— 写进回复的 `reason`，让扩展能解释
/// 「为什么这条下载不在桌面端窗口里」。
///
/// 2026-11-27 的故障就是没有这个东西：带 Cookie 的下载悄悄走了直连，
/// 用户看到扩展里有进度、桌面端什么都没有，无从判断。
pub const DIRECT_HLS: &str = "hls";
pub const DIRECT_QUEUE_DOWN: &str = "queue-unavailable";

/// 自动拉起桌面端之后的冷却窗口（秒）。窗口内不再重复拉起。
pub const AUTOLAUNCH_COOLDOWN_SECS: u64 = 300;
/// 拉起后等它把端点文件写好并应答的上限（秒）。实测冷启动 1–2 秒。
pub const AUTOLAUNCH_WAIT_SECS: u64 = 8;

/// 这次该不该自动拉起桌面端？（纯函数，好测）
///
/// - `suppress == false`（设置里关掉了"抑制重复拉起"）⇒ 每次都拉
/// - `suppress == true` ⇒ 冷却窗口内不拉；**窗口外照拉** ——
///   抑制的是"反复"，不是"首次"（用户 2026-11-27 明确要的是后者也发生）
/// - 时间戳比现在还大（时钟回拨）⇒ 当成"很久以前"，照拉，别把用户永久锁死
pub fn should_auto_launch(now: u64, last: Option<u64>, suppress: bool, cooldown: u64) -> bool {
    if !suppress {
        return true;
    }
    match last {
        None => true,
        Some(t) if t > now => true,
        Some(t) => now.saturating_sub(t) >= cooldown,
    }
}

/// 直连的说明。`reason` 是稳定标记（扩展按它分支、用例按它断言），
/// `detail` 是更细的机器可读原因（目前只有队列失败带）。
#[derive(Debug, Clone, Copy)]
struct DirectNote {
    reason: &'static str,
    detail: Option<&'static str>,
}

#[derive(Debug, PartialEq, Eq)]
enum QueueOutcome {
    Queued(String),
    Rejected(String),
    /// 队列不可达。带上具体原因 —— 静默降级正是这一步要消灭的东西。
    Unavailable(&'static str),
    TimedOut,
}

impl HostConfig {
    pub fn load() -> Self {
        let config_path = std::env::var_os("DLM_NATIVE_CONFIG")
            .map(PathBuf::from)
            .or_else(|| platform::data_dir().map(|p| p.join("native-host/config.json")));
        let file = config_path
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|text| serde_json::from_str::<ConfigFile>(&text).ok())
            .unwrap_or_default();

        let host_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        let dlm_exe = file
            .dlm_exe
            .unwrap_or_else(|| host_dir.join(platform::executable("dlm")));
        let download_dir = file.download_dir.unwrap_or_else(|| {
            platform::downloads_dir().unwrap_or_else(|| host_dir.join("downloads"))
        });
        let log_dir = file.log_dir.unwrap_or_else(|| {
            platform::data_dir()
                .map(|p| p.join("native-host/jobs"))
                .unwrap_or_else(|| host_dir.join("jobs"))
        });
        let gui_exe = file
            .gui_exe
            .unwrap_or_else(|| dlm_exe.with_file_name(platform::executable("dlm-gui")));
        let data_dir = file
            .data_dir
            .unwrap_or_else(|| platform::data_dir().unwrap_or_else(|| host_dir.clone()));
        let gui_endpoint = file
            .gui_endpoint
            .or_else(|| platform::data_dir().map(|p| p.join("gui/endpoint.json")));
        Self {
            dlm_exe,
            download_dir,
            log_dir,
            gui_endpoint,
            gui_exe,
            data_dir,
        }
    }
}

/// Windows：别给控制台程序开可见终端。宿主是浏览器拉起的后台进程，弹一个空白终端
/// 会让用户以为“没反应”，关掉窗口还会顺手杀掉正在下载的 dlm。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

type Notify = Arc<dyn Fn(Vec<u8>) + Send + Sync>;
type Jobs = Arc<Mutex<HashMap<String, (u32, Option<i64>)>>>;
type Canceled = Arc<Mutex<HashSet<String>>>;

pub struct Host {
    config: HostConfig,
    seq: u64,
    notify: Option<Notify>,
    jobs: Jobs,
    canceled: Canceled,
    /// 上一次转给 `dlm-gui` 的「扩展运行版本」。同一版本只转一次 ——
    /// 扩展每次连宿主都会 ping，每 ping 都发一个 HTTP 请求是白花钱。
    last_ext_version: Option<String>,
}

impl Host {
    pub fn new(config: HostConfig) -> Self {
        Self {
            config,
            seq: 0,
            notify: None,
            jobs: Arc::new(Mutex::new(HashMap::new())),
            canceled: Arc::new(Mutex::new(HashSet::new())),
            last_ext_version: None,
        }
    }

    pub fn with_notify(mut self, notify: Notify) -> Self {
        self.notify = Some(notify);
        self
    }

    pub fn serve_stdio() -> io::Result<()> {
        let config = HostConfig::load();
        let out = Arc::new(std::sync::Mutex::new(io::stdout()));
        let writer = out.clone();
        let host = Host::new(config).with_notify(Arc::new(move |bytes| {
            if let Ok(mut guard) = writer.lock() {
                let _ = native::write_frame(&mut *guard, &bytes);
            }
        }));
        let mut stdin = io::stdin().lock();
        let mut host = host;
        while let Some(frame) = native::read_frame(&mut stdin)? {
            let reply = host.handle(&frame);
            native::write_frame(&mut *out.lock().expect("stdout lock"), &reply)?;
        }
        Ok(())
    }

    pub fn serve<R: Read, W: Write>(&mut self, mut input: R, mut output: W) -> io::Result<()> {
        while let Some(frame) = native::read_frame(&mut input)? {
            let reply = self.handle(&frame);
            native::write_frame(&mut output, &reply)?;
        }
        Ok(())
    }

    pub fn handle(&mut self, payload: &[u8]) -> Vec<u8> {
        let value: Value = match serde_json::from_slice(payload) {
            Ok(v) => v,
            Err(_) => return native::respond(payload),
        };
        match value.get("op").and_then(Value::as_str) {
            Some("download") => self.download(&value),
            Some("cancel") => self.cancel(&value),
            // E16：队列任务的「继续」。扩展够不到 `dlm-gui` 的 HTTP（它只会 Native Messaging），
            // 所以由宿主代转一次 `POST /api/resume`。直连模式的任务不走这里 ——
            // 它们没有队列 id，续的办法是重投同一个 URL（见 `resume` 的实现说明）。
            Some("resume") => self.resume(&value),
            // 扩展那边对"已加入队列"的任务给的是「打开」而不是「继续」：
            // 任务已经在跑了，能做的有意义的事只有把桌面端窗口叫出来看进度。
            // 复用自动拉起那一套（冷却 + 等待队列就绪），不另写一遍。
            // 扩展想知道"队列里的那个任务下到哪了"。队列模式的进度只有 GUI 知道，
            // 所以由宿主代问一次 `GET /api/tasks`，再把结果原样带回去。
            Some("task-progress") => self.task_progress(&value),
            Some("open-gui") => {
                let ok = self.ensure_gui();
                serde_json::to_vec(&json!({
                    "op": "open-gui",
                    "ok": ok,
                    "message": if ok { Value::Null } else { json!("无法打开桌面端（冷却中或找不到程序）") },
                }))
                .expect("json! serializable")
            }
            // 扩展连上来第一件事就是 ping/hello：顺手把它的运行版本转给 GUI。
            // 回执仍由 `native::respond` 生成（宿主不自造协议）。
            Some(op @ ("ping" | "hello")) => {
                self.report_ext_version(op, &value);
                native::respond(payload)
            }
            _ => native::respond(payload),
        }
    }

    /// 把「扩展正在跑的版本」转给 `dlm-gui`（`POST /api/ext-hello`）。
    ///
    /// ## 为什么要转
    ///
    /// 扩展是「加载已解压」，浏览器**不允许**程序化替换。所以更新扩展只能做到
    /// 「把新文件写到磁盘 + 提示用户重载 + 确认他真的重载了」。
    /// 最后那一步只能靠扩展自己说：它连宿主时带上 `manifest.version`。
    ///
    /// ## 三件不做的事
    ///
    /// - **同一版本只转一次**：扩展每次连宿主都 ping，每 ping 一个 HTTP 请求是白花钱。
    /// - **失败静默**：GUI 没起来、端点文件过期、端口没人听 —— 一律忽略。
    ///   宿主的存在意义是「让下载能用」，不能因为版本上报失败就影响下载。
    /// - **不阻塞回执**：2 秒超时，超了就放弃，回执早就发出去了。
    ///
    /// ## 「只转一次」必须**成功之后**才记账（2026-11-18 修的 bug）
    ///
    /// 原来是把版本写进 `last_ext_version` 就认账，**然后**才去发请求。
    /// 于是出现一个非常容易撞上的序列：
    ///
    /// 1. 浏览器先起来，扩展 ping 宿主 → 宿主记下版本 → 发 HTTP 时 **GUI 还没起来**（失败，静默）
    /// 2. 用户随后打开 dlm-gui
    /// 3. 扩展再 ping → `last_ext_version` 已经等于这个版本 → **直接 return，永不再报**
    ///
    /// 结果：组件页的「浏览器中运行」永远显示"未知"，直到版本号变化或宿主重启。
    /// 用户 2026-11-17 报的"浏览器扩展检测不是很稳定"就是这个 —— 不是网络抖动，
    /// 是**记账时机遇错**。
    ///
    /// 修法：只有**真的发成功**才写 `last_ext_version`。
    fn report_ext_version(&mut self, op: &str, value: &Value) {
        eprintln!("dlm-native-host: 扩展 {op}");
        let Some(version) = value
            .get("ext_version")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        if self.last_ext_version.as_deref() == Some(version) {
            return;
        }
        let Some(path) = &self.config.gui_endpoint else {
            return;
        };
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        let Ok(endpoint) = serde_json::from_str::<GuiEndpoint>(&text) else {
            return;
        };
        eprintln!("dlm-native-host: 扩展运行版本 {version} 转给 dlm-gui");
        let url = format!(
            "http://127.0.0.1:{}/api/ext-hello?t={}",
            endpoint.port, endpoint.token
        );
        let sent = reqwest::blocking::Client::builder()
            .no_proxy()
            .connect_timeout(std::time::Duration::from_secs(2))
            .timeout(std::time::Duration::from_secs(2))
            .build()
            .and_then(|client| {
                client
                    .post(&url)
                    .header("content-type", "application/json")
                    .body(json!({ "version": version }).to_string())
                    .send()
            })
            .map(|resp| resp.status().is_success())
            .unwrap_or(false);
        // **只在这之后记账**：失败就不能记，否则下一次 ping 会被去重挡掉，
        // 那个版本再也送不出去。
        if sent {
            self.last_ext_version = Some(version.to_string());
        }
    }

    /// E16：把队列任务的「继续」转给 `dlm-gui`。
    ///
    /// 两种形状：
    /// - `{"op":"resume","queue":"<id>"}`：队列任务，转 `POST /api/resume`。
    /// - `{"op":"resume","url":"…"}`：直连任务（宿主自己起的 `dlm.exe` 被 taskkill 了）。
    ///   队列里没有它，**没有 id 可续**，只能重投同一个 URL 让 `dlm` 自己判 `Resume`
    ///   （断点文件在同名目标旁边）。回执里明写 `mode: "redeliver"`，
    ///   免得扩展以为这是一次真正的队列续传。
    fn resume(&mut self, value: &Value) -> Vec<u8> {
        let queue_id = value
            .get("queue")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let Some(id) = queue_id {
            return self.resume_queue(id);
        }
        // 没有队列 id ⇒ 走重投。参数形状与 `download` 一致。
        //
        // **A 方案（2026-11-12 裁定）：重投必须强制直连，不许再走 `try_queue`。**
        //
        // 为什么：直连任务的落点一直是宿主的 `config.download_dir`（固定值），
        // 断点文件 `<名字>.dlm.json` 就躺在那里。而队列的落点是 `dlm-gui --out-dir`，
        // 是**另一个目录**。之前重投会先试队列，被接走 ⇒ 落到队列目录 ⇒ 那里没有
        // 断点文件 ⇒ `dlm` 判 `Fresh` 从 0 开始，而用户以为自己只是点了「继续」。
        //
        // 实测证据（2026-11-12）：原任务在 `out2\resumable.bin` 有 8 MB 半截 + 断点，
        // 重投却下到 `out\resumable.bin` 且从 0 开始，日志写着
        // 「全长 41943040 B，落盘 41943040 B」。
        //
        // 强制直连之后，落点与原任务**必然相同**，续传才真的成立。
        // 代价：重投绕过队列的限流与配额 —— 可以接受，因为直连任务本来就走这条路
        // （带 Cookie 的下载一直是直连），重投保持同一条路反而更一致。
        let mut redeliver = value.clone();
        if let Some(obj) = redeliver.as_object_mut() {
            obj.insert("op".into(), Value::String("download".into()));
        }
        // 「继续」是用户对一个**已知直连**任务的显式动作，不必再解释一遍为什么不在窗口里。
        let mut reply = self.download_direct(&redeliver, None);
        // 在回执里补一句"这是重投，不是队列续传"，让扩展能显示不同文案。
        if let Ok(mut parsed) = serde_json::from_slice::<Value>(&reply)
            && let Some(obj) = parsed.as_object_mut()
        {
            obj.insert("mode".into(), Value::String("redeliver".into()));
            if let Ok(bytes) = serde_json::to_vec(&parsed) {
                reply = bytes;
            }
        }
        reply
    }

    /// 把 `/api/tasks` 的返回压成扩展要的那几格。
    ///
    /// **`/api/tasks` 回的是裸数组**（不是 `{"tasks":[…]}`）—— 第一版照后者读，
    /// 结果永远拿到空列表，插件那边表现为"进度一直不显示"。这里两种形状都认，
    /// 免得哪天接口包了一层就静默失效。
    /// 测试口：`compact_tasks` 是私有的，用例要能直接喂它。
    #[cfg(test)]
    pub(crate) fn compact_tasks_for_test(text: &str) -> Vec<Value> {
        Self::compact_tasks(text)
    }

    fn compact_tasks(text: &str) -> Vec<Value> {
        let Ok(parsed) = serde_json::from_str::<Value>(text) else {
            return Vec::new();
        };
        let rows = parsed
            .as_array()
            .or_else(|| parsed.get("tasks").and_then(Value::as_array));
        let Some(rows) = rows else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for t in rows {
            let status = t.get("status").and_then(Value::as_str).unwrap_or("");
            if !matches!(status, "running" | "paused" | "queued" | "done" | "failed") {
                continue;
            }
            out.push(json!({
                "id": t.get("id").cloned().unwrap_or(Value::Null),
                "status": status,
                "progress": t.get("progress").cloned().unwrap_or(Value::Null),
                "total_len": t.get("total_len").cloned().unwrap_or(Value::Null),
                "delivered": t.get("delivered").cloned().unwrap_or(Value::Null),
            }));
        }
        out
    }

    /// 代扩展查一次队列进度：`GET /api/tasks`。
    ///
    /// 回执刻意保持**最精简**：扩展只要"这条任务下到哪了"，
    /// 整份 `/api/tasks`（含 URL、分段、目录…）传过去既慢又没必要。
    ///
    /// 任何一步拿不到就回**空数组**而不是错误 —— 面板轮询时"暂时没数据"
    /// 比"每次都弹一条错误"友好得多。
    fn task_progress(&self, value: &Value) -> Vec<u8> {
        let req = value.get("req").and_then(Value::as_i64);
        let reply = |tasks: Value| -> Vec<u8> {
            serde_json::to_vec(&json!({
                "op": "task-progress",
                "req": req,
                "ok": true,
                "tasks": tasks,
            }))
            .expect("json! serializable")
        };
        let Some(path) = &self.config.gui_endpoint else {
            return reply(json!([]));
        };
        let Ok(text) = fs::read_to_string(path) else {
            return reply(json!([]));
        };
        let Ok(endpoint) = serde_json::from_str::<GuiEndpoint>(&text) else {
            return reply(json!([]));
        };
        let Ok(client) = reqwest::blocking::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(2))
            .build()
        else {
            return reply(json!([]));
        };
        let Ok(response) = client
            .get(format!(
                "http://127.0.0.1:{}/api/tasks?t={}",
                endpoint.port, endpoint.token
            ))
            .send()
        else {
            return reply(json!([]));
        };
        let Ok(text) = response.text() else {
            return reply(json!([]));
        };
        reply(Value::Array(Self::compact_tasks(&text)))
    }

    /// `POST /api/resume`。队列不可达时明确失败，**不**悄悄退化成重投 ——
    /// 那会多下一个文件，而用户以为自己只是点了「继续」。
    fn resume_queue(&self, id: &str) -> Vec<u8> {
        let Some(path) = &self.config.gui_endpoint else {
            return error("队列不可达：没有端点文件（dlm-gui 没在跑？）");
        };
        let Ok(text) = fs::read_to_string(path) else {
            return error("队列不可达：读不到端点文件");
        };
        let Ok(endpoint) = serde_json::from_str::<GuiEndpoint>(&text) else {
            return error("队列不可达：端点文件读不懂");
        };
        let client = match reqwest::blocking::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(5))
            .build()
        {
            Ok(client) => client,
            Err(err) => {
                eprintln!("dlm-native-host: resume client failed: {err}");
                return error("队列不可达：建不了客户端");
            }
        };
        let body = json!({ "id": id });
        let response = client
            .post(format!(
                "http://127.0.0.1:{}/api/resume?t={}",
                endpoint.port, endpoint.token
            ))
            .header("content-type", "application/json")
            .body(body.to_string())
            .send();
        match response {
            Ok(resp) => {
                let status = resp.status();
                let text = resp.text().unwrap_or_default();
                if status != reqwest::StatusCode::OK {
                    return error("队列拒绝了继续请求");
                }
                let ok = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|v| v.get("ok").and_then(Value::as_bool))
                    .unwrap_or(false);
                serde_json::to_vec(&json!({
                    "op": "resume",
                    "mode": "queue",
                    "queue": id,
                    "ok": ok,
                    "message": if ok { "已继续" } else { "队列没有这个任务，或它不在可继续的状态" },
                }))
                .expect("json! serializable")
            }
            Err(err) => {
                eprintln!("dlm-native-host: resume request failed: {err}");
                error("队列不可达：继续请求没发出去")
            }
        }
    }

    fn download(&mut self, value: &Value) -> Vec<u8> {
        let text = |key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        };
        let Some(url) = text("url") else {
            return error("download needs a url");
        };
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://")) {
            return error("only http/https urls are accepted");
        }
        let name = text("name");
        let referer = text("referer");
        let cookie = text("cookie");
        let hls = value.get("hls").and_then(Value::as_bool).unwrap_or(false);
        // 视频任务：交给 yt-dlp（`--video`）。与 `--hls` 互斥 —— 视频站的分片
        // 由 yt-dlp 自己挑，宿主不该再塞一个播放列表假设进去。
        let video = value.get("video").and_then(Value::as_bool).unwrap_or(false);

        // B10：无 Cookie 且队列可达 ⇒ 交给队列（队列的落点是 `dlm-gui --out-dir`）。
        // 带 Cookie 的下载仍走 B2 直连：队列不存 Cookie。
        // B3b：HLS 强制直连 —— 队列没有 --hls，也不能把不可续传的 HLS 伪装成普通文件。
        //
        // 2026-11-27：**走到直连必须说明原因**。直连是起一个独立的 `dlm.exe`，
        // 桌面端窗口完全不知道它存在 —— 用户看到的就是"下载了，但软件里没有"。
        // 所以下面每一条直连路径都带一个 `DirectNote` 回去，由扩展转述。
        //
        // 每条直连路径都对应一个 `DirectNote`（两条分支都产出，所以这里不是 Option）。
        // 2026-11-27 修的就是这里：以前 `cookie.is_none() && !hls` 才进队列，
        // 于是**带 Cookie 的下载（几乎全部真实下载）**只能走直连，桌面端永远看不见。
        // 现在 Cookie 跟着请求一起进队列，由 GUI 加密落盘（见 gui::secrets）。
        let note = if cfg!(target_os = "macos") && !hls && cookie.is_some() {
            DirectNote {
                reason: "cookie-direct",
                detail: None,
            }
        } else if !hls && !video {
            let mut outcome = self.try_queue(url, name, referer, cookie, false);
            // 队列不可达 ⇒ 先把桌面端拉起来，再试一次（用户 2026-11-27 的决定）。
            // 拉不起来（冷却中 / 没有 exe / 超时）就直接走下面的降级分支 ——
            // **不能因为窗口起不来就把这次下载丢了**。
            if let QueueOutcome::Unavailable(_) = &outcome
                && self.ensure_gui()
            {
                outcome = self.try_queue(url, name, referer, cookie, false);
            }
            match outcome {
                QueueOutcome::Queued(id) => {
                    return serde_json::to_vec(&json!({
                        "op": "accepted",
                        "mode": "queue",
                        "id": id,
                        "name": name.map(str::to_string).unwrap_or_else(|| derive_name(url)),
                        "tab": value.get("tab").and_then(Value::as_i64),
                    }))
                    .expect("json! serializable");
                }
                QueueOutcome::Rejected(message) => return error(&message),
                QueueOutcome::TimedOut => return error("队列响应超时，未重复下载"),
                QueueOutcome::Unavailable(detail) => DirectNote {
                    reason: DIRECT_QUEUE_DOWN,
                    detail: Some(detail),
                },
            }
        } else if video {
            // 视频任务也先试队列（队列里的任务带 `video` 标记，派发时加 `--video`）——
            // 这样"下载了但桌面端看不见"的老毛病不会在视频上重演。
            let mut outcome = self.try_queue(url, name, referer, cookie, true);
            if let QueueOutcome::Unavailable(_) = &outcome
                && self.ensure_gui()
            {
                outcome = self.try_queue(url, name, referer, cookie, true);
            }
            match outcome {
                QueueOutcome::Queued(id) => {
                    return serde_json::to_vec(&json!({
                        "op": "accepted",
                        "mode": "queue",
                        "id": id,
                        "name": name.map(str::to_string).unwrap_or_else(|| derive_name(url)),
                        "tab": value.get("tab").and_then(Value::as_i64),
                        "video": true,
                    }))
                    .expect("json! serializable");
                }
                QueueOutcome::Rejected(message) => return error(&message),
                QueueOutcome::TimedOut => return error("队列响应超时，未重复下载"),
                QueueOutcome::Unavailable(detail) => DirectNote {
                    reason: DIRECT_QUEUE_DOWN,
                    detail: Some(detail),
                },
            }
        } else {
            // HLS 仍然只能直连：队列没有 --hls，也不能把不可续传的分片序列
            // 伪装成一个可续传的普通文件。
            DirectNote {
                reason: DIRECT_HLS,
                detail: None,
            }
        };
        self.download_direct(value, Some(note))
    }

    /// 无条件走直连：起一个自己的 `dlm.exe`，落点是 `config.download_dir`。
    ///
    /// 从 `download` 里拆出来是给 E16 的「重投」用的 —— 那条路**必须**跳过队列，
    /// 否则落点会变成队列的 `--out-dir`，断点文件不在那里，续传就变成从头下。
    /// 拆成两个函数而不是加一个 bool 参数：两种意图（"按规则分流" vs "就要直连"）
    /// 在调用点一眼能分开，比 `download(v, true)` 好读。
    fn download_direct(&mut self, value: &Value, note: Option<DirectNote>) -> Vec<u8> {
        let text = |key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        };
        let Some(url) = text("url") else {
            return error("download needs a url");
        };
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://")) {
            return error("only http/https urls are accepted");
        }
        let name = text("name");
        let referer = text("referer");
        let cookie = text("cookie");
        let hls = value.get("hls").and_then(Value::as_bool).unwrap_or(false);
        let tab = value.get("tab").and_then(Value::as_i64);
        let display_name = name.map(str::to_string).unwrap_or_else(|| derive_name(url));

        if let Err(err) = fs::create_dir_all(&self.config.download_dir) {
            eprintln!("dlm-native-host: create download dir failed: {err}");
            return error("could not create download dir");
        }
        if let Err(err) = fs::create_dir_all(&self.config.log_dir) {
            eprintln!("dlm-native-host: create log dir failed: {err}");
            return error("could not create log dir");
        }

        self.seq = self.seq.saturating_add(1);
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let job = format!("{secs}-{}", self.seq);
        let log_path = self.config.log_dir.join(format!("{job}.log"));
        let log = match fs::File::create(&log_path) {
            Ok(file) => file,
            Err(err) => {
                eprintln!("dlm-native-host: create job log failed: {err}");
                return error("could not create job log");
            }
        };
        let log_err = match log.try_clone() {
            Ok(file) => file,
            Err(err) => {
                eprintln!("dlm-native-host: clone job log failed: {err}");
                return error("could not create job log");
            }
        };

        let mut args: Vec<std::ffi::OsString> = vec![
            "--url".into(),
            url.into(),
            "--out-dir".into(),
            self.config.download_dir.clone().into(),
        ];
        if let Some(name) = name {
            args.push("--out-name".into());
            args.push(name.into());
        }
        if let Some(referer) = referer {
            args.push("--referer".into());
            args.push(referer.into());
        }
        if cookie.is_some() {
            args.push("--cookie-stdin".into());
        }
        if hls {
            args.push("--hls".into());
        }
        // 视频任务在直连那支也要带 `--video`：否则队列不可用、降级直连之后，
        // 同一个地址又会被当成普通文件去下 —— 用户看到的是"刚才还能下，现在下回来一个网页"。
        if !hls && value.get("video").and_then(Value::as_bool).unwrap_or(false) {
            args.push("--video".into());
        }

        let mut command = Command::new(&self.config.dlm_exe);
        command
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::from(log_err))
            .stdin(if cookie.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        crate::proc::no_window(&mut command);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                eprintln!("dlm-native-host: spawn dlm failed: {err}");
                return error("could not start dlm");
            }
        };
        if let Some(cookie) = cookie
            && let Some(mut stdin) = child.stdin.take()
            && (stdin.write_all(cookie.as_bytes()).is_err() || stdin.write_all(b"\n").is_err())
        {
            let _ = child.kill();
            return error("could not hand cookie to dlm");
        }

        if let Ok(mut jobs) = self.jobs.lock() {
            jobs.insert(job.clone(), (child.id(), tab));
        }

        if let Some(stdout) = child.stdout.take() {
            let job = job.clone();
            let name = display_name.clone();
            let notify = self.notify.clone();
            let mut log = log;
            std::thread::spawn(move || {
                let mut reader = stdout;
                let mut acc: Vec<u8> = Vec::new();
                let mut buf = [0u8; 4096];
                let mut last_emit = Instant::now() - Duration::from_secs(2);
                loop {
                    let n = match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    for &byte in &buf[..n] {
                        if byte == b'\r' || byte == b'\n' {
                            if !acc.is_empty() {
                                handle_dlm_line(
                                    &String::from_utf8_lossy(&acc),
                                    &mut log,
                                    &job,
                                    &name,
                                    tab,
                                    &notify,
                                    &mut last_emit,
                                );
                                acc.clear();
                            }
                        } else {
                            acc.push(byte);
                        }
                    }
                }
                if !acc.is_empty() {
                    handle_dlm_line(
                        &String::from_utf8_lossy(&acc),
                        &mut log,
                        &job,
                        &name,
                        tab,
                        &notify,
                        &mut last_emit,
                    );
                }
            });
        }

        {
            let notify = self.notify.clone();
            let job = job.clone();
            let name = display_name.clone();
            let log_path = log_path.clone();
            let jobs = self.jobs.clone();
            let canceled = self.canceled.clone();
            std::thread::spawn(move || {
                let (ok, code) = match child.wait() {
                    Ok(status) => (status.success(), status.code()),
                    Err(_) => (false, None),
                };
                if let Ok(mut map) = jobs.lock() {
                    map.remove(&job);
                }
                let was_canceled = canceled
                    .lock()
                    .map(|mut set| set.remove(&job))
                    .unwrap_or(false);
                let frame = json!({
                    "op": "done",
                    "job": job,
                    "tab": tab,
                    "name": name,
                    "ok": ok,
                    "code": code,
                    "canceled": was_canceled,
                    "log": log_path.to_string_lossy(),
                });
                if let Some(notify) = notify
                    && let Ok(bytes) = serde_json::to_vec(&frame)
                {
                    notify(bytes);
                }
            });
        }

        let mut reply = json!({
            "op": "accepted",
            "request_id": value.get("request_id").cloned().unwrap_or(Value::Null),
            "mode": "direct",
            "job": job,
            "tab": tab,
            "name": display_name,
            // E16：把原始请求回给扩展 —— 停止/失败后「继续」要靠它重投。
            // 不回显 cookie（那是凭据，不该进扩展的存储）。
            "url": url,
            "referer": referer,
            "hls": hls,
            "log": log_path.to_string_lossy(),
        });
        // 只在"这条下载不在桌面端窗口里"时才写 reason；进了队列就不该有它。
        if let Some(note) = note {
            reply["reason"] = Value::String(note.reason.to_string());
            if let Some(detail) = note.detail {
                reply["detail"] = Value::String(detail.to_string());
            }
        }
        serde_json::to_vec(&reply).expect("json! serializable")
    }

    fn cancel(&self, value: &Value) -> Vec<u8> {
        let Some(job) = value.get("job").and_then(Value::as_str) else {
            return error("cancel needs a job");
        };
        let found = self
            .jobs
            .lock()
            .ok()
            .and_then(|jobs| jobs.get(job).copied());
        let Some((pid, tab)) = found else {
            return serde_json::to_vec(&json!({
                "op": "cancel",
                "job": job,
                "ok": false,
                "message": "未知任务或已结束",
            }))
            .expect("json! serializable");
        };
        if let Ok(mut set) = self.canceled.lock() {
            set.insert(job.to_string());
        }
        #[cfg(windows)]
        {
            let mut command = Command::new("taskkill");
            command
                .args(["/PID", &pid.to_string(), "/F"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW);
            let ok = command
                .status()
                .map(|status| status.success())
                .unwrap_or(false);
            if !ok && let Ok(mut set) = self.canceled.lock() {
                set.remove(job);
            }
            serde_json::to_vec(&json!({
                "op": "cancel",
                "job": job,
                "tab": tab,
                "ok": ok,
                "message": if ok { "已停止，断点保留" } else { "停止失败" },
            }))
            .expect("json! serializable")
        }
        #[cfg(target_os = "macos")]
        {
            let ok = Command::new("/bin/kill")
                .args(["-KILL", &pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success());
            if !ok && let Ok(mut set) = self.canceled.lock() {
                set.remove(job);
            }
            serde_json::to_vec(&json!({
                "op": "cancel", "job": job, "tab": tab, "ok": ok,
                "message": if ok { "已停止，断点保留" } else { "停止失败" },
            }))
            .expect("json! serializable")
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let _ = (pid, tab);
            serde_json::to_vec(&json!({
                "op": "cancel",
                "job": job,
                "ok": false,
                "message": "当前平台不支持停止",
            }))
            .expect("json! serializable")
        }
    }

    /// 队列不可达时，尝试把桌面端**拉起来**（用户 2026-11-27 的决定：
    /// 「下载需要打开 gui，没有打开先自动打开」）。
    ///
    /// 返回 `true` 表示"端点已经能应答了"，调用方应当**重试一次 `try_queue`**。
    ///
    /// 三段，每一段都有理由：
    /// 1. **先判抑制**：冷却窗口内不再拉（默认 5 分钟，设置里可关掉抑制）。
    /// 2. **先写时间戳再拉起**：拉失败也算"刚才试过"，否则 GUI 起不来时会被每次下载
    ///    反复重试、反复拉起，把用户的屏幕刷成一串窗口。
    /// 3. **等"新 pid"而不是等"文件存在"**：旧 `endpoint.json` 可能是上次崩溃留下的，
    ///    只判存在会读到死端口，然后误判成"已经开着了"。
    fn ensure_gui(&self) -> bool {
        // 端点都没配（队列被配置关掉了）⇒ 拉起也无处可送，直接放弃。
        // **先判这个再记账**：否则会把一次冷却额度花在"根本没尝试"上。
        let Some(endpoint_path) = self.config.gui_endpoint.as_ref() else {
            return false;
        };
        let stamp = self.config.data_dir.join("gui").join("autolaunch.stamp");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let last = read_stamp(&stamp);
        if !should_auto_launch(
            now,
            last,
            self.suppress_auto_launch(),
            AUTOLAUNCH_COOLDOWN_SECS,
        ) {
            eprintln!("dlm-native-host: 冷却窗口内，本次不自动拉起桌面端");
            return false;
        }
        if let Err(err) = write_stamp(&stamp, now) {
            // 写不下也照拉：抑制不住顶多烦一点，比"该下的时候没下"轻。
            eprintln!("dlm-native-host: 写自动拉起时间戳失败（照常拉起）：{err}");
        }

        // pid 单独用一个轻量函数读，不塞进 `GuiEndpoint`：那个结构体只负责
        // "怎么连上去"，而 pid 是"是不是**新**进程"的判据，两者用途不同。
        let before = endpoint_pid(endpoint_path);

        if !self.config.gui_exe.exists() {
            eprintln!(
                "dlm-native-host: 找不到桌面端 {}，无法自动拉起",
                self.config.gui_exe.display()
            );
            return false;
        }
        // 不等待、不接管：宿主自己很快会被浏览器收掉，GUI 必须活下来。
        // （Windows 上子进程不因父进程退出而结束；GUI 也是单实例的，
        //  万一已经有一份在跑，这份会自己打印 URL 后退出。）
        match Command::new(&self.config.gui_exe)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => {
                // 立刻放掉句柄：我们不等它，也不 kill 它。
                drop(child);
            }
            Err(err) => {
                eprintln!("dlm-native-host: 拉起桌面端失败：{err}");
                return false;
            }
        }
        self.wait_for_queue(endpoint_path, before)
    }

    /// 轮询端点文件，直到出现一个**新**的 pid 并且 `/api/tasks` 能应答。
    fn wait_for_queue(&self, endpoint_path: &Path, before: Option<u32>) -> bool {
        let deadline = Instant::now() + Duration::from_secs(AUTOLAUNCH_WAIT_SECS);
        loop {
            let after = endpoint_pid(endpoint_path);
            let is_new = match (before, after) {
                (Some(old), Some(new)) => old != new,
                (None, Some(_)) => true,
                // 旧文件里没有 pid 字段（很老的版本）⇒ 退化成"文件在就算新的"
                (Some(_), None) => false,
                (None, None) => false,
            };
            if is_new
                && let Ok(text) = fs::read_to_string(endpoint_path)
                && let Ok(endpoint) = serde_json::from_str::<GuiEndpoint>(&text)
                && self.ping_queue(&endpoint)
            {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    }

    fn ping_queue(&self, endpoint: &GuiEndpoint) -> bool {
        let Ok(client) = reqwest::blocking::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(2))
            .build()
        else {
            return false;
        };
        client
            .get(format!(
                "http://127.0.0.1:{}/api/tasks?t={}",
                endpoint.port, endpoint.token
            ))
            .send()
            .is_ok_and(|r| r.status().is_success())
    }

    /// 设置里的「抑制重复自动拉起」。文件缺失 / 字段缺失一律按**开**（抑制），
    /// 因为那正是默认值 —— 不能让"没配过"变成"每次都拉"。
    fn suppress_auto_launch(&self) -> bool {
        #[derive(Deserialize)]
        struct One {
            #[serde(default = "yes")]
            suppress_auto_launch: bool,
        }
        fn yes() -> bool {
            true
        }
        fs::read_to_string(self.config.data_dir.join("settings.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<One>(&text).ok())
            .map(|one| one.suppress_auto_launch)
            .unwrap_or(true)
    }

    fn try_queue(
        &self,
        url: &str,
        name: Option<&str>,
        referer: Option<&str>,
        cookie: Option<&str>,
        video: bool,
    ) -> QueueOutcome {
        let Some(path) = &self.config.gui_endpoint else {
            return QueueOutcome::Unavailable("no-endpoint");
        };
        let Ok(text) = fs::read_to_string(path) else {
            return QueueOutcome::Unavailable("endpoint-missing");
        };
        let Ok(endpoint) = serde_json::from_str::<GuiEndpoint>(&text) else {
            return QueueOutcome::Unavailable("endpoint-malformed");
        };
        let name = name
            .filter(|n| queue::validate_name(n).is_ok())
            .map(str::to_string)
            .unwrap_or_else(|| derive_name(url));
        let client = match reqwest::blocking::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(5))
            .build()
        {
            Ok(client) => client,
            Err(err) => {
                eprintln!("dlm-native-host: queue client failed: {err}");
                return QueueOutcome::Unavailable("client-build");
            }
        };
        let body = json!({
            "url": url,
            "name": name,
            "referer": referer,
            "start_at": null,
            "video": video,
            // 走本机回环 + token，与其它控制口同一条防线；GUI 收到后立刻 DPAPI 加密，
            // 明文不会落到 queue.json 里（见 gui::secrets 的模块注释）。
            "cookie": cookie,
        });
        let response = client
            .post(format!(
                "http://127.0.0.1:{}/api/add?t={}",
                endpoint.port, endpoint.token
            ))
            .header("content-type", "application/json")
            .body(body.to_string())
            .send();
        match response {
            Ok(resp) => {
                let status = resp.status();
                let text = resp.text().unwrap_or_default();
                if status != reqwest::StatusCode::OK {
                    return QueueOutcome::Unavailable("http-error");
                }
                match serde_json::from_str::<Value>(&text) {
                    Ok(value) if value.get("ok").and_then(Value::as_bool) == Some(true) => {
                        let Some(id) = value.get("id").and_then(Value::as_str) else {
                            return QueueOutcome::Rejected(
                                "队列接受了任务但没有返回 id".to_string(),
                            );
                        };
                        QueueOutcome::Queued(id.to_string())
                    }
                    Ok(value) => QueueOutcome::Rejected(
                        value
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("队列拒绝了任务")
                            .to_string(),
                    ),
                    Err(err) => QueueOutcome::Rejected(format!("队列响应无法解析：{err}")),
                }
            }
            Err(err) if err.is_connect() => QueueOutcome::Unavailable("connect-refused"),
            Err(err) if err.is_timeout() => QueueOutcome::TimedOut,
            Err(err) => {
                eprintln!("dlm-native-host: queue request failed: {err}");
                QueueOutcome::Unavailable("request-failed")
            }
        }
    }
}

/// 读自动拉起的时间戳；文件不在或读不懂都当"没拉过"。
fn read_stamp(path: &Path) -> Option<u64> {
    let text = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value.get("last").and_then(Value::as_u64)
}

/// 写自动拉起的时间戳。目录不存在就建。
fn write_stamp(path: &Path, now: u64) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, serde_json::json!({ "last": now }).to_string())
}

/// 端点文件里记录的 GUI pid（`None` = 文件不在 / 没有这个字段 / 读不懂）。
fn endpoint_pid(path: &Path) -> Option<u32> {
    let text = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value.get("pid").and_then(Value::as_u64).map(|v| v as u32)
}

/// 把 dlm 的一行 stdout 分流：进度行转成 `op:"progress"`（每 400 ms 最多一发），其余写回任务日志。
fn handle_dlm_line(
    text: &str,
    log: &mut fs::File,
    job: &str,
    name: &str,
    tab: Option<i64>,
    notify: &Option<Notify>,
    last_emit: &mut Instant,
) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    if let Some((percent, done, total, speed)) = parse_progress(text) {
        if last_emit.elapsed() < Duration::from_millis(400) {
            return;
        }
        *last_emit = Instant::now();
        if let Some(notify) = notify {
            let eta = if speed > 0.0 {
                ((total.saturating_sub(done)) as f64 / speed).round() as u64
            } else {
                0
            };
            let frame = json!({
                "op": "progress",
                "job": job,
                "tab": tab,
                "name": name,
                "percent": percent,
                "done": done,
                "total": total,
                "speed": speed,
                "eta": eta,
            });
            if let Ok(bytes) = serde_json::to_vec(&frame) {
                notify(bytes);
            }
        }
    } else {
        let _ = writeln!(log, "{text}");
    }
}

/// `45.2%  21.7 MiB/48.0 MiB  3.1 MiB/s  x4  dup 5.5%` ⇒ `(45.2, done, total, speed)`（字节/秒）。
fn parse_progress(line: &str) -> Option<(f64, u64, u64, f64)> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    if tokens.len() < 6 {
        return None;
    }
    let percent = tokens[0].strip_suffix('%')?.parse::<f64>().ok()?;
    let done_mib = tokens[1].parse::<f64>().ok()?;
    let total_mib = tokens[2].strip_prefix("MiB/")?.parse::<f64>().ok()?;
    if tokens[3] != "MiB" || !tokens[5].starts_with("MiB/s") {
        return None;
    }
    let speed_mib = tokens[4].parse::<f64>().ok()?;
    const MIB: f64 = 1_048_576.0;
    Some((
        percent,
        (done_mib * MIB) as u64,
        (total_mib * MIB) as u64,
        speed_mib * MIB,
    ))
}

fn derive_name(url: &str) -> String {
    let fallback = || "download.bin".to_string();
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return fallback();
    };
    let Some(segment) = parsed.path_segments().and_then(|mut s| s.next_back()) else {
        return fallback();
    };
    let segment = segment.trim();
    if segment.is_empty() || queue::validate_name(segment).is_err() {
        fallback()
    } else {
        segment.to_string()
    }
}

fn error(message: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({"op": "error", "message": message})).expect("json! serializable")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(dir: &Path) -> HostConfig {
        HostConfig {
            dlm_exe: if cfg!(windows) {
                std::env::var_os("COMSPEC")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("cmd.exe"))
            } else {
                PathBuf::from("/usr/bin/true")
            },
            download_dir: dir.join("dl"),
            log_dir: dir.join("logs"),
            gui_endpoint: None,
            // 指到临时目录：自动拉起的时间戳绝不能写到真实的 %LOCALAPPDATA%，
            // 否则跑一次用例就把用户机器上的冷却额度花掉了。
            gui_exe: dir.join("dlm-gui.exe"),
            data_dir: dir.to_path_buf(),
        }
    }

    fn endpoint_file(dir: &Path, port: u16) -> PathBuf {
        let path = dir.join("endpoint.json");
        fs::write(
            &path,
            serde_json::json!({"port": port, "token": "tok", "pid": 1, "started_at": 1})
                .to_string(),
        )
        .unwrap();
        path
    }

    fn one_shot_stub(response: &'static str) -> (u16, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response.len(),
                response
            )
            .unwrap();
        });
        (port, handle)
    }

    #[test]
    fn ping_and_hello_still_go_through_native_respond() {
        let mut host = Host::new(config(&std::env::temp_dir()));
        let pong: Value = serde_json::from_slice(&host.handle(br#"{"op":"ping"}"#)).unwrap();
        assert_eq!(pong["op"], "pong");
        assert_eq!(pong["host"], "com.dlm.host");
    }

    /// 扩展上报的运行版本必须真的打到 `POST /api/ext-hello`，而且**同一版本只打一次**。
    ///
    /// 这是「用户到底重载了扩展没有」的唯一证据来源：扩展是「加载已解压」，
    /// 浏览器不许程序化替换，桌面端只能靠它自己说。宿主不转发 ⇒ 界面永远显示旧版本。
    #[test]
    fn the_host_forwards_the_running_extension_version_to_the_gui() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let stub = std::thread::spawn(move || {
            // 只接两个连接：新版本一次、再换一个版本一次。
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                sink.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).to_string());
                let body = r#"{"ok":true}"#;
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            }
        });
        let dir = std::env::temp_dir().join(format!("dlm-ext-ver-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut host = Host::new(HostConfig {
            gui_endpoint: Some(endpoint_file(&dir, port)),
            dlm_exe: dir.join("no-such-dlm.exe"),
            ..config(&dir)
        });

        // 同一个版本 ping 两次：只该上报一次。
        let pong: Value =
            serde_json::from_slice(&host.handle(br#"{"op":"ping","ext_version":"0.2.12"}"#))
                .unwrap();
        assert_eq!(pong["op"], "pong");
        assert_eq!(pong["ext_version"], "0.2.12", "回执要回显扩展版本：{pong}");
        assert_eq!(pong["core_version"], env!("CARGO_PKG_VERSION"));
        let _ = host.handle(br#"{"op":"ping","ext_version":"0.2.12"}"#);
        // 换一个版本：要再上报一次。
        let _ = host.handle(br#"{"op":"hello","ext_version":"0.2.13"}"#);
        stub.join().unwrap();

        let requests = seen.lock().unwrap().clone();
        assert_eq!(
            requests.len(),
            2,
            "同一版本重复 ping 不该重复上报：{requests:?}"
        );
        assert!(
            requests[0].contains("POST /api/ext-hello?t=tok"),
            "{}",
            requests[0]
        );
        assert!(requests[0].contains("0.2.12"), "{}", requests[0]);
        assert!(requests[1].contains("0.2.13"), "{}", requests[1]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_rejects_non_http_urls() {
        let mut host = Host::new(config(&std::env::temp_dir()));
        let reply: Value =
            serde_json::from_slice(&host.handle(br#"{"op":"download","url":"file:///x"}"#))
                .unwrap();
        assert_eq!(reply["op"], "error");
    }

    #[test]
    fn download_spawns_the_configured_program_and_returns_a_job() {
        let dir = std::env::temp_dir().join(format!("dlm-b2-host-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut host = Host::new(config(&dir));
        let reply: Value = serde_json::from_slice(
            &host.handle(br#"{"op":"download","url":"https://example.invalid/x","name":"x.bin","request_id":"r-1"}"#),
        )
        .unwrap();
        assert_eq!(reply["op"], "accepted", "{reply}");
        assert_eq!(reply["mode"], "direct", "没有端点文件 ⇒ 回退直连：{reply}");
        assert_eq!(
            reply["request_id"], "r-1",
            "回执必须原样带回 request_id，扩展才能把 accepted 对应到具体那次下载：{reply}"
        );
        let log = reply["log"].as_str().expect("log path");
        assert!(
            std::path::Path::new(log).exists(),
            "job log should exist: {log}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_reports_when_the_download_process_exits() {
        let dir = std::env::temp_dir().join(format!("dlm-b2-done-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (tx, rx) = std::sync::mpsc::channel();
        let mut host = Host::new(config(&dir)).with_notify(Arc::new(move |bytes| {
            let _ = tx.send(bytes);
        }));
        let reply: Value = serde_json::from_slice(
            &host.handle(br#"{"op":"download","url":"https://example.invalid/x","name":"x.bin","request_id":"r-1"}"#),
        )
        .unwrap();
        assert_eq!(reply["op"], "accepted", "{reply}");
        let frame = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("done frame");
        let done: Value = serde_json::from_slice(&frame).unwrap();
        assert_eq!(done["op"], "done", "{done}");
        assert_eq!(done["job"], reply["job"]);
        assert!(done["ok"].is_boolean(), "done 必须带退出结论：{done}");
        assert_eq!(done["log"], reply["log"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn progress_lines_are_parsed_and_other_lines_are_not() {
        let (percent, done, total, speed) =
            parse_progress("45.2%  21.7 MiB/48.0 MiB  3.1 MiB/s  x4  dup 5.5%")
                .expect("progress line");
        assert!((percent - 45.2).abs() < 1e-9);
        assert_eq!(total, 48 * 1_048_576);
        assert!((done as i64 - (21.7 * 1_048_576.0) as i64).abs() <= 1);
        assert!((speed - 3.1 * 1_048_576.0).abs() < 1.0);
        assert!(parse_progress("下载已完成  目标：x  全长 4 B").is_none());
        assert!(parse_progress("").is_none());
    }

    #[test]
    fn cancel_unknown_job_is_refused() {
        let mut host = Host::new(config(&std::env::temp_dir()));
        let reply: Value =
            serde_json::from_slice(&host.handle(br#"{"op":"cancel","job":"nope"}"#)).unwrap();
        assert_eq!(reply["op"], "cancel");
        assert_eq!(reply["ok"], false);
    }

    #[test]
    fn derive_name_from_url_shapes() {
        assert_eq!(derive_name("https://x/a.bin"), "a.bin");
        assert_eq!(derive_name("https://x/"), "download.bin");
        assert_eq!(derive_name("https://x/dir/"), "download.bin");
        assert_eq!(
            derive_name("https://x/a%20b.zip"),
            "a%20b.zip",
            "不做百分号解码"
        );
        assert_eq!(
            derive_name("https://x/a:b"),
            "download.bin",
            "冒号会被队列名闸拒"
        );
        assert_eq!(derive_name("https://x/a?x=1"), "a");
    }

    #[test]
    fn host_sends_cookieless_downloads_to_the_queue() {
        let (port, handle) = one_shot_stub(r#"{"ok":true,"id":"q-1"}"#);
        let dir = std::env::temp_dir().join(format!("dlm-b10-queue-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut host = Host::new(HostConfig {
            gui_endpoint: Some(endpoint_file(&dir, port)),
            dlm_exe: dir.join("no-such-dlm.exe"),
            ..config(&dir)
        });
        let reply: Value = serde_json::from_slice(
            &host.handle(br#"{"op":"download","url":"https://example.invalid/a.bin"}"#),
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(reply["op"], "accepted", "{reply}");
        assert_eq!(reply["mode"], "queue", "{reply}");
        assert_eq!(reply["id"], "q-1");
        let _ = fs::remove_dir_all(&dir);
    }

    /// **E16**：队列任务的「继续」必须真的打到 `POST /api/resume`，并把回执转回扩展。
    ///
    /// 这条用例钉的是"扩展够不到 GUI 的 HTTP，所以宿主必须代转"这个事实。
    /// 少了它，扩展面板上的「继续」按钮就是装饰 —— 点下去什么都不发生。
    #[test]
    fn e16_resume_forwards_a_queue_id_to_the_gui() {
        let (port, handle) = one_shot_stub(r#"{"ok":true}"#);
        let dir = std::env::temp_dir().join(format!("dlm-e16-resume-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut host = Host::new(HostConfig {
            gui_endpoint: Some(endpoint_file(&dir, port)),
            dlm_exe: dir.join("no-such-dlm.exe"),
            ..config(&dir)
        });
        let reply: Value =
            serde_json::from_slice(&host.handle(br#"{"op":"resume","queue":"q-42"}"#)).unwrap();
        handle.join().unwrap();
        assert_eq!(reply["op"], "resume", "{reply}");
        assert_eq!(reply["mode"], "queue", "{reply}");
        assert_eq!(reply["queue"], "q-42", "{reply}");
        assert_eq!(reply["ok"], true, "{reply}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// **E16**：队列不可达时，「继续」必须**明确失败**，不许悄悄退化成重投。
    ///
    /// 悄悄重投会多下一个文件，而用户以为自己只是点了"继续"。
    /// 判据：没有端点文件 ⇒ 回执是 `op:error`，且**没有** `mode:queue` 的成功形状。
    /// **`/api/tasks` 回的是裸数组** —— 照 `{"tasks":[…]}` 读会永远拿到空列表。
    ///
    /// 这条用的就是真 GUI 上抓下来的形状（2026-11-29 实测 `/api/tasks` 的返回）。
    #[test]
    fn the_tasks_payload_is_a_bare_array_not_an_object() {
        let live = r#"[{"id":"h1","url":"https://example.com/big.bin","name":"big.bin",
            "status":"running","progress":25.0,"total_len":1000,"delivered":250,
            "segments":[],"created_at":1,"updated_at":2}]"#;
        let compact = Host::compact_tasks_for_test(live);
        assert_eq!(compact.len(), 1, "裸数组也要认：{compact:?}");
        assert_eq!(compact[0]["id"], "h1");
        assert_eq!(compact[0]["progress"], 25.0);
        assert_eq!(compact[0]["total_len"], 1000);

        // 将来接口若包了一层也要认
        let wrapped = format!(r#"{{"tasks":{live}}}"#);
        assert_eq!(Host::compact_tasks_for_test(&wrapped).len(), 1);

        // 不认识的状态要滤掉（扩展只关心这五种）
        let odd = r#"[{"id":"x","status":"archived"}]"#;
        assert!(Host::compact_tasks_for_test(odd).is_empty());

        // 坏 JSON 给空表，不炸
        assert!(Host::compact_tasks_for_test("不是 json").is_empty());
    }

    #[test]
    fn e16_resume_without_a_reachable_queue_fails_instead_of_redelivering() {
        let dir = std::env::temp_dir().join(format!("dlm-e16-noqueue-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut host = Host::new(HostConfig {
            gui_endpoint: None,
            dlm_exe: dir.join("no-such-dlm.exe"),
            ..config(&dir)
        });
        let reply: Value =
            serde_json::from_slice(&host.handle(br#"{"op":"resume","queue":"q-42"}"#)).unwrap();
        assert_eq!(reply["op"], "error", "{reply}");
        assert!(
            reply.get("mode").is_none(),
            "失败回执不该带 mode:queue，否则扩展会当成成功：{reply}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// **E16**：直连任务（没有队列 id）的「继续」是**重投**，回执要明写 `mode:redeliver`。
    ///
    /// 它与队列续传是两回事：队列续传是同一个任务被推回 `queued`；
    /// 重投是重新起一个 `dlm.exe`，靠同名目标旁的 `.dlm.json` 让它自己判 `Resume`。
    /// 回执不区分这两者，扩展就没法给用户不同的文案。
    #[test]
    fn e16_resume_without_a_queue_id_is_flagged_as_a_redelivery() {
        let dir = std::env::temp_dir().join(format!("dlm-e16-redeliver-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // 用一个必然启动失败的可执行文件：这里只验"分流到了 download 那条路"，
        // 不验真的下起来（那需要网络）。
        let mut host = Host::new(HostConfig {
            gui_endpoint: None,
            dlm_exe: dir.join("no-such-dlm.exe"),
            ..config(&dir)
        });
        let reply: Value = serde_json::from_slice(
            &host.handle(br#"{"op":"resume","url":"https://example.invalid/a.bin"}"#),
        )
        .unwrap();
        // 起不来 ⇒ error，但**不能**是 cancel/未知任务那类错误：
        // 它必须走到 download 那条路才发现可执行文件不存在。
        assert_eq!(reply["op"], "error", "{reply}");
        assert!(
            reply["message"].as_str().unwrap_or("").contains("dlm"),
            "错误应来自启动 dlm 失败，而不是分流错：{reply}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// **E16 / A 方案**：重投**不许**走队列，必须强制直连。
    ///
    /// 这条用例是 A 方案的判据。它构造一个**可达**的队列桩，
    /// 然后断言重投**没有**落到队列上 —— 回执不是 `mode:queue`。
    ///
    /// 为什么必须这样：直连任务的落点是宿主的 `download_dir`，断点文件在那里；
    /// 队列的落点是 `dlm-gui --out-dir`，是另一个目录。重投若走队列，
    /// 就会在另一个目录从 0 开始下，而用户以为自己只是点了「继续」。
    /// 实测见过（2026-11-12）：原任务 `out2\` 有 8 MB 半截，重投却下到 `out\`。
    ///
    /// 判据写法：桩**会**返回 `{"ok":true,"id":"q-9"}`。如果代码还在走队列，
    /// 回执就会是 `mode:queue` + `id:q-9`，断言当场红。
    #[test]
    fn e16_redelivery_skips_the_queue_even_when_it_is_reachable() {
        let (port, handle) = one_shot_stub(r#"{"ok":true,"id":"q-9"}"#);
        let dir = std::env::temp_dir().join(format!("dlm-e16-skipq-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut host = Host::new(HostConfig {
            // 队列可达 —— 这正是要证明"即使可达也不去"的前提。
            gui_endpoint: Some(endpoint_file(&dir, port)),
            dlm_exe: dir.join("no-such-dlm.exe"),
            ..config(&dir)
        });
        let reply: Value = serde_json::from_slice(
            &host.handle(br#"{"op":"resume","url":"https://example.invalid/a.bin"}"#),
        )
        .unwrap();
        // 桩只会被 accept 一次；如果重投走了队列，它会被消费掉。
        // 这里不 join（可能没被连接），但断言足以说明问题。
        assert_ne!(
            reply["mode"], "queue",
            "重投绝不能被队列接走 —— 那会换落点、断点文件找不到、从 0 重下：{reply}"
        );
        assert!(reply.get("id").is_none(), "不该有队列 id：{reply}");
        drop(handle);
        let _ = fs::remove_dir_all(&dir);
    }

    /// **2026-11-27 改写了这条用例。**
    ///
    /// 它以前叫 `host_keeps_cookie_downloads_on_the_direct_path`，断言
    /// 「带 Cookie 必须直连，且不许碰队列端点」—— 也就是说，**它把这次要修的 bug
    /// 当成了规格**：正因为带 Cookie 的下载被挡在队列外，桌面端才什么都看不见。
    ///
    /// 规矩没有变，只是适用的对象换了：**HLS 仍然不许进队列**（队列没有 `--hls`，
    /// 也不能把不可续传的分片序列伪装成一个可续传的普通文件）。
    /// 保留原用例里那个有价值的「端点一次都没被连」探针，只是换到 HLS 身上。
    #[test]
    fn host_keeps_hls_downloads_off_the_queue_endpoint() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let dir = std::env::temp_dir().join(format!("dlm-b3b-hls-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut host = Host::new(HostConfig {
            gui_endpoint: Some(endpoint_file(&dir, port)),
            ..config(&dir)
        });
        let reply: Value = serde_json::from_slice(
            &host.handle(br#"{"op":"download","url":"https://example.invalid/a.m3u8","hls":true}"#),
        )
        .unwrap();
        assert_eq!(reply["mode"], "direct", "HLS 必须直连：{reply}");
        assert_eq!(reply["reason"], DIRECT_HLS, "{reply}");
        listener.set_nonblocking(true).unwrap();
        assert!(
            listener.accept().is_err(),
            "HLS 时不许碰队列端点（队列没有 --hls）"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_falls_back_to_direct_when_the_queue_endpoint_is_unreachable() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let dir = std::env::temp_dir().join(format!("dlm-b10-down-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut host = Host::new(HostConfig {
            gui_endpoint: Some(endpoint_file(&dir, port)),
            ..config(&dir)
        });
        let reply: Value = serde_json::from_slice(
            &host.handle(br#"{"op":"download","url":"https://example.invalid/a.bin"}"#),
        )
        .unwrap();
        assert_eq!(reply["mode"], "direct", "端点连不上要回退：{reply}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hls_downloads_skip_the_queue_and_stay_direct() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let dir = std::env::temp_dir().join(format!("dlm-b3b-hls-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut host = Host::new(HostConfig {
            gui_endpoint: Some(endpoint_file(&dir, port)),
            ..config(&dir)
        });
        let reply: Value = serde_json::from_slice(
            &host.handle(br#"{"op":"download","url":"https://example.invalid/a.m3u8","hls":true}"#),
        )
        .unwrap();
        assert_eq!(reply["mode"], "direct", "HLS 必须直连：{reply}");
        listener.set_nonblocking(true).unwrap();
        assert!(listener.accept().is_err(), "HLS 不许碰队列端点");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_returns_queue_rejection_without_falling_back() {
        let (port, handle) = one_shot_stub(r#"{"ok":false,"error":"nope"}"#);
        let dir = std::env::temp_dir().join(format!("dlm-b10-reject-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut host = Host::new(HostConfig {
            gui_endpoint: Some(endpoint_file(&dir, port)),
            dlm_exe: dir.join("no-such-dlm.exe"),
            ..config(&dir)
        });
        let reply: Value = serde_json::from_slice(
            &host.handle(br#"{"op":"download","url":"https://example.invalid/a.bin"}"#),
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(reply["op"], "error", "{reply}");
        assert_eq!(
            reply["message"], "nope",
            "队列明确拒绝时不许回退直连：{reply}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
    /// **失败的版本上报不许记账**（2026-11-18 修的 bug）。
    ///
    /// 撞上的序列：浏览器先起来 → 扩展 ping → 宿主记账 → 发 HTTP 时 GUI 还没起来（失败）
    /// → 用户随后打开 GUI → 扩展再 ping → 被去重挡掉 → **这个版本永远送不出去**。
    ///
    /// 表现就是用户说的"浏览器扩展检测不是很稳定"：明明扩展在跑，组件页一直显示"未知"。
    ///
    /// 这条用例造两个服务端：第一个 **拒连**（端口关着），第二个正常收。
    /// 判据：第一次失败后再 ping **必须**重发，且最终那个版本要送到。
    #[test]
    fn a_failed_version_report_is_retried_on_the_next_ping() {
        use std::net::TcpListener;
        let dir = std::env::temp_dir().join(format!("dlm-ext-retry-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 1) 先指向一个**没人听**的端口：这次上报必然失败。
        let dead_port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
            // l 在这里被 drop，端口随即关闭
        };
        let mut host = Host::new(HostConfig {
            gui_endpoint: Some(endpoint_file(&dir, dead_port)),
            dlm_exe: dir.join("no-such-dlm.exe"),
            ..config(&dir)
        });
        let _ = host.handle(br#"{"op":"ping","ext_version":"0.2.12"}"#);
        assert_eq!(
            host.last_ext_version, None,
            "发送失败就不许记账，否则这个版本会被去重永久挡掉"
        );

        // 2) 换成真的收得下的服务端，再 ping 同一个版本：必须重发。
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&seen);
        let stub = std::thread::spawn(move || {
            use std::io::{Read as _, Write as _};
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap();
            sink.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buf[..n]).to_string());
            let body = r#"{"ok":true}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });
        host.config.gui_endpoint = Some(endpoint_file(&dir, port));
        let _ = host.handle(br#"{"op":"ping","ext_version":"0.2.12"}"#);
        stub.join().unwrap();

        let requests = seen.lock().unwrap().clone();
        assert_eq!(requests.len(), 1, "失败过的版本必须重发：{requests:?}");
        assert!(requests[0].contains("0.2.12"), "送到的是同一个版本");
        assert_eq!(
            host.last_ext_version.as_deref(),
            Some("0.2.12"),
            "成功了才记账"
        );

        // 3) 成功之后再 ping 同一版本：这时才该去重。
        let _ = host.handle(br#"{"op":"ping","ext_version":"0.2.12"}"#);
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "成功记账之后同一版本不该重复上报"
        );

        let _ = fs::remove_dir_all(dir);
    }
    /// 起一个会把**请求正文**记下来的桩：断言 cookie 真的随请求进了 GUI。
    ///
    /// 只回一个 `{"ok":true}` 是不够的 —— 那样测不出 cookie 有没有被带上去，
    /// 而"带上去"正是这次修复的全部内容。
    #[cfg(not(target_os = "macos"))]
    fn capture_stub(
        response: &'static str,
    ) -> (
        u16,
        std::sync::Arc<std::sync::Mutex<String>>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let sink = std::sync::Arc::clone(&seen);
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // reqwest 的头与正文可能分两个包到达；读到超时为止再拼起来。
            stream
                .set_read_timeout(Some(std::time::Duration::from_millis(300)))
                .unwrap();
            let mut acc = String::new();
            let mut buf = [0u8; 4096];
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => acc.push_str(&String::from_utf8_lossy(&buf[..n])),
                    Err(_) => break,
                }
                if acc.contains("\r\n\r\n") && acc.len() > acc.find("\r\n\r\n").unwrap() + 4 {
                    break;
                }
            }
            *sink.lock().unwrap() = acc;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response.len(),
                response
            )
            .unwrap();
        });
        (port, seen, handle)
    }

    /// 自动拉起的判定规则（纯函数）。
    ///
    /// 语义要说清，否则实现时很容易做成"抑制 = 从不拉起"：
    /// **抑制的是"反复"，不是"首次"**。
    #[test]
    fn auto_launch_is_suppressed_within_the_cooldown_only() {
        // 从没拉过 ⇒ 拉
        assert!(should_auto_launch(1_000, None, true, 300));
        // 冷却窗口内 ⇒ 不拉
        assert!(!should_auto_launch(1_100, Some(1_000), true, 300));
        // 刚过窗口 ⇒ 拉
        assert!(should_auto_launch(1_300, Some(1_000), true, 300));
        // 关掉"抑制" ⇒ 窗口内也照拉
        assert!(should_auto_launch(1_100, Some(1_000), false, 300));
        // 时钟回拨（时间戳比现在还大）⇒ 当成很久以前，别把用户永久锁死
        assert!(should_auto_launch(1_000, Some(99_999), true, 300));
    }

    /// 时间戳的读写：文件不在 / 内容坏掉都当"没拉过"。
    #[test]
    fn the_autolaunch_stamp_round_trips_and_tolerates_garbage() {
        let dir = std::env::temp_dir().join(format!("dlm-stamp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("gui").join("autolaunch.stamp");

        assert_eq!(read_stamp(&path), None, "文件不在就是没拉过");
        write_stamp(&path, 12345).unwrap();
        assert_eq!(read_stamp(&path), Some(12345));

        fs::write(&path, b"not json").unwrap();
        assert_eq!(
            read_stamp(&path),
            None,
            "坏文件不许 panic，也不许当成最近拉过"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// 端点文件里没有 pid（很老的版本写的）⇒ 不能当成"新进程起来了"。
    #[test]
    fn an_endpoint_without_a_pid_is_not_treated_as_new() {
        let dir = std::env::temp_dir().join(format!("dlm-ep-pid-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("endpoint.json");

        fs::write(&path, r#"{"port":1,"token":"t"}"#).unwrap();
        assert_eq!(endpoint_pid(&path), None);
        fs::write(&path, r#"{"port":1,"token":"t","pid":4242}"#).unwrap();
        assert_eq!(endpoint_pid(&path), Some(4242));

        let _ = fs::remove_dir_all(&dir);
    }

    /// 无法拉起时（这里没有 gui.exe）必须**快速返回 false 并且已经记账** ——
    /// 记账是关键：否则 GUI 起不来时每次下载都会再试一次，把屏幕刷成一串窗口。
    #[test]
    fn a_failed_autolaunch_still_burns_the_cooldown() {
        let dir = std::env::temp_dir().join(format!("dlm-autolaunch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // 端点文件先放着（内容能不能用无所谓，函数在拉不起来时会退出）。
        // 注意必须**配进 config**：`ensure_gui` 在没有端点时会直接放弃、不记账。
        let ep = endpoint_file(&dir, 1);
        let host = Host::new(HostConfig {
            gui_endpoint: Some(ep),
            ..config(&dir)
        });
        // gui_exe 指向一个不存在的路径（测试脚手架就是 dir/dlm-gui.exe）
        assert!(!host.ensure_gui(), "没有 gui.exe 时必须说没拉起来");

        let stamp = dir.join("gui").join("autolaunch.stamp");
        assert!(
            read_stamp(&stamp).is_some(),
            "失败也要记账，否则会被每次下载反复重试"
        );

        // 再来一次：冷却窗口内必须直接放弃，不再尝试
        let before = read_stamp(&stamp);
        assert!(!host.ensure_gui());
        assert_eq!(read_stamp(&stamp), before, "冷却窗口内不该刷新时间戳");

        // 关掉抑制之后，即使窗口内也该再试一次。
        //
        // 这里用"戳被刷新"当"真的试过"的证据：先把戳改到一个远古值，调用后它应当变成
        // 当前时间。为什么不用 assert_ne 比原值 —— 三次调用都发生在同一秒里，
        // 时间戳本来就一样，比不出差别（第一版就是这么写错的）。
        fs::write(
            dir.join("settings.json"),
            r#"{"suppress_auto_launch": false}"#,
        )
        .unwrap();
        write_stamp(&stamp, 1).unwrap();
        let host2 = Host::new(HostConfig {
            gui_endpoint: Some(dir.join("endpoint.json")),
            ..config(&dir)
        });
        assert!(!host2.ensure_gui(), "仍然起不来，但不该是「被抑制」挡住的");
        assert!(
            read_stamp(&stamp).is_some_and(|t| t > 1),
            "关掉抑制后应当越过冷却闸、重新尝试并刷新时间戳"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// **2026-11-27 的修复本体**：带 Cookie 的下载必须进队列。
    ///
    /// 以前的条件是 `cookie.is_none() && !hls` 才走队列，于是**几乎全部真实下载**
    /// （浏览器每次都带 cookie）都走了直连，桌面端窗口永远看不到它们。
    #[cfg(target_os = "macos")]
    #[test]
    fn a_cookie_download_stays_in_the_direct_host_on_macos() {
        let dir = std::env::temp_dir().join(format!("dlm-host-mac-cookie-{}", std::process::id()));
        let mut host = Host::new(config(&dir));
        let reply = host.handle(
            br#"{"op":"download","url":"https://example.test/a.bin","cookie":"session=test"}"#,
        );
        let reply: Value = serde_json::from_slice(&reply).unwrap();
        assert_eq!(reply["mode"], "direct", "{reply}");
        assert_eq!(reply["reason"], "cookie-direct", "{reply}");
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn a_cookie_download_goes_into_the_queue_with_its_cookie() {
        let dir = std::env::temp_dir().join(format!("dlm-cookie-queue-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let (port, seen, handle_thread) = capture_stub(r#"{"ok":true,"id":"t-9"}"#);
        let mut cfg = config(&dir);
        cfg.gui_endpoint = Some(endpoint_file(&dir, port));
        let mut host = Host::new(cfg);

        let reply: Value = serde_json::from_slice(&host.handle(
            br#"{"op":"download","url":"https://example.invalid/c.bin","cookie":"sid=abc123"}"#,
        ))
        .unwrap();
        handle_thread.join().unwrap();

        assert_eq!(
            reply["mode"], "queue",
            "带 cookie 的下载必须进队列，否则桌面端又看不见了：{reply}"
        );
        assert_eq!(reply["id"], "t-9");
        let request = seen.lock().unwrap().clone();
        assert!(
            request.contains("sid=abc123"),
            "cookie 必须随请求交给 GUI（它负责加密落盘），实际请求：{request}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// **直连必须说明原因** —— 2026-11-27 那条故障的回归守卫。
    ///
    /// 直连是起一个独立的 `dlm.exe`，桌面端窗口完全看不见它。回复里没有 `reason` 的话，
    /// 扩展只能静默，用户看到的就是"扩展里有进度、软件里什么都没有"，无从判断。
    #[test]
    fn a_direct_download_says_why_it_is_not_in_the_window() {
        let dir = std::env::temp_dir().join(format!("dlm-direct-note-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        // 端点文件不存在 ⇒ 队列不可达，必须报出来，且细原因可区分。
        let mut host = Host::new(config(&dir));
        let reply: Value = serde_json::from_slice(
            &host.handle(br#"{"op":"download","url":"https://example.invalid/a.bin"}"#),
        )
        .unwrap();
        assert_eq!(reply["mode"], "direct", "{reply}");
        assert_eq!(
            reply["reason"], DIRECT_QUEUE_DOWN,
            "队列不可达必须说出来，否则用户以为下载进了窗口：{reply}"
        );
        assert_eq!(
            reply["detail"], "no-endpoint",
            "细原因要能区分「没配端点」和「端点文件丢了」：{reply}"
        );

        // 带 Cookie 也一样：队列不可达时照样降级直连，但理由只能是"队列不可达"。
        // 报成 cookie 会把人引去查一个其实没坏的东西。
        let mut host = Host::new(config(&dir));
        let reply: Value = serde_json::from_slice(&host.handle(
            br#"{"op":"download","url":"https://example.invalid/c.bin","cookie":"sid=abc"}"#,
        ))
        .unwrap();
        assert_eq!(reply["mode"], "direct", "{reply}");
        assert_eq!(reply["reason"], DIRECT_QUEUE_DOWN, "{reply}");

        // HLS：**队列开着也不进队列** —— 队列没有 --hls，也不能把分片序列伪装成
        // 一个可续传的普通文件。这条要证明是"按规则直连"，不是"队列坏了"。
        let (port, handle_thread) = one_shot_stub(r#"{"ok":true,"id":"t-1"}"#);
        let mut cfg = config(&dir);
        cfg.gui_endpoint = Some(endpoint_file(&dir, port));
        let mut host = Host::new(cfg);
        let reply: Value = serde_json::from_slice(
            &host.handle(br#"{"op":"download","url":"https://example.invalid/d.m3u8","hls":true}"#),
        )
        .unwrap();
        // 桩**不许 join**：HLS 根本不会去连，那个线程会永远卡在 accept() 上，
        // join 就是死锁。直接丢掉句柄 —— 用例结束进程也就退了。
        drop(handle_thread);
        assert_eq!(reply["mode"], "direct", "{reply}");
        assert_eq!(reply["reason"], DIRECT_HLS, "{reply}");

        // 反过来：真进了队列就不许有 reason —— 那会让人以为它不在窗口里。
        let dir2 = dir.join("queued");
        fs::create_dir_all(&dir2).unwrap();
        let (port, handle_thread) = one_shot_stub(r#"{"ok":true,"id":"t-2"}"#);
        let mut cfg = config(&dir2);
        cfg.gui_endpoint = Some(endpoint_file(&dir2, port));
        let mut host = Host::new(cfg);
        let reply: Value = serde_json::from_slice(
            &host.handle(br#"{"op":"download","url":"https://example.invalid/e.bin"}"#),
        )
        .unwrap();
        handle_thread.join().unwrap();
        assert_eq!(reply["mode"], "queue", "{reply}");
        assert!(
            reply.get("reason").is_none(),
            "进了队列就不该带 reason：{reply}"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
