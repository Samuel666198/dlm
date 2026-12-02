//! 设置：`settings.json` 的读写与默认值。
//!
//! ## 文件位置
//!
//! `%LOCALAPPDATA%\dlm\settings.json`，与 `queue.json` 平级。
//!
//! ## 优先级（勘误 E5）
//!
//! **CLI > settings.json > 代码默认**。
//! 例：`--out-dir` 给了就用它，没给才看设置文件，都没有才用 `Downloads`。
//! 设置面板对"被命令行覆盖"的项要显示出来，不能假装生效。
//!
//! ## 向前兼容
//!
//! 每个字段都带 `#[serde(default)]`：老文件缺字段就用默认值，不会整份失效。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// 设置文件名。与 `queue.json` 同目录。
pub const FILE_NAME: &str = "settings.json";

fn default_parallel() -> usize {
    2
}

fn default_theme() -> String {
    "system".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    // ---- 下载 ----
    /// 每个任务的连接数。
    pub connections: usize,
    /// 同时跑几个任务。
    ///
    /// 以前是 `dlm-gui.rs` 里写死的 2 —— 批量粘 50 条时用户没法调。
    /// 现在它是设置项：1 最稳（一次只跑一个），上限 8（再多是给自己的带宽过不去）。
    #[serde(default = "default_parallel")]
    pub max_parallel: usize,
    /// 同一服务器的最大连接数（IDM `226`）。0 = 不限。
    pub per_host_connections: usize,
    /// 默认保存目录。`None` = `%USERPROFILE%\Downloads`。
    pub out_dir: Option<PathBuf>,
    /// 全局限速（KiB/s）。0 = 不限。
    pub max_speed_kib: u64,
    /// 限速计划：`22:00-06:00=512` 这样的行；命中窗口时覆盖上面的全局限速。
    #[serde(default)]
    pub speed_windows: Vec<String>,
    /// 代理：`http://host:port` / `socks5://host:port`；空 = 直连。
    #[serde(default)]
    pub proxy: String,
    /// 按类型分子目录（视频 / 音频 / 压缩包…），规则见 `queue::category_for`。
    ///
    /// 落点从 `out_dir/名字` 变成 `out_dir/视频/名字`。**只影响新任务**：
    /// 已有任务不改落点，否则进度统计会对着两个文件说话。
    pub category_dirs: bool,
    /// 完成后用 Windows Defender 扫一遍（默认关：扫描要占资源）。
    pub scan_after_done: bool,
    /// 重命名模板：{name} {ext} {date} {n}；空 = 原名。
    pub rename_template: String,
    /// 同名冲突：uto（默认，加 (1)）/ skip / overwrite。
    pub on_duplicate: String,
    /// 下载规则：URL 命中就按规则改落点 / 连接数，按顺序**先命中先用**。
    ///
    /// 只在这里存，界面编辑归阶段 4；手改 `settings.json` 与将来界面上改的是同一份数据，
    /// `runner` 每次派发都现读 `RuntimeTuning.rules`，所以存盘后重启即生效。
    #[serde(default)]
    pub rules: Vec<crate::rules::Rule>,
    /// Agent（MCP / CLI）下发下载前是否要先问人。**默认开**。
    ///
    /// 开了之后 Agent 拿到的是一张待确认票据，得回对话里问一句、人点头才真下
    /// （0.6.0 阶段 5 的票据规则）。关掉就是"Agent 想下就下"。
    pub agent_confirm: bool,
    /// 站点抓取模板：**按站点记**（同一站下次打开就是上次那套深度与通配）。
    #[serde(default)]
    pub grab_templates: Vec<crate::grab::Template>,
    /// 夜间批次：限速窗口 + 只在窗口内派发 + 跑完关机，合成一个开关。
    #[serde(default)]
    pub night_batch: crate::gui::batch::NightBatch,

    // ---- 行为 ----
    /// 监视剪贴板里的下载链接。**默认关**（隐私，见设计稿第八节）。
    pub watch_clipboard: bool,
    /// 完成后动作：`""` = 无，`open` / `run:<exe>`。
    pub on_complete: String,
    /// 开机自启（与 `--autostart-install` 同源，这里只反映状态）。
    pub autostart: bool,

    // ---- 界面 ----
    /// 关闭窗口时收进托盘。
    pub close_to_tray: bool,
    /// 侧栏是否收起（只留图标条）。0.7.0 起可切换，状态记忆在这里。
    #[serde(default)]
    pub sidebar_collapsed: bool,
    /// 主题：`system` / `light` / `dark`。0.7.0 起支持深色。
    #[serde(default = "default_theme")]
    pub theme: String,
    /// 收进托盘时提示一次。
    pub tray_hint: bool,
    /// 是否已经提示过（避免每次都说）。与 `tray_hint` 分开，语义才清楚。
    pub tray_hint_shown: bool,

    // ---- 更新 ----
    /// 启动后自动检查更新。**默认开**（用户裁定：默认自动检查）。
    ///
    /// 关掉之后 `gui::run` **不再起检查线程**，一个外网请求都不发 ——
    /// 这是「设置里能关」的实际含义，不能只在界面上打个勾。
    pub auto_check_update: bool,

    /// 抑制「重复自动拉起桌面端」：浏览器下载发现桌面端没开时，只自动打开一次，
    /// 冷却窗口内不再反复拉起。**默认开**（用户 2026-11-27 的决定）。
    ///
    /// 关掉它 = 每次下载只要桌面端没开就去拉一次 —— 适合"我就希望它一直弹出来"的人。
    /// 设为 true 时也不是"从不拉起"：窗口外（默认 5 分钟）照样会打开，
    /// 抑制的是**反复**，不是**首次**。
    #[serde(default = "default_true")]
    pub suppress_auto_launch: bool,
}

