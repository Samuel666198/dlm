//! C1 产品层队列（本地 Web UI 的后端）：任务存储、状态、进度、原子写。
//!
//! 队列**不存 Cookie**；认证下载继续走 B2 的一任务一进程入口。这里只接 public 直链。

use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::actions::CompletionAction;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Queued,
    Running,
    Pausing,
    Paused,
    Done,
    Failed,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Pausing => "pausing",
            Self::Paused => "paused",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    /// 视频任务（派发时加 `--video`，交给 yt-dlp）。
    ///
    /// `serde(default)` 是**必须的**：0.7.5 及更早的 `queue.json` 没有这一位，
    /// 没有默认值就会整个队列读不出来（用户的下载历史全丢）。
    #[serde(default)]
    pub video: bool,
    pub id: String,
    pub url: String,
    pub name: String,
    pub referer: Option<String>,
    pub status: TaskStatus,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    pub log: PathBuf,
    pub created_at: u64,
    pub updated_at: u64,
    /// Unix 秒；`Some` 且未到点 ⇒ 不启动。A3b 的计划任务落在这里。
    pub start_at: Option<u64>,
    /// 配额窗口等待：`Some` 且未到点 ⇒ 不启动；与用户自己的 `start_at` 分开。
    #[serde(default)]
    pub hold_until: Option<u64>,
    /// 完成后动作原始串（`open` / `run:<exe>`）；队列拒绝 `shutdown`。
    #[serde(default)]
    pub on_complete: Option<String>,
    /// 已经自动重试过几轮（P1）。`--max-task-retries` 拿它比上限；用户手动“继续”不重置它，
    /// 只有重新入队（新任务）才从 0 起算 —— 否则手动点一次就能无限绕过上限。
    #[serde(default)]
    pub attempts: u32,
    /// 落点目录。`None` = 用全局默认（`RuntimeTuning.out_dir`）。
    ///
    /// **只在规则改过落点时才有值**（0.6.0 规则引擎）。存进队列而不是每次现算，因为：
    /// - 落点是"这个任务的文件在哪"，改名/打开/断点续传都靠它，不能在下载中途换；
    /// - 先入队、后改规则时，已经排队/暂停的任务不该被搬家（那会让进度对着两个文件说话）。
    #[serde(default)]
    pub dir: Option<PathBuf>,
    pub total_len: Option<u64>,
    pub delivered: Option<u64>,
    /// 这条任务带凭证（HTTP Cookie），密文在 `gui::secrets` 里，**这里只记事实**。
    ///
    /// 为什么是 bool 而不是把 cookie 塞进结构体：[`crate::state`] 立过「口令不进文件、
    /// 靠结构里没有这个字段保证」。队列要重启后还能续传，所以密文必须落盘，
    /// 但字段留成 bool，`queue.json` 里就永远不可能出现凭证本身。
    #[serde(default)]
    pub needs_secret: bool,
}

impl Task {
    /// 这个任务真正的落点目录：自己钉住的优先，否则回全局默认。
    ///
    /// 所有"取任务落点"的代码都必须经过这里 —— 直接拿 `tuning.out_dir` 会让
    /// 规则命中的任务在进度、打开文件、完成后扫描三处对着**另一个**目录说话。
    pub fn dir_in<'a>(&'a self, default: &'a Path) -> &'a Path {
        self.dir.as_deref().unwrap_or(default)
    }
}

/// 自动重试的退避秒数（P1）。`attempts` 是**已经重试过的轮数**（0 = 还没重试过）。
///
/// `table` 由调用方注入（默认 `[30, 120]`，见 `gui::DEFAULT_RETRY_BACKOFF`），本模块不写死数值 ——
/// 这样集成测试能用 `[1, 1]` 把"重排 → 再跑"这条链路真正走完，而不用真等两分钟。
/// 走到表尾之外给 `None`：再多半是永久错误（404/403/域名没了），继续自动重试只是白烧流量与日志。
pub fn retry_backoff(attempts: u32, table: &[u64]) -> Option<u64> {
    table.get(attempts as usize).copied()
}

/// 队列级全局固定窗口配额（A16）。`window_started_at == 0` = 尚未起算。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaState {
    pub limit: u64,
    pub window_secs: u64,
    pub window_started_at: u64,
    pub used: u64,
}

impl QuotaState {
    pub fn resets_at(&self) -> u64 {
        self.window_started_at
            .saturating_add(self.window_secs.max(1))
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct QueueFile {
    #[serde(default)]
    next_id: u64,
    #[serde(default)]
    tasks: Vec<Task>,
    #[serde(default)]
    quota: Option<QuotaState>,
}

#[derive(Debug)]
pub struct QueueStore {
    path: PathBuf,
    next_id: u64,
    tasks: Vec<Task>,
    quota: Option<QuotaState>,
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl QueueStore {
    pub fn load(path: PathBuf) -> Result<Self> {
        let file = match fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str::<QueueFile>(&text)
                .with_context(|| format!("解析队列文件失败：{}", path.display()))?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => QueueFile::default(),
            Err(err) => {
                return Err(err).with_context(|| format!("读队列文件失败：{}", path.display()));
            }
        };
        Ok(Self {
            path,
            next_id: file.next_id.max(1),
            tasks: file.tasks,
            quota: file.quota,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn tasks(&self) -> &[Task] {
        &self.tasks
    }

    pub fn find(&self, id: &str) -> Option<&Task> {
        self.tasks.iter().find(|t| t.id == id)
    }

    pub fn find_mut(&mut self, id: &str) -> Option<&mut Task> {
        self.tasks.iter_mut().find(|t| t.id == id)
    }

    pub fn quota(&self) -> Option<QuotaState> {
        self.quota
    }

    /// 设/改额度。`limit == 0` 关闭并清掉所有等待；改额度或窗口会把本窗账归零、下次派发起算。
    pub fn set_quota(&mut self, limit: u64, window_secs: u64) -> bool {
        if limit == 0 {
            let had_holds = self.tasks.iter().any(|t| t.hold_until.is_some());
            let changed = self.quota.is_some() || had_holds;
            self.quota = None;
            for task in &mut self.tasks {
                task.hold_until = None;
            }
            return changed;
        }
        let window_secs = window_secs.max(1);
        let changed = self
            .quota
            .is_none_or(|q| q.limit != limit || q.window_secs != window_secs);
        if !changed {
            return false;
        }
        self.quota = Some(QuotaState {
            limit,
            window_secs,
            window_started_at: 0,
            used: 0,
        });
        for task in &mut self.tasks {
            task.hold_until = None;
        }
        true
    }

    /// 推进固定窗口：跨过整窗就清零并释放到点的等待。没有起算（`window_started_at == 0`）时不动。
    pub fn quota_tick(&mut self, now: u64) -> bool {
        let Some(mut quota) = self.quota else {
            return false;
        };
        if quota.window_started_at == 0 {
            return false;
        }
        let window = quota.window_secs.max(1);
        let end = quota.window_started_at.saturating_add(window);
        if now < end {
            return false;
        }
        let elapsed = now - quota.window_started_at;
        let windows = (elapsed / window).max(1);
        quota.window_started_at = quota
            .window_started_at
            .saturating_add(windows.saturating_mul(window));
        quota.used = 0;
        self.quota = Some(quota);
        for task in &mut self.tasks {
            if task.hold_until.is_some_and(|until| until <= now) {
                task.hold_until = None;
            }
        }
        true
    }

    pub fn quota_charge(&mut self, bytes: u64) -> bool {
        let Some(quota) = self.quota.as_mut() else {
            return false;
        };
        if bytes == 0 {
            return false;
        }
        quota.used = quota.used.saturating_add(bytes);
        true
    }

    pub fn quota_hold(&mut self, id: &str, until: u64) -> bool {
        let Some(task) = self.find_mut(id) else {
            return false;
        };
        if task.hold_until == Some(until) {
            return false;
        }
        task.hold_until = Some(until);
        true
    }

    /// 下一次整窗重置的时刻；还没起算 ⇒ `None`。
    pub fn quota_next_reset(&self) -> Option<u64> {
        self.quota
            .filter(|q| q.window_started_at > 0)
            .map(|q| q.resets_at())
    }

    /// 一个任务的覆盖量：断点可读就用段表；成功收尾会删断点，退回读目标文件长度。
    /// `TaskView` 与配额采样共用这一处，避免两套口径。
    pub fn delivered(&self, out_dir: &Path, name: &str) -> Option<u64> {
        delivered(out_dir, name)
    }

    /// 第一次派发带配额的任务时起算本窗（没有任务时窗口不流逝）。
    pub fn quota_start(&mut self, now: u64) -> bool {
        let Some(quota) = self.quota.as_mut() else {
            return false;
        };
        if quota.window_started_at != 0 {
            return false;
        }
        quota.window_started_at = now;
        true
    }

    /// 重启恢复：上次进程已不在，`running` 一律当 `paused`（dlm 断点还在，可恢复）。
    pub fn recover_running(&mut self) -> bool {
        let now = now_secs();
        let mut changed = false;
        for task in &mut self.tasks {
            if matches!(task.status, TaskStatus::Running | TaskStatus::Pausing) {
                task.status = TaskStatus::Paused;
                task.pid = None;
                task.updated_at = now;
                changed = true;
            }
        }
        changed
    }

    pub fn save(&self) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("建队列目录失败：{}", parent.display()))?;
        }
        let file = QueueFile {
            next_id: self.next_id,
            tasks: self.tasks.clone(),
            quota: self.quota,
        };
        let text = serde_json::to_string_pretty(&file).context("序列化队列失败")?;
        let tmp = tmp_path(&self.path);
        fs::write(&tmp, text).with_context(|| format!("写队列临时文件失败：{}", tmp.display()))?;
        // `rename` 在本机（Windows）会替换已存在的目标；先删目标会把"原子替换"拆成
        // "删掉旧文件 + 再改名"两步，崩在中间就丢队列。
        fs::rename(&tmp, &self.path)
            .with_context(|| format!("提交队列文件失败：{}", self.path.display()))?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add(
        &mut self,
        url: &str,
        name: &str,
        referer: Option<String>,
        start_at: Option<u64>,
        on_complete: Option<String>,
        category: Option<&str>,
        log_dir: &Path,
    ) -> Result<Task> {
        self.add_with_dir(
            url,
            name,
            referer,
            start_at,
            on_complete,
            category,
            None,
            log_dir,
        )
    }

    /// 同 [`Self::add`]，但可以**把落点钉住**（规则引擎命中时用）。
    ///
    /// `dir: None` = 跟全局默认走（`add` 就是这样）；`Some` 是"这个任务的文件就在这儿"，
    /// 之后改设置里的保存目录也不会把它搬走。
    #[allow(clippy::too_many_arguments)]
    pub fn add_with_dir(
        &mut self,
        url: &str,
        name: &str,
        referer: Option<String>,
        start_at: Option<u64>,
        on_complete: Option<String>,
        category: Option<&str>,
        dir: Option<PathBuf>,
        log_dir: &Path,
    ) -> Result<Task> {
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://")) {
            bail!("只接受 http/https URL");
        }
        validate_name(name)?;
        let stored_name = match category.filter(|c| !c.is_empty()) {
            Some(category) => {
                ensure!(
                    category
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_'),
                    "分类目录名不合法"
                );
                format!("{category}/{name}")
            }
            None => name.to_string(),
        };
        let now = now_secs();
        let seq = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let id = format!("{}-{seq}", now_millis());
        let task = Task {
            id: id.clone(),
            url: url.to_string(),
            // 新建任务默认不是视频任务；界面/宿主要求视频时再打标记。
            video: false,
            name: stored_name,
            referer: referer.filter(|s| !s.trim().is_empty()),
            status: TaskStatus::Queued,
            pid: None,
            exit_code: None,
            log: log_dir.join(format!("{id}.log")),
            created_at: now,
            updated_at: now,
            start_at,
            hold_until: None,
            on_complete,
            attempts: 0,
            dir,
            total_len: None,
            delivered: None,
            // 凭证由建任务的那一方（HTTP 入口）随后补上：它才知道这次请求带没带 cookie。
            needs_secret: false,
        };
        self.tasks.push(task.clone());
        Ok(task)
    }

    pub fn remove(&mut self, id: &str) -> Option<Task> {
        let pos = self.tasks.iter().position(|t| t.id == id)?;
        Some(self.tasks.remove(pos))
    }
}

/// 队列只接受 `open` / `run:<exe>`；`shutdown` 会一次关掉整台机器，队列可能同时完成多个任务 ⇒ 拒绝。
pub fn validate_on_complete(raw: &str) -> Result<Option<String>> {
    match CompletionAction::from_str(raw) {
        Ok(CompletionAction::Open | CompletionAction::Run(_)) => Ok(Some(raw.to_string())),
        Ok(CompletionAction::Shutdown { .. } | CompletionAction::Hibernate) => {
            // 队列可能同时完成多个任务，一次关机/休眠会打断别的任务。
            // 这是既有裁定，休眠与 shutdown 同等对待（勘误 E9）。
            bail!("队列不支持 shutdown / hibernate，请在 CLI 用 --on-complete")
        }
        Err(err) => bail!("{err}"),
    }
}

/// 按文件名扩展名归类（C3）。只影响 UI 标签/筛选，不改变落盘目录。
pub fn category_for(name: &str) -> &'static str {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return "other";
    };
    match ext.to_ascii_lowercase().as_str() {
        "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "webm" | "m4v" | "mpg" | "mpeg" | "ts"
        | "m2ts" | "3gp" => "video",
        "mp3" | "flac" | "wav" | "aac" | "m4a" | "ogg" | "opus" | "wma" | "aiff" => "audio",
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "iso" | "cab" => "archive",
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" | "epub"
        | "mobi" | "csv" => "document",
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" | "svg" | "tif" | "tiff" | "heic" => {
            "image"
        }
        "exe" | "msi" | "apk" | "dmg" | "pkg" | "deb" | "rpm" | "appimage" => "program",
        _ => "other",
    }
}