/// `#[serde(default)]` 对 bool 的默认值是 `false`，而这里要的是 `true`
/// （老配置文件缺这个字段时，必须落到"抑制重复拉起"，不能悄悄变成每次都拉）。
fn default_true() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            connections: 8,
            max_parallel: default_parallel(),
            per_host_connections: 8,
            suppress_auto_launch: true,
            out_dir: None,
            max_speed_kib: 0,
            speed_windows: Vec::new(),
            proxy: String::new(),
            category_dirs: false,
            scan_after_done: false,
            rename_template: String::new(),
            on_duplicate: "auto".to_string(),
            rules: Vec::new(),
            agent_confirm: true,
            grab_templates: Vec::new(),
            night_batch: crate::gui::batch::NightBatch::default(),
            watch_clipboard: false,
            on_complete: String::new(),
            autostart: false,
            close_to_tray: true,
            sidebar_collapsed: false,
            theme: default_theme(),
            tray_hint: true,
            tray_hint_shown: false,
            auto_check_update: true,
        }
    }
}

/// 「默认保存目录」输入框的解析：留空 = 用兜底（`--out-dir` / 下载文件夹）。
///
/// 为什么不接受相对路径：这个值会被 `queue::target_path` 直接拼到文件名前面，
/// 相对路径的基准是"进程当前目录"—— GUI 的当前目录是哪里没人说得清，
/// 于是下载会落到一个用户找不到的地方。要绝对路径才让"我设了它"有意义。
pub fn parse_out_dir_input(raw: &str) -> Result<Option<PathBuf>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(trimmed);
    if !path.is_absolute() {
        return Err(if cfg!(windows) {
            "要写绝对路径，例如 D:\\Downloads"
        } else {
            "要写绝对路径，例如 /Users/你的用户名/Downloads"
        }
        .to_string());
    }
    Ok(Some(path))
}