pub fn validate_name(name: &str) -> Result<()> {
    if name.trim().is_empty() {
        bail!("文件名不能为空");
    }
    if name == "." || name == ".." {
        bail!("文件名不能是 . 或 ..");
    }
    if name
        .chars()
        .any(|c| c == '/' || c == '\\' || c == ':' || c.is_control())
    {
        bail!("文件名不能含 / \\ : 或控制字符");
    }
    Ok(())
}

pub fn target_path(out_dir: &Path, name: &str) -> PathBuf {
    out_dir.join(name)
}

pub fn state_path(out_dir: &Path, name: &str) -> PathBuf {
    PathBuf::from(format!("{}.dlm.json", target_path(out_dir, name).display()))
}

/// 覆盖量：断点可读就用段表；成功收尾会删断点，退回读目标文件长度。
pub fn delivered(out_dir: &Path, name: &str) -> Option<u64> {
    let (_, covered) = progress(out_dir, name);
    covered.or_else(|| {
        fs::metadata(target_path(out_dir, name))
            .ok()
            .map(|m| m.len())
    })
}

/// 读断点文件，解析成 JSON。没有文件 / 读不动 / 不是 JSON 一律 `None`。
fn read_state(out_dir: &Path, name: &str) -> Option<serde_json::Value> {
    let text = fs::read_to_string(state_path(out_dir, name)).ok()?;
    serde_json::from_str(&text).ok()
}

/// 从断点读 `(total_len, delivered)`；没有/坏文件交 `(None, None)`。
pub fn progress(out_dir: &Path, name: &str) -> (Option<u64>, Option<u64>) {
    let Some(v) = read_state(out_dir, name) else {
        return (None, None);
    };
    let total = v
        .get("validator")
        .and_then(|x| x.get("total_len"))
        .and_then(|x| x.as_u64());
    let delivered =
        interval_rows(&v).map(|rows| rows.iter().map(|(start, end)| end - start + 1).sum::<u64>());
    (total, delivered)
}

/// 断点文件里的已确认覆盖集，形如 `[(start, end), ...]`（**闭区间**，两端都算）。
///
/// 这是「分段情况」的数据来源：以前 `progress()` 把这张表求和成一个百分比就扔了，
/// 于是界面上只能看到"走到哪了"，看不到"哪几段下完了、中间空了多宽"。
///
/// 精度受落盘节奏限制 —— 覆盖集最多每 `STATE_SAVE_MAX_INTERVAL_SECS`（5 秒）写一次，
/// 所以这是**覆盖集**而不是"此刻几条连接各自下到哪"。后者只在引擎内存里。
fn interval_rows(v: &serde_json::Value) -> Option<Vec<(u64, u64)>> {
    let rows = v.get("segments").and_then(|x| x.as_array())?;
    let out: Vec<(u64, u64)> = rows
        .iter()
        .filter_map(|row| {
            let start = row.get("start")?.as_u64()?;
            let end = row.get("end")?.as_u64()?;
            (end >= start).then_some((start, end))
        })
        .collect();
    Some(out)
}

/// 覆盖集**合并后**的区间数（纯展示用）。
///
/// 断点里存的是调度器实际写下的原始行：8 条连接并行推进、中途还会重分片，
/// 一个 10.9 GiB 的文件碎成三五百段是正常的。但**相邻/重叠的那些在条上就是一个整块**，
/// 所以画图时会合并（`segment_bar::spans`）。不合并就出现自相矛盾：
/// 文字说「断点里 353 个区间」、图上看着像一整条 —— 用户 2026-11-27 就是这么问的
/// （「区间是不是分太多了」）。
///
/// 口径：闭区间，`next.start <= current.end` 就算相邻/重叠（与 `segment_bar::spans` 一致）。
pub fn merged_count(rows: &[(u64, u64)]) -> usize {
    let mut sorted: Vec<(u64, u64)> = rows
        .iter()
        // 写反的区间按 min/max 摆正（数据来自文件，不许 panic，也不许算成两块）
        .map(|&(a, b)| if a <= b { (a, b) } else { (b, a) })
        .collect();
    if sorted.is_empty() {
        return 0;
    }
    sorted.sort_unstable();
    let mut count = 1;
    let mut reach = sorted[0].1;
    for (start, end) in sorted.into_iter().skip(1) {
        // `+1`：闭区间相邻（5..=9 与 10..=14）视觉上是连着的，要算一块。
        // 这个口径必须与 `segment_bar::spans` 一致，否则文字和图形又对不上。
        if start > reach.saturating_add(1) {
            count += 1;
        }
        reach = reach.max(end);
    }
    count
}

/// 覆盖集的**合并后总字节数**（口径与 [`merged_count`] 一致）。
pub fn merged_len(rows: &[(u64, u64)]) -> u64 {
    let mut sorted: Vec<(u64, u64)> = rows
        .iter()
        .map(|&(a, b)| if a <= b { (a, b) } else { (b, a) })
        .collect();
    if sorted.is_empty() {
        return 0;
    }
    sorted.sort_unstable();
    let mut total = 0u64;
    let (mut start, mut reach) = sorted[0];
    for (s, e) in sorted.into_iter().skip(1) {
        if s > reach.saturating_add(1) {
            total = total.saturating_add(reach - start + 1);
            start = s;
        }
        reach = reach.max(e);
    }
    total.saturating_add(reach - start + 1)
}

/// 一次**外部进程**留下的下载（浏览器直连、HLS 之类）。
///
/// 桌面端队列里没有它的记录，但断点文件 `<落点>/<名>.dlm.json` 还在，
/// 所以可以被动发现 —— 只读展示，不提供暂停/续传（那是队列任务的语义）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct External {
    pub name: String,
    pub total: u64,
    pub delivered: u64,
    pub segments: Vec<(u64, u64)>,
    /// 它的落点（`<out_dir>/<name>`）。行上用来做悬浮提示。
    pub path: PathBuf,
}

impl External {
    pub fn percent(&self) -> f32 {
        if self.total == 0 {
            return 0.0;
        }
        ((self.delivered as f64 / self.total as f64) * 100.0).clamp(0.0, 100.0) as f32
    }
}