impl Settings {
    /// 从 `queue.json` 同目录读。文件不存在或读不懂都用默认值 ——
    /// 设置坏了不该让程序起不来，但**也不该悄悄把用户配的东西当垃圾扔掉**。
    ///
    /// 2026-11-28 用户报「每次软件更新，设置里已经配过的配置会被重置」。查下来：
    /// 这里是 `unwrap_or_default()` —— 任何解析失败都静默变成"全默认"，
    /// 一个字都不记；随后界面一保存，就用这份默认值把好文件覆盖了。
    ///
    /// 现在：解析失败先**原样备份**成 `settings.json.bad`，再在 stderr 说清楚。
    /// 程序照常起来（默认值），但用户的配置还在盘上，可以人工捡回来。
    pub fn load(dir: &Path) -> Self {
        let path = dir.join(FILE_NAME);
        let Ok(raw) = std::fs::read(&path) else {
            return Self::default();
        };
        match serde_json::from_slice::<Self>(&raw) {
            Ok(settings) => settings,
            Err(err) => {
                let backup = path.with_extension("json.bad");
                let note = match std::fs::write(&backup, &raw) {
                    Ok(()) => format!("已备份到 {}", backup.display()),
                    Err(write_err) => {
                        format!("备份失败（{write_err}），原文件仍在 {}", path.display())
                    }
                };
                // stderr 而不是 UI：这一步在任何界面存在之前就跑了。
                eprintln!("dlm-gui: 设置文件解析失败（{err}）；{note}；本次用默认值");
                Self::default()
            }
        }
    }

    /// 原子写：tmp + rename，避免断电留半截文件。
    pub fn save(&self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("建设置目录失败：{}", dir.display()))?;
        let path = dir.join(FILE_NAME);
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)
            .with_context(|| format!("写设置临时文件失败：{}", tmp.display()))?;
        std::fs::rename(&tmp, &path)
            .with_context(|| format!("提交设置文件失败：{}", path.display()))?;
        Ok(())
    }

    /// 实际生效的保存目录：`out_dir` 没设就用 `Downloads`。
    pub fn effective_out_dir(&self) -> PathBuf {
        self.out_dir.clone().unwrap_or_else(|| {
            crate::platform::downloads_dir().unwrap_or_else(|| PathBuf::from("./Downloads"))
        })
    }

    /// 完成后动作是否合法。空串 = 无动作。
    pub fn on_complete_ok(&self) -> bool {
        let s = self.on_complete.trim();
        s.is_empty() || s == "open" || s.starts_with("run:")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_the_documented_ones() {
        let d = Settings::default();
        assert_eq!(d.connections, 8);
        assert_eq!(d.per_host_connections, 8);
        assert_eq!(d.max_speed_kib, 0, "默认不限速");
        assert!(
            !d.watch_clipboard,
            "剪贴板监视默认必须关：里面有密码、验证码、私钥"
        );
        assert!(d.close_to_tray, "关窗收托盘是默认行为");
        assert!(d.tray_hint, "首次收进托盘要提示");
        assert!(!d.tray_hint_shown);
        assert!(d.auto_check_update, "更新检查默认开（用户裁定）");
    }

    /// 老文件缺字段必须能读出来 —— 否则升级一次设置就全丢。
    #[test]
    fn a_settings_file_missing_fields_falls_back_per_field() {
        let dir = std::env::temp_dir().join(format!("dlm-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 只有两个字段的"老版本"文件。
        std::fs::write(
            dir.join(FILE_NAME),
            r#"{"connections":4,"watch_clipboard":true}"#,
        )
        .unwrap();
        let s = Settings::load(&dir);
        assert_eq!(s.connections, 4, "写了的字段要读到");
        assert!(s.watch_clipboard);
        assert_eq!(s.per_host_connections, 8, "没写的字段用默认");
        assert!(s.close_to_tray, "没写的字段用默认");
        assert!(s.rules.is_empty(), "老文件没有 rules ⇒ 空表，不是读挂");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 文件损坏也要能起 —— 设置不该是启动的硬依赖。
    #[test]
    fn a_corrupt_settings_file_yields_defaults_instead_of_failing() {
        let dir = std::env::temp_dir().join(format!("dlm-settings-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let original = b"not json at all";
        std::fs::write(dir.join(FILE_NAME), original).unwrap();
        let s = Settings::load(&dir);
        assert_eq!(s.connections, 8);
        assert!(!s.watch_clipboard);

        // 坏文件要**原样备份**，不能就这么被默认值覆盖掉。
        let backup = dir.join("settings.json.bad");
        assert!(
            backup.is_file(),
            "解析失败必须留下备份：{}",
            backup.display()
        );
        assert_eq!(
            std::fs::read(&backup).unwrap(),
            original,
            "备份要逐字节等于原文件（用户得能从里面把配置捡回来）"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn save_then_load_roundtrips_every_field() {
        let dir = std::env::temp_dir().join(format!("dlm-settings-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let s = Settings {
            connections: 16,
            per_host_connections: 4,
            max_speed_kib: 2048,
            watch_clipboard: true,
            close_to_tray: false,
            on_complete: "open".into(),
            auto_check_update: false,
            ..Default::default()
        };
        s.save(&dir).unwrap();

        let back = Settings::load(&dir);
        assert_eq!(back.connections, 16);
        assert_eq!(back.per_host_connections, 4);
        assert_eq!(back.max_speed_kib, 2048);
        assert!(back.watch_clipboard);
        assert!(!back.close_to_tray);
        assert_eq!(back.on_complete, "open");
        assert!(!back.auto_check_update, "更新检查开关也要落盘、要读回来");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 规则和别的设置一样能存盘、能读回来：它住在 `settings.json` 里，
    /// 不是编译期常量 —— 否则「加一条规则」要重新编译。
    #[test]
    fn rules_roundtrip_through_the_settings_file() {
        let dir = std::env::temp_dir().join(format!("dlm-settings-rules-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let s = Settings {
            rules: vec![crate::rules::Rule {
                pattern: "*/releases/*".into(),
                dir: Some("D:\\软件".into()),
                connections: Some(2),
            }],
            ..Default::default()
        };
        s.save(&dir).unwrap();

        let back = Settings::load(&dir);
        assert_eq!(back.rules.len(), 1);
        assert_eq!(back.rules[0].pattern, "*/releases/*");
        assert_eq!(back.rules[0].dir.as_deref(), Some("D:\\软件"));
        assert_eq!(back.rules[0].connections, Some(2));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn grab_templates_roundtrip_through_the_settings_file() {
        let dir = std::env::temp_dir().join(format!("dlm-settings-grab-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let rules = crate::grab::GrabRules {
            same_host: true,
            depth: 2,
            include: vec!["*.zip".into()],
            exclude: vec!["*sample*".into()],
        };
        let mut s = Settings::default();
        crate::grab::upsert_template(
            &mut s.grab_templates,
            crate::grab::Template::capture("https://a.example/dl/", "素材站", &rules)
                .expect("host 可解析"),
        );
        s.save(&dir).unwrap();

        let back = Settings::load(&dir);
        assert_eq!(back.grab_templates.len(), 1);
        assert_eq!(back.grab_templates[0].host, "a.example");
        assert_eq!(back.grab_templates[0].rules(), rules, "模板要能还原规则");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn on_complete_accepts_only_the_documented_shapes() {
        let mut s = Settings::default();
        assert!(s.on_complete_ok(), "空串 = 无动作，合法");
        s.on_complete = "open".into();
        assert!(s.on_complete_ok());
        s.on_complete = "run:notepad.exe".into();
        assert!(s.on_complete_ok());
        s.on_complete = "shutdown".into();
        assert!(
            !s.on_complete_ok(),
            "shutdown/休眠不进队列设置：队列可能同时完成多个任务（与 validate_on_complete 一致）"
        );
        s.on_complete = "wat".into();
        assert!(!s.on_complete_ok());
    }
}