/// 扫落点目录，找出外部进程正在下/下了一半的任务。
///
/// 只认 `*.dlm.json`（dlm 自己的断点），坏文件与没有 total 的跳过；
/// 结果按名字排序，顺序稳定（不然界面每次刷新都在跳）。
pub fn externals(out_dir: &Path) -> Vec<External> {
    let Ok(entries) = fs::read_dir(out_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(file) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(name) = file.strip_suffix(".dlm.json") else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let Some(total) = v
            .get("validator")
            .and_then(|x| x.get("total_len"))
            .and_then(|x| x.as_u64())
            .filter(|t| *t > 0)
        else {
            continue;
        };
        let segments = interval_rows(&v).unwrap_or_default();
        let delivered = merged_len(&segments).min(total);
        out.push(External {
            name: name.to_string(),
            total,
            delivered,
            segments,
            path: out_dir.join(name),
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// 读断点里的 `(total_len, 覆盖集)`；没有 total 或没有文件交 `None`。
///
/// 与 [`progress`] 分开而不是复用它：`progress` 在 `total_len` 缺失时仍然会给出
/// `delivered`（界面对那种残缺文件有既有行为），而画分段条**没有总长就没法归一化**，
/// 只能老实说"没有分段信息"。
pub fn segments(out_dir: &Path, name: &str) -> Option<(u64, Vec<(u64, u64)>)> {
    let v = read_state(out_dir, name)?;
    let total = v
        .get("validator")
        .and_then(|x| x.get("total_len"))
        .and_then(|x| x.as_u64())
        .filter(|t| *t > 0)?;
    Some((total, interval_rows(&v)?))
}

fn tmp_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "queue.json".into());
    path.with_file_name(format!("{name}.tmp"))
}

#[cfg(test)]
mod tests {

    /// **旧队列文件必须还能读**（0.7.5 及更早没有 `video` 这一位）。
    ///
    /// 这条不是"顺手加的"：`queue.json` 是用户的下载历史。加字段忘了 `serde(default)`
    /// 会让整个文件读不出来 —— 用户看到的是"任务全没了"，而且旧版本也回不去。
    #[test]
    fn an_old_queue_without_the_video_flag_still_loads() {
        let old = r#"{"next_id":3,"quota":null,"tasks":[{"id":"1-0","url":"https://x/a.bin","name":"a.bin","referer":null,"status":"queued","pid":null,"exit_code":null,"log":"a.log","created_at":1,"updated_at":1,"start_at":null,"hold_until":null,"on_complete":null,"attempts":0,"dir":null,"total_len":null,"delivered":null}]}"#;
        let mut store: QueueFile = serde_json::from_str(old).expect("旧格式必须还能读");
        assert_eq!(store.tasks.len(), 1);
        assert!(!store.tasks[0].video, "没有这一位就是普通下载");

        // 新格式带上 true，并且能原样回来
        store.tasks[0].video = true;
        let text = serde_json::to_string(&store).expect("序列化");
        let back: QueueFile = serde_json::from_str(&text).expect("反序列化");
        assert!(back.tasks[0].video, "视频标记要能落盘再读回来");
    }

    use super::*;

    /// 合并后的总字节数：重叠不能被重复计。
    #[test]
    fn merged_len_does_not_double_count_overlaps() {
        assert_eq!(merged_len(&[]), 0);
        assert_eq!(merged_len(&[(0, 9)]), 10, "闭区间 0..=9 是 10 字节");
        assert_eq!(merged_len(&[(0, 9), (10, 19)]), 20, "紧邻合成 0..=19");
        assert_eq!(merged_len(&[(0, 9), (5, 14)]), 15, "重叠只算一次：0..=14");
        assert_eq!(merged_len(&[(0, 9), (20, 29)]), 20, "断开各算各的");
        assert_eq!(merged_len(&[(9, 0)]), 10, "写反的区间摆正后照算");
    }

    /// **外部下载要能被发现**（浏览器直连、HLS 那些不进队列的）。
    ///
    /// 判据只看落点目录里的 `*.dlm.json`：那是 dlm 自己的断点，里面有 total 与覆盖集，
    /// 所以不需要改宿主、也不需要让 CLI 写队列。
    #[test]
    fn externals_are_discovered_from_breakpoint_files() {
        let dir = std::env::temp_dir().join(format!("dlm-ext-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 一个正经的断点：总长 1000，已覆盖 0..=99 与 500..=599
        fs::write(
            dir.join("movie.mp4.dlm.json"),
            serde_json::json!({
                "validator": { "total_len": 1000 },
                "segments": [ {"start": 0, "end": 99}, {"start": 500, "end": 599} ]
            })
            .to_string(),
        )
        .unwrap();
        // 坏文件、没有 total 的文件、普通文件：都不许算进来
        fs::write(dir.join("broken.bin.dlm.json"), b"not json").unwrap();
        fs::write(
            dir.join("nototal.bin.dlm.json"),
            serde_json::json!({ "segments": [] }).to_string(),
        )
        .unwrap();
        fs::write(dir.join("plain.txt"), b"hello").unwrap();

        let list = externals(&dir);
        assert_eq!(list.len(), 1, "只该认出那一个正经断点：{list:?}");
        let one = &list[0];
        assert_eq!(one.name, "movie.mp4", "名字要去掉 .dlm.json 后缀");
        assert_eq!(one.total, 1000);
        assert_eq!(one.delivered, 200, "两段各 100 字节");
        assert!((one.percent() - 20.0).abs() < 1e-6);

        let _ = fs::remove_dir_all(&dir);
    }

    /// 覆盖集的合并计数：碎行要按"视觉上几块"来数。
    #[test]
    fn merged_count_counts_blocks_not_raw_rows() {
        assert_eq!(merged_count(&[]), 0, "空覆盖集是 0 块");
        assert_eq!(merged_count(&[(0, 10)]), 1);
        // 相邻（闭区间）与重叠都算同一块
        assert_eq!(merged_count(&[(0, 10), (11, 20)]), 1, "紧邻算一块");
        assert_eq!(merged_count(&[(0, 10), (5, 20)]), 1, "重叠算一块");
        // 中间断开才算两块
        assert_eq!(merged_count(&[(0, 10), (12, 20)]), 2);
        // 乱序输入也要给出同样的答案
        assert_eq!(merged_count(&[(12, 20), (0, 10)]), 2);
        // 被整体包含的行不该让块数变多
        assert_eq!(merged_count(&[(0, 100), (10, 20), (30, 40)]), 1);
        // 逆区间（end < start）摆正后照常算（40..=50 与 0..=10 是两块），不许 panic
        assert_eq!(merged_count(&[(50, 40), (0, 10)]), 2);
    }

    fn temp_queue(tag: &str) -> (PathBuf, QueueStore) {
        let dir = std::env::temp_dir().join(format!("dlm-queue-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("queue.json");
        let store = QueueStore::load(path.clone()).unwrap();
        (dir, store)
    }

    #[test]
    fn add_save_load_roundtrip() {
        let (dir, mut store) = temp_queue("roundtrip");
        let task = store
            .add(
                "https://example.com/a.bin",
                "a.bin",
                Some("https://example.com/".into()),
                None,
                None,
                None,
                &dir,
            )
            .unwrap();
        store.save().unwrap();
        let loaded = QueueStore::load(store.path().to_path_buf()).unwrap();
        let got = loaded.find(&task.id).expect("task survives");
        assert_eq!(got.url, "https://example.com/a.bin");
        assert_eq!(got.name, "a.bin");
        assert_eq!(got.status, TaskStatus::Queued);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn running_becomes_paused_on_recovery() {
        let (dir, mut store) = temp_queue("recover");
        let task = store
            .add(
                "https://example.com/a.bin",
                "a.bin",
                None,
                None,
                None,
                None,
                &dir,
            )
            .unwrap();
        store.find_mut(&task.id).unwrap().status = TaskStatus::Running;
        store.find_mut(&task.id).unwrap().pid = Some(1234);
        assert!(store.recover_running());
        assert_eq!(store.find(&task.id).unwrap().status, TaskStatus::Paused);
        assert_eq!(store.find(&task.id).unwrap().pid, None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rejects_bad_urls_and_names() {
        let (dir, mut store) = temp_queue("bad");
        assert!(
            store
                .add("file:///x", "a.bin", None, None, None, None, &dir)
                .is_err()
        );
        assert!(
            store
                .add(
                    "https://example.com/a",
                    "../a",
                    None,
                    None,
                    None,
                    None,
                    &dir
                )
                .is_err()
        );
        assert!(
            store
                .add("https://example.com/a", "a/b", None, None, None, None, &dir)
                .is_err()
        );
        assert!(
            store
                .add("https://example.com/a", "a:b", None, None, None, None, &dir)
                .is_err()
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn progress_sums_segments_and_reads_total() {
        let (dir, _store) = temp_queue("progress");
        let state = state_path(&dir, "a.bin");
        fs::write(
            &state,
            r#"{"v":1,"validator":{"total_len":100},"segments":[{"start":0,"end":9},{"start":20,"end":29}]}"#,
        )
        .unwrap();
        assert_eq!(progress(&dir, "a.bin"), (Some(100), Some(20)));
        let _ = fs::remove_dir_all(dir);
    }

    /// `segments()` 是「看得见分段」的数据入口：把断点里的覆盖集**原样**交出来。
    ///
    /// 以前这条信息只被 `progress()` 求和成一个百分比就扔了 —— 界面上因此只能显示
    /// "走到哪了"，看不到"哪几段下完了、中间空了多宽"。
    #[test]
    fn segments_surfaces_the_covered_intervals() {
        let (dir, _store) = temp_queue("segments");
        let state = state_path(&dir, "a.bin");
        fs::write(
            &state,
            r#"{"v":1,"validator":{"total_len":100},"segments":[{"start":0,"end":9},{"start":20,"end":29},{"start":50,"end":99}]}"#,
        )
        .unwrap();
        assert_eq!(
            segments(&dir, "a.bin"),
            Some((100, vec![(0, 9), (20, 29), (50, 99)])),
            "三个区间要原样交出来，不能只剩一个总数"
        );

        // 写反的区间不许 panic，也不许反过来吞掉整条数据。
        fs::write(
            &state,
            r#"{"v":1,"validator":{"total_len":10},"segments":[{"start":5,"end":2},{"start":0,"end":1}]}"#,
        )
        .unwrap();
        assert_eq!(segments(&dir, "a.bin"), Some((10, vec![(0, 1)])));

        // 没有 total_len 就没法归一化 —— 老实交 None，让界面说"暂无分段信息"。
        fs::write(
            &state,
            r#"{"v":1,"validator":{},"segments":[{"start":0,"end":1}]}"#,
        )
        .unwrap();
        assert_eq!(segments(&dir, "a.bin"), None);

        // 没有断点文件同理。
        let _ = fs::remove_file(&state);
        assert_eq!(segments(&dir, "a.bin"), None);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn category_rules_are_extension_based_and_default_to_other() {
        let table: &[(&str, &str)] = &[
            ("movie.MP4", "video"),
            ("song.flac", "audio"),
            ("pack.tar.gz", "archive"),
            ("manual.pdf", "document"),
            ("photo.jpeg", "image"),
            ("setup.exe", "program"),
            ("file.bin", "other"),
            ("no-extension", "other"),
            ("trailing.", "other"),
        ];
        for (name, want) in table {
            assert_eq!(category_for(name), *want, "{name}");
        }
    }

    #[test]
    fn remove_returns_the_task() {
        let (dir, mut store) = temp_queue("remove");
        let task = store
            .add(
                "https://example.com/a.bin",
                "a.bin",
                None,
                None,
                None,
                None,
                &dir,
            )
            .unwrap();
        assert_eq!(store.remove(&task.id).unwrap().id, task.id);
        assert!(store.find(&task.id).is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn old_queue_without_quota_or_actions_still_loads() {
        let (dir, _store) = temp_queue("old");
        let path = dir.join("queue.json");
        fs::write(
            &path,
            r#"{"next_id":2,"tasks":[{"id":"1-1","url":"https://x/a","name":"a.bin","referer":null,
                "status":"paused","pid":null,"exit_code":null,"log":"x.log","created_at":1,
                "updated_at":1,"start_at":null,"total_len":null,"delivered":null}]}"#,
        )
        .unwrap();
        let loaded = QueueStore::load(path).unwrap();
        assert!(loaded.quota().is_none());
        assert_eq!(loaded.tasks().len(), 1);
        assert!(loaded.tasks()[0].hold_until.is_none());
        assert!(loaded.tasks()[0].on_complete.is_none());
        assert!(
            loaded.tasks()[0].dir.is_none(),
            "老队列没有 dir 字段 ⇒ 跟全局默认，不读挂"
        );
        let _ = fs::remove_dir_all(dir);
    }

    /// 规则改了落点的任务：落点钉在任务上，存盘读回还是同一个 ——
    /// 否则重启一次，进度、打开文件、完成后扫描就会对着另一个目录说话。
    #[test]
    fn a_pinned_dir_is_kept_and_survives_a_roundtrip() {
        let (dir, mut store) = temp_queue("pinned-dir");
        let pinned = store
            .add_with_dir(
                "https://example.com/a.bin",
                "a.bin",
                None,
                None,
                None,
                None,
                Some(PathBuf::from("E:\\软件")),
                &dir,
            )
            .unwrap();
        assert_eq!(pinned.dir_in(&dir), Path::new("E:\\软件"));
        store.save().unwrap();
        let loaded = QueueStore::load(dir.join("queue.json")).unwrap();
        assert_eq!(
            loaded.find(&pinned.id).unwrap().dir_in(&dir),
            Path::new("E:\\软件")
        );

        // 没钉的照旧跟默认走：`dir_in` 只是"有则用，无则回默认"。
        let plain = store
            .add(
                "https://example.com/b.bin",
                "b.bin",
                None,
                None,
                None,
                None,
                &dir,
            )
            .unwrap();
        assert_eq!(plain.dir_in(Path::new("D:\\dl")), Path::new("D:\\dl"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn quota_window_resets_and_releases_holds() {
        let (dir, mut store) = temp_queue("quota");
        let task = store
            .add(
                "https://example.com/a.bin",
                "a.bin",
                None,
                None,
                None,
                None,
                &dir,
            )
            .unwrap();
        assert!(store.set_quota(1_000, 10));
        assert!(store.quota_start(100));
        assert!(store.quota_charge(600));
        assert!(store.quota_hold(&task.id, 110));
        assert!(!store.quota_tick(105), "窗口未到不许清零");
        assert_eq!(store.quota().unwrap().used, 600);
        assert!(store.quota_tick(110), "到点要推进窗口");
        let q = store.quota().unwrap();
        assert_eq!((q.window_started_at, q.used), (110, 0));
        assert_eq!(
            store.find(&task.id).unwrap().hold_until,
            None,
            "到点释放等待"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn quota_charge_and_disable_roundtrip() {
        let (dir, mut store) = temp_queue("quota-off");
        let task = store
            .add(
                "https://example.com/a.bin",
                "a.bin",
                None,
                None,
                None,
                None,
                &dir,
            )
            .unwrap();
        assert!(!store.quota_charge(5), "没启用时不计账");
        assert!(store.set_quota(1_000, 10));
        assert!(store.quota_start(100));
        assert!(store.quota_charge(5));
        assert_eq!(store.quota().unwrap().used, 5);
        assert!(store.quota_hold(&task.id, 110));
        assert!(store.set_quota(0, 10), "关闭是变化");
        assert!(store.quota().is_none());
        assert_eq!(
            store.find(&task.id).unwrap().hold_until,
            None,
            "关闭要清等待"
        );
        assert!(!store.set_quota(0, 10), "重复关闭不再算变化");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn quota_survives_a_queue_roundtrip() {
        let (dir, mut store) = temp_queue("quota-roundtrip");
        assert!(store.set_quota(4_194_304, 3600));
        assert!(store.quota_start(100));
        assert!(store.quota_charge(123));
        store.save().unwrap();
        let loaded = QueueStore::load(dir.join("queue.json")).unwrap();
        let q = loaded.quota().expect("quota survives");
        assert_eq!(
            (q.limit, q.window_secs, q.window_started_at, q.used),
            (4_194_304, 3600, 100, 123)
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn queue_accepts_open_and_run_but_rejects_shutdown() {
        assert_eq!(
            validate_on_complete("open").unwrap().as_deref(),
            Some("open")
        );
        assert_eq!(
            validate_on_complete("run:C:\\tools\\scan.exe")
                .unwrap()
                .as_deref(),
            Some("run:C:\\tools\\scan.exe")
        );
        let err = validate_on_complete("shutdown:60").unwrap_err().to_string();
        assert!(err.contains("shutdown"), "{err}");
        assert!(validate_on_complete("wat").is_err());
    }

    #[test]
    fn category_dirs_prefix_the_stored_name_without_letting_users_choose_it() {
        let (dir, mut store) = temp_queue("category-dir");
        let task = store
            .add(
                "https://example.com/a.mp4",
                "a.mp4",
                None,
                None,
                None,
                Some("video"),
                &dir,
            )
            .unwrap();
        assert_eq!(task.name, "video/a.mp4");
        assert_eq!(
            target_path(&dir, &task.name),
            dir.join("video").join("a.mp4")
        );
        assert!(
            store
                .add(
                    "https://example.com/a",
                    "a",
                    None,
                    None,
                    None,
                    Some("../evil"),
                    &dir
                )
                .is_err()
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn on_complete_survives_a_queue_roundtrip() {
        let (dir, mut store) = temp_queue("action");
        let task = store
            .add(
                "https://example.com/a.bin",
                "a.bin",
                None,
                None,
                Some("open".to_string()),
                None,
                &dir,
            )
            .unwrap();
        store.save().unwrap();
        let loaded = QueueStore::load(dir.join("queue.json")).unwrap();
        assert_eq!(
            loaded.find(&task.id).unwrap().on_complete.as_deref(),
            Some("open")
        );
        let _ = fs::remove_dir_all(dir);
    }

    /// P1 的退避表：只有表内那几轮给得出间隔，表尾之后把决定权交回用户。
    #[test]
    fn retry_backoff_walks_the_injected_table_and_stops_at_its_end() {
        let default = crate::gui::DEFAULT_RETRY_BACKOFF;
        assert_eq!(retry_backoff(0, default), Some(30), "第一轮 30 秒");
        assert_eq!(retry_backoff(1, default), Some(120), "第二轮 120 秒");
        assert_eq!(retry_backoff(2, default), None, "表尾之后不再自动重试");
        assert_eq!(
            retry_backoff(u32::MAX, default),
            None,
            "越界也不能溢出或回绕"
        );
        assert_eq!(retry_backoff(0, &[]), None, "空表 = 关掉自动重试");
        assert_eq!(
            retry_backoff(1, &[1, 1]),
            Some(1),
            "注入的表说了算：测试能用 1 秒把链路走完"
        );
    }

    /// `attempts` 必须是可缺省的：老队列文件里没有这个字段，读出来得是 0（不是让整份队列失效）。
    #[test]
    fn a_queue_file_without_the_attempts_field_loads_as_zero() {
        let dir = std::env::temp_dir().join(format!("dlm-queue-attempts-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("queue.json");
        // 手写一份"老版本"队列：没有 attempts 字段。
        fs::write(
            &path,
            r#"{"next_id":1,"quota":null,"tasks":[{"id":"1-0","url":"https://x/a","name":"a.bin","referer":null,"status":"queued","pid":null,"exit_code":null,"log":"a.log","created_at":1,"updated_at":1,"start_at":null,"total_len":null,"delivered":null}]}"#,
        )
        .unwrap();
        let store = QueueStore::load(path).unwrap();
        let task = store.find("1-0").expect("老队列要能读出来");
        assert_eq!(task.attempts, 0, "缺字段按 0 起算，不重置也不报错");
        assert!(task.hold_until.is_none());
        let _ = fs::remove_dir_all(dir);
    }
}
