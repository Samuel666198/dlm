//! gui 层的单元测试。原本内嵌在 gui.rs 尾部，拆分后单独成文件。

use super::*;

use std::io::Read;

use eframe::egui;

// 测试跨多个子模块，逐个引入。
use super::http::{find_bytes, split_target};
use super::runner::{FinishVerdict, child_args, finish_verdict, quota_slice, retry_decision};
use super::snapshot::TaskView;
use crate::queue::{Task, TaskStatus};

#[test]
fn split_target_keeps_path_and_query_pairs() {
    let (path, query) = split_target("/api/log?id=abc&t=deadbeef");
    assert_eq!(path, "/api/log");
    assert!(query.iter().any(|(k, v)| k == "id" && v == "abc"));
    assert!(query.iter().any(|(k, v)| k == "t" && v == "deadbeef"));
}

#[test]
fn find_bytes_finds_the_header_boundary() {
    assert_eq!(
        find_bytes(b"GET / HTTP/1.1\r\n\r\nbody", b"\r\n\r\n"),
        Some(14)
    );
    assert_eq!(find_bytes(b"none", b"\r\n\r\n"), None);
}

#[test]
fn token_is_hex_and_not_constant() {
    let a = random_token();
    let b = random_token();
    assert_eq!(a.len(), 16);
    assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    assert_ne!(a, b);
}

#[test]
fn quota_slice_prefers_one_slot_when_only_one_slice_fits() {
    assert_eq!(
        quota_slice(MIN_QUOTA_SLICE - 1, 1),
        None,
        "不够一轮预读就不派"
    );
    assert_eq!(quota_slice(MIN_QUOTA_SLICE, 1), Some(MIN_QUOTA_SLICE));
    assert_eq!(quota_slice(MIN_QUOTA_SLICE * 2, 2), Some(MIN_QUOTA_SLICE));
    assert_eq!(
        quota_slice(MIN_QUOTA_SLICE + 10, 2),
        Some(MIN_QUOTA_SLICE + 10),
        "均分不够一份时整份给当前槽位，后续槽位看到 0"
    );
}

/// P3：自启命令最硬的形状要求 —— 路径含空格必须整体带引号，
/// 否则 Windows 把 `C:\Program Files\...` 拆成两段，自启项变成打不开的坏命令。
#[test]
fn autostart_command_quotes_only_when_the_path_has_spaces() {
    let spaced = autostart_command(Path::new(r"C:\Program Files\dlm\dlm-gui.exe"));
    assert_eq!(
        spaced, r#""C:\Program Files\dlm\dlm-gui.exe" --autostart"#,
        "含空格的路径必须整体加引号"
    );
    assert!(
        spaced.starts_with('"') && spaced.ends_with(" --autostart"),
        "引号要包住整条路径、且 --autostart 在引号外：{spaced}"
    );

    let plain = autostart_command(Path::new(r"C:\dlm\dlm-gui.exe"));
    assert_eq!(
        plain, r"C:\dlm\dlm-gui.exe --autostart",
        "不含空格时不加引号（多余引号同样会让某些解析器犯迷糊）"
    );
    assert!(!plain.contains('"'), "{plain}");
}

/// P3：reg 参数逐字钉住 —— 值名、类型、以及"删除用同名"这三件事错了会污染别人的自启项。
#[test]
fn autostart_reg_args_write_and_delete_the_same_named_value() {
    let write = autostart_reg_args(Path::new(r"C:\dlm\dlm-gui.exe"));
    assert_eq!(write[0], "add");
    assert_eq!(
        write[1], r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
        "只碰 HKCU 的 Run 键"
    );
    assert_eq!(write[2], "/v");
    assert_eq!(write[3], AUTOSTART_VALUE);
    assert_eq!(write[4], "/t");
    assert_eq!(write[5], "REG_SZ");
    assert_eq!(write[6], "/d");
    assert_eq!(
        write[7],
        autostart_command(Path::new(r"C:\dlm\dlm-gui.exe"))
    );
    assert_eq!(write[8], "/f", "覆盖同名值，不弹交互提示");

    let remove = autostart_remove_args();
    assert_eq!(remove[0], "delete");
    assert_eq!(remove[1], write[1], "删除必须落在同一个键上");
    assert_eq!(remove[3], write[3], "删除必须用同一个值名");
}

/// P3：端点文件读不懂 / 端口没人听 / token 不对，都不能被当成"已有实例"。
/// 这一格是"陈旧端点文件不阻塞启动"的直接判据。
#[test]
fn probe_existing_instance_says_none_for_every_stale_shape() {
    let dir = std::env::temp_dir().join(format!("dlm-instance-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    // 1) 文件不存在。
    assert!(probe_existing_instance(&dir.join("missing.json")).is_none());

    // 2) 文件存在但不是 JSON。
    let garbage = dir.join("garbage.json");
    fs::write(&garbage, b"not json").unwrap();
    assert!(probe_existing_instance(&garbage).is_none());

    // 3) 端口没人听（挑一个刚释放掉的端口）。
    let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let dead = dir.join("dead.json");
    let endpoint = Endpoint {
        port,
        token: "tok".into(),
        pid: 999_999,
        started_at: 1,
        api: crate::gui::AGENT_API,
    };
    fs::write(&dead, serde_json::to_vec(&endpoint).unwrap()).unwrap();
    assert!(
        probe_existing_instance(&dead).is_none(),
        "端口没人听时必须回 None（否则 GUI 被硬杀后永远起不来）"
    );

    let _ = fs::remove_dir_all(dir);
}
#[test]
fn finish_verdict_maps_every_contract_exit_code_to_one_outcome() {
    let table = DEFAULT_RETRY_BACKOFF; // [30, 120]
    assert_eq!(finish_verdict(Some(0), 0, 2, table), FinishVerdict::Done);
    assert_eq!(
        finish_verdict(Some(3), 0, 2, table),
        FinishVerdict::QuotaWait,
        "码 3 是配额到量，走等待而不是重试"
    );
    assert_eq!(
        finish_verdict(Some(3), 5, 2, table),
        FinishVerdict::QuotaWait,
        "重试额度用完也不影响配额等待：那是两件事"
    );
    assert_eq!(
        finish_verdict(Some(2), 0, 2, table),
        FinishVerdict::Fail,
        "码 2 是参数错，重试必然同样失败"
    );
    assert_eq!(
        finish_verdict(Some(1), 0, 2, table),
        FinishVerdict::Retry { backoff: 30 }
    );
    assert_eq!(
        finish_verdict(Some(1), 1, 2, table),
        FinishVerdict::Retry { backoff: 120 }
    );
    assert_eq!(
        finish_verdict(Some(1), 2, 2, table),
        FinishVerdict::Fail,
        "两轮用完就判失败"
    );
    assert_eq!(
        finish_verdict(Some(1), 0, 0, table),
        FinishVerdict::Fail,
        "上限 0 = 关掉自动重试"
    );
    assert_eq!(
        finish_verdict(None, 0, 2, table),
        FinishVerdict::Fail,
        "被信号打死（没有退出码）不猜，判失败"
    );
    assert_eq!(
        finish_verdict(Some(7), 0, 2, table),
        FinishVerdict::Fail,
        "契约外的退出码不重试"
    );
}

/// P1 的判据表：退避表与用户上限两条合取，谁先耗尽都停。
#[test]
fn retry_decision_stops_at_whichever_limit_runs_out_first() {
    let table = DEFAULT_RETRY_BACKOFF;
    // 默认上限 2：两轮都能重试，第三轮停。
    assert_eq!(
        retry_decision(0, 2, table),
        Some(30),
        "第 1 轮：30 秒后重排"
    );
    assert_eq!(
        retry_decision(1, 2, table),
        Some(120),
        "第 2 轮：120 秒后重排"
    );
    assert_eq!(retry_decision(2, 2, table), None, "第 3 轮：判 failed");

    // 上限 0 = 关掉自动重试：第一轮就不重试，而不是"先等 30 秒再判失败"。
    assert_eq!(retry_decision(0, 0, table), None, "上限 0 必须当场判失败");

    // 上限 1：只有第一轮。
    assert_eq!(retry_decision(0, 1, table), Some(30));
    assert_eq!(retry_decision(1, 1, table), None);

    // 上限比退避表长：退避表那一侧先耗尽，不会出现"等 0 秒"或负数。
    assert_eq!(retry_decision(2, 99, table), None, "退避表只有两档");
    assert_eq!(retry_decision(u32::MAX, u32::MAX, table), None);
}

/// `attempts` 必须原样进 `TaskView`：UI 的“重试 1/2”靠它，别在视图层被吞掉。
#[test]
fn task_view_carries_the_retry_attempt_count() {
    let task = Task {
        video: false,
        id: "1".into(),
        url: "https://example.com/a.bin".into(),
        name: "a.bin".into(),
        referer: None,
        status: TaskStatus::Queued,
        dir: None,
        pid: None,
        exit_code: Some(1),
        log: "a.log".into(),
        created_at: 0,
        updated_at: 0,
        start_at: None,
        hold_until: Some(123),
        on_complete: None,
        attempts: 1,
        total_len: None,
        delivered: None,
        needs_secret: false,
    };
    let view = TaskView::from_task(&task, Path::new("D:/dl"));
    assert_eq!(view.attempts, 1);
    assert_eq!(view.hold_until, Some(123), "等待到点的时间要带出去");
}

#[test]
fn child_args_carry_the_completion_action_and_the_quota_slice() {
    let mut task = Task {
        video: false,
        id: "1".into(),
        url: "https://example.com/a.bin".into(),
        name: "a.bin".into(),
        referer: Some("https://example.com/".into()),
        status: TaskStatus::Queued,
        dir: None,
        pid: None,
        exit_code: None,
        log: "a.log".into(),
        created_at: 0,
        updated_at: 0,
        start_at: None,
        hold_until: None,
        on_complete: None,
        attempts: 0,
        total_len: None,
        delivered: None,
        needs_secret: false,
    };
    let plain: Vec<String> = child_args(&task, None, &RuntimeTuning::default())
        .into_iter()
        .map(|s| s.to_string_lossy().to_string())
        .collect();
    assert!(
        plain
            .windows(2)
            .any(|w| w[0] == "--referer" && w[1] == "https://example.com/")
    );
    assert!(!plain.iter().any(|s| s == "--on-complete"));
    assert!(!plain.iter().any(|s| s == "--max-bytes"));

    task.on_complete = Some("open".into());
    let with_action: Vec<String> = child_args(&task, Some(4096), &RuntimeTuning::default())
        .into_iter()
        .map(|s| s.to_string_lossy().to_string())
        .collect();
    assert!(
        with_action
            .windows(2)
            .any(|w| w[0] == "--on-complete" && w[1] == "open")
    );
    assert!(
        with_action
            .windows(2)
            .any(|w| w[0] == "--max-bytes" && w[1] == "4096")
    );
}

/// **凭证绝不进 argv**：进程列表（`tasklist` / 进程资源管理器）对本机所有用户可见，
/// 把 cookie 写进命令行等于向全机广播。
///
/// 所以带凭证的任务在 argv 上只多一个开关 `--cookie-stdin`，真值由 runner 写进
/// 子进程的 stdin（`cli.rs` 那边早就有 `--cookie-stdin`，一行都没改）。
#[test]
fn a_secret_task_passes_a_switch_but_never_the_value() {
    let mut task = Task {
        video: false,
        id: "1".into(),
        url: "https://example.com/a.bin".into(),
        name: "a.bin".into(),
        referer: None,
        status: TaskStatus::Queued,
        dir: None,
        pid: None,
        exit_code: None,
        log: "a.log".into(),
        created_at: 0,
        updated_at: 0,
        start_at: None,
        hold_until: None,
        on_complete: None,
        attempts: 0,
        total_len: None,
        delivered: None,
        needs_secret: true,
    };
    let with_secret: Vec<String> = child_args(&task, None, &RuntimeTuning::default())
        .into_iter()
        .map(|s| s.to_string_lossy().to_string())
        .collect();
    assert!(
        with_secret.iter().any(|s| s == "--cookie-stdin"),
        "带凭证的任务必须让子进程从 stdin 读：{with_secret:?}"
    );
    assert!(
        // 注意不能写成 `contains("--cookie")`：`--cookie-stdin` 自己会命中它。
        // 要拦的是「值」和那个**收值**的 `--cookie`，不是拒绝 stdin 那个开关。
        !with_secret
            .iter()
            .any(|s| s == "--cookie" || s.contains("sid=")),
        "argv 里出现了凭证或 --cookie（会把值写进命令行）：{with_secret:?}"
    );

    task.needs_secret = false;
    let plain: Vec<String> = child_args(&task, None, &RuntimeTuning::default())
        .into_iter()
        .map(|s| s.to_string_lossy().to_string())
        .collect();
    assert!(
        !plain.iter().any(|s| s == "--cookie-stdin"),
        "没凭证就不该要 stdin（子进程否则会等一个永远不来的 EOF）：{plain:?}"
    );
}

/// **E18**：设置里的连接数与限速必须真的出现在子进程 argv 上。
///
/// 这条用例存在的理由：`connections`/`max_speed` 曾经能改能存盘，但 `child_args`
/// 压根不传它们，子进程永远跑 `DEFAULT_CONNECTIONS` 且不限速。界面上写着 16，
/// 实际 8 —— 没有任何东西会红，因为两处代码从来没有互相说过话。
/// 判据只有一条：**改设置 ⇒ argv 跟着变**。
#[test]
fn e18_connections_and_speed_reach_the_child_argv() {
    let task = Task {
        video: false,
        id: "1".into(),
        url: "https://example.com/a.bin".into(),
        name: "a.bin".into(),
        referer: None,
        status: TaskStatus::Queued,
        dir: None,
        pid: None,
        exit_code: None,
        log: "a.log".into(),
        created_at: 0,
        updated_at: 0,
        start_at: None,
        hold_until: None,
        on_complete: None,
        attempts: 0,
        total_len: None,
        delivered: None,
        needs_secret: false,
    };

    let argv = |tuning: &RuntimeTuning| -> Vec<String> {
        child_args(&task, None, tuning)
            .into_iter()
            .map(|s| s.to_string_lossy().to_string())
            .collect()
    };

    // 设置成 16 连接 + 2 MiB/s。
    let tuning = RuntimeTuning {
        connections: 16,
        max_speed_kib: 2048,
        speed_windows: Vec::new(),
        max_parallel: 2,
        proxy: None,
        per_host: 16,
        out_dir: std::path::PathBuf::new(),
        category_dirs: false,
        scan_after_done: false,
        rename_template: String::new(),
        on_duplicate: crate::gui::naming::OnDuplicate::AutoNumber,
        rules: Vec::new(),
        night_batch: crate::gui::batch::NightBatch::default(),
    };
    let got = argv(&tuning);
    assert!(
        got.windows(2)
            .any(|w| w[0] == "--connections" && w[1] == "16"),
        "--connections 必须跟着设置走，实际 argv：{got:?}"
    );
    assert!(
        got.windows(2)
            .any(|w| w[0] == "--max-speed" && w[1] == "2097152"),
        "限速要换算成字节/秒（2048 KiB/s = 2097152 B/s），实际 argv：{got:?}"
    );

    // 不限速（0）⇒ 不传 `--max-speed`：传 0 与不传等价，但少一个参数更干净。
    let unlimited = argv(&RuntimeTuning {
        connections: 4,
        max_speed_kib: 0,
        speed_windows: Vec::new(),
        max_parallel: 2,
        proxy: None,
        per_host: 8,
        out_dir: std::path::PathBuf::new(),
        category_dirs: false,
        scan_after_done: false,
        rename_template: String::new(),
        on_duplicate: crate::gui::naming::OnDuplicate::AutoNumber,
        rules: Vec::new(),
        night_batch: crate::gui::batch::NightBatch::default(),
    });
    assert!(
        !unlimited.iter().any(|s| s == "--max-speed"),
        "限速为 0 时不该出现 --max-speed，实际 argv：{unlimited:?}"
    );
    assert!(
        unlimited
            .windows(2)
            .any(|w| w[0] == "--connections" && w[1] == "4")
    );

    // 手改 JSON 把 connections 写成 0 ⇒ 夹到 1，不能让 `dlm` 报参数错误。
    let clamped = argv(&RuntimeTuning {
        connections: 0,
        max_speed_kib: 0,
        speed_windows: Vec::new(),
        max_parallel: 2,
        proxy: None,
        per_host: 8,
        out_dir: std::path::PathBuf::new(),
        category_dirs: false,
        scan_after_done: false,
        rename_template: String::new(),
        on_duplicate: crate::gui::naming::OnDuplicate::AutoNumber,
        rules: Vec::new(),
        night_batch: crate::gui::batch::NightBatch::default(),
    });
    assert!(
        clamped
            .windows(2)
            .any(|w| w[0] == "--connections" && w[1] == "1"),
        "connections=0 必须夹到 1，实际 argv：{clamped:?}"
    );
}

/// **E18**：`RuntimeTuning` 从设置投影时，三个字段都要对上；
/// 并且 host 预算用的连接数必须与传给子进程的是同一个值。
///
/// 后半条是关键：`connections_per_task` 与 `child_args` 如果读两个不同的数，
/// 就会出现「预算按 8 算、实际开 16 条」，每 host 上限形同虚设。
#[test]
fn e18_runtime_tuning_projects_settings_and_keeps_one_source_of_truth() {
    let s = crate::gui::settings::Settings {
        connections: 12,
        max_speed_kib: 512,
        speed_windows: Vec::new(),
        max_parallel: 2,
        proxy: String::new(),
        per_host_connections: 24,
        ..Default::default()
    };

    let tuning = RuntimeTuning::from_settings(&s);
    assert_eq!(tuning.connections, 12);
    assert_eq!(tuning.max_speed_kib, 512);
    assert_eq!(tuning.per_host, 24);
    assert_eq!(tuning.max_speed_now(), 512, "没有窗口时回全局值（KiB/s）");

    // 同一个 tuning 既喂给子进程参数，又决定 host 预算 —— 一个来源。
    let task = Task {
        video: false,
        id: "1".into(),
        url: "https://example.com/a.bin".into(),
        name: "a.bin".into(),
        referer: None,
        status: TaskStatus::Queued,
        dir: None,
        pid: None,
        exit_code: None,
        log: "a.log".into(),
        created_at: 0,
        updated_at: 0,
        start_at: None,
        hold_until: None,
        on_complete: None,
        attempts: 0,
        total_len: None,
        delivered: None,
        needs_secret: false,
    };
    let argv: Vec<String> = child_args(&task, None, &tuning)
        .into_iter()
        .map(|s| s.to_string_lossy().to_string())
        .collect();
    let from_argv = argv
        .windows(2)
        .find(|w| w[0] == "--connections")
        .map(|w| w[1].clone())
        .expect("必须传 --connections");
    let planned_connections = super::runner::plan_for_task_for_test(&task, &tuning).1;
    assert_eq!(
        from_argv,
        planned_connections.to_string(),
        "argv 里的连接数与 host 预算算的是不是同一个值"
    );
}

/// **0.6.0 规则引擎接进 runner**：命中的规则要同时改落点与连接数。
///
/// 这条用例钉的是"落到哪个目录"这件事的第一段：规则算出来的目录必须真的出现在
/// 子进程的 `--out-dir` 上。少了它，规则会变成"设置里能写、下载不认"的空壳 ——
/// 与 E18 那次（连接数能存能改、argv 里没有）是同一类错误。
#[test]
fn rules_override_the_child_out_dir_and_connections() {
    let task = Task {
        video: false,
        id: "1".into(),
        url: "https://x.example/releases/a.zip".into(),
        name: "a.zip".into(),
        referer: None,
        status: TaskStatus::Queued,
        dir: None,
        pid: None,
        exit_code: None,
        log: "a.log".into(),
        created_at: 0,
        updated_at: 0,
        start_at: None,
        hold_until: None,
        on_complete: None,
        attempts: 0,
        total_len: None,
        delivered: None,
        needs_secret: false,
    };
    let tuning = RuntimeTuning {
        out_dir: std::path::PathBuf::from("D:/dl"),
        rules: vec![crate::rules::Rule {
            pattern: "*/releases/*".into(),
            dir: Some("E:/软件".into()),
            connections: Some(2),
        }],
        ..RuntimeTuning::default()
    };

    let argv: Vec<String> = child_args(&task, None, &tuning)
        .into_iter()
        .map(|s| s.to_string_lossy().to_string())
        .collect();
    assert!(
        argv.windows(2)
            .any(|w| w[0] == "--out-dir" && w[1] == "E:/软件"),
        "规则命中的落点要进 --out-dir，实际 argv：{argv:?}"
    );
    assert!(
        argv.windows(2)
            .any(|w| w[0] == "--connections" && w[1] == "2"),
        "规则的连接数要进 --connections，实际 argv：{argv:?}"
    );

    // 没命中的 URL 仍走全局设置：规则不能变成"所有任务都套第一条"。
    let other = Task {
        video: false,
        url: "https://x.example/other/a.zip".into(),
        ..task.clone()
    };
    let other_argv: Vec<String> = child_args(&other, None, &tuning)
        .into_iter()
        .map(|s| s.to_string_lossy().to_string())
        .collect();
    assert!(
        other_argv
            .windows(2)
            .any(|w| w[0] == "--out-dir" && w[1] == "D:/dl"),
        "没命中就走全局落点，实际 argv：{other_argv:?}"
    );
    assert!(
        other_argv
            .windows(2)
            .any(|w| w[0] == "--connections" && w[1] == "8"),
        "没命中就用设置的连接数，实际 argv：{other_argv:?}"
    );
}

/// 入队时钉住的落点优先于"现在的规则"：先入队、后改规则不该把排队任务搬家 ——
/// 搬了就等于进度、断点、打开文件全对着另一个路径。
#[test]
fn a_pinned_dir_outranks_a_later_rule() {
    let task = Task {
        video: false,
        id: "1".into(),
        url: "https://x.example/releases/a.zip".into(),
        name: "a.zip".into(),
        referer: None,
        status: TaskStatus::Queued,
        dir: Some(std::path::PathBuf::from("F:/旧规则")),
        pid: None,
        exit_code: None,
        log: "a.log".into(),
        created_at: 0,
        updated_at: 0,
        start_at: None,
        hold_until: None,
        on_complete: None,
        attempts: 0,
        total_len: None,
        delivered: None,
        needs_secret: false,
    };
    let tuning = RuntimeTuning {
        out_dir: std::path::PathBuf::from("D:/dl"),
        rules: vec![crate::rules::Rule {
            pattern: "*/releases/*".into(),
            dir: Some("E:/新规则".into()),
            connections: None,
        }],
        ..RuntimeTuning::default()
    };

    let (dir, connections) = super::runner::plan_for_task_for_test(&task, &tuning);
    assert_eq!(dir, std::path::PathBuf::from("F:/旧规则"), "钉住的落点优先");
    assert_eq!(connections, 8, "连接数没有钉住的理由：每次派发现算");

    let argv: Vec<String> = child_args(&task, None, &tuning)
        .into_iter()
        .map(|s| s.to_string_lossy().to_string())
        .collect();
    assert!(
        argv.windows(2)
            .any(|w| w[0] == "--out-dir" && w[1] == "F:/旧规则"),
        "argv 也要按钉住的落点，实际：{argv:?}"
    );
}

#[test]
fn version_comparison_is_numeric_by_dotted_segment() {
    assert!(!version_is_newer("0.1.0", "0.1.0"));
    assert!(version_is_newer("0.1.0", "0.1.1"));
    assert!(
        version_is_newer("0.1.0", "0.10.0"),
        "10 > 1，不是字符串比较"
    );
    assert!(version_is_newer("0.9.9", "0.10.0"));
    assert!(version_is_newer("0.9.0", "v1.0"));
    assert!(!version_is_newer("1.0.0", "0.99.99"), "远端更旧不算新版本");
    assert!(!version_is_newer("1.0.0", "not-a-version"));
}

#[test]
fn update_check_reads_a_local_manifest() {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let body = r#"{"version":"99.0.0","url":"https://example.invalid/dl","notes":"test"}"#;
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 2048];
        let _ = stream.read(&mut buf);
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
    });
    let view = check_update(
        &format!("http://127.0.0.1:{port}/update.json"),
        &local_now(),
        None,
    );
    handle.join().unwrap();
    assert!(view.enabled, "{view:?}");
    assert_eq!(view.latest.as_deref(), Some("99.0.0"));
    assert!(view.available, "99.0.0 应比当前版本新：{view:?}");
    assert_eq!(view.url.as_deref(), Some("https://example.invalid/dl"));
    assert_eq!(view.notes.as_deref(), Some("test"));
    assert!(view.error.is_none(), "{view:?}");
    assert!(view.checked_at.is_some());
}

fn manifest(json: &str) -> Value {
    serde_json::from_str(json).expect("测试用的清单 JSON 要合法")
}

/// 本机现状：发行版版本 = 编译期常量、磁盘上还没装扩展。
///
/// 这些用例钉的是**清单那一侧**的解析，所以本机这一侧固定住；
/// 「装过一次更新之后本机版本从 `installed.json` 来」由 `updater::tests` 单独钉。
fn local_now() -> crate::updater::LocalState {
    crate::updater::LocalState {
        release: RELEASE.to_string(),
        extension: None,
    }
}

/// 清单 JSON → 视图，配一份固定的本机现状。
fn parse(value: &Value) -> std::result::Result<UpdateView, String> {
    parse_manifest(value, &local_now())
}

/// 新清单（三个版本号 + 摘要）要把每个字段都搬到视图上。
///
/// 这是更新功能的地基：清单里的 `release` 决定「要不要更新」，`core` / `extension`
/// 只用来告诉用户「这次会不会连带换扩展」。任何一个字段没接上，界面就会少一句话。
#[test]
fn update_manifest_carries_the_three_version_numbers_and_the_digest() {
    let view = parse(&manifest(
        r#"{
            "release": "9.0.0",
            "core": "0.2.0",
            "extension": "0.3.0",
            "url": "https://example.invalid/dlm.zip",
            "sha256": "AABBCC",
            "size": 1234,
            "notes": "修了粘贴",
            "min_core": "0.1.0",
            "published_at": "2026-11-12T11:25:00Z"
        }"#,
    ))
    .expect("清单合法");
    assert!(view.enabled);
    assert_eq!(view.current, RELEASE, "本机发行版版本来自 RELEASE 常量");
    assert_eq!(view.core_current, env!("CARGO_PKG_VERSION"));
    assert_eq!(view.latest.as_deref(), Some("9.0.0"));
    assert!(view.available);
    assert!(view.installable, "有摘要、满足 min_core ⇒ 可自动装");
    assert!(view.blocked.is_none(), "{:?}", view.blocked);
    assert_eq!(view.core.as_deref(), Some("0.2.0"));
    assert_eq!(view.extension.as_deref(), Some("0.3.0"));
    assert_eq!(view.url.as_deref(), Some("https://example.invalid/dlm.zip"));
    assert_eq!(view.sha256.as_deref(), Some("aabbcc"), "摘要统一小写");
    assert_eq!(view.size, Some(1234));
    assert_eq!(view.notes.as_deref(), Some("修了粘贴"));
    assert_eq!(view.min_core.as_deref(), Some("0.1.0"));
    assert_eq!(view.published_at.as_deref(), Some("2026-11-12T11:25:00Z"));
    assert!(view.error.is_none());
}

/// 没有摘要 ⇒ **照样说「有新版」**，但不可自动装，原因写进 `blocked`。
///
/// 这两件事混成一个布尔值就会出事：清单坏了会显示成「没有更新」，用户永远等不到提示。
#[test]
fn a_manifest_without_a_digest_is_announced_but_not_installable() {
    let view = parse(&manifest(
        r#"{"release":"9.0.0","url":"https://x.invalid/a"}"#,
    ))
    .expect("清单合法");
    assert!(view.available, "有更新的发行版就是有");
    assert!(!view.installable, "没摘要不许装");
    let blocked = view.blocked.expect("要给原因");
    assert!(blocked.contains("sha256"), "{blocked}");
    assert!(view.error.is_none(), "这不是检查失败，是清单内容不完整");
}

/// 清单自己声明了 `min_core`，本机内核低于它 ⇒ 只能整包重装。
#[test]
fn a_manifest_whose_min_core_is_ahead_of_us_is_not_installable() {
    let view = parse(&manifest(
        r#"{"release":"9.0.0","sha256":"aa","min_core":"99.0.0"}"#,
    ))
    .expect("清单合法");
    assert!(view.available);
    assert!(!view.installable);
    let blocked = view.blocked.expect("要给原因");
    assert!(
        blocked.contains("99.0.0"),
        "原因里要点明要求的内核版本：{blocked}"
    );
    assert!(blocked.contains("手动"), "{blocked}");
}

/// 清单里的版本与本机相同 ⇒ 没有更新，也谈不上可安装。
#[test]
fn the_same_release_is_not_an_update() {
    let view = parse(&manifest(&format!(
        r#"{{"release":"{RELEASE}","sha256":"aa"}}"#
    )))
    .expect("清单合法");
    assert!(!view.available);
    assert!(!view.installable);
    assert!(view.blocked.is_none());
}

/// 老格式（C3 骨架期的 `version` / `latest`）还得认：清单一旦发出去，旧更新器就会一直来读。
#[test]
fn the_legacy_manifest_still_parses_as_a_release() {
    let by_version = parse(&manifest(
        r#"{"version":"99.0.0","url":"https://x.invalid/a"}"#,
    ))
    .expect("老格式要认");
    assert_eq!(by_version.latest.as_deref(), Some("99.0.0"));
    assert!(by_version.available);
    assert!(!by_version.installable, "老格式没有摘要，不许自动装");

    let by_latest = parse(&manifest(r#"{"latest":"99.0.0"}"#)).expect("老格式要认");
    assert_eq!(by_latest.latest.as_deref(), Some("99.0.0"));
}

/// 一个版本号都没有 ⇒ 这是坏清单，必须报错而不是安静地当「没有更新」。
#[test]
fn a_manifest_without_any_version_is_an_error() {
    let err = parse(&manifest(r#"{"url":"https://x.invalid/a","notes":"嗯"}"#))
        .expect_err("缺版本要报错");
    assert!(err.contains("release"), "{err}");
}

/// 更新源固定在 `main` 分支的仓库根：这一条是发布约定，不是实现细节。
/// 改了它，所有已发出去的更新器都会找不到清单（或找到一个不存在的）。
#[test]
fn the_default_update_url_is_the_release_branch_manifest() {
    assert_eq!(
        DEFAULT_UPDATE_URL,
        "https://raw.githubusercontent.com/Samuel666198/dlm/main/latest.json"
    );
    assert_eq!(
        UPDATE_CHECK_DELAY_SECS, 10,
        "启动后延迟查更新的秒数：别跟首帧抢时间（E15）"
    );
}

#[test]
fn endpoint_file_contains_the_port_and_token() {
    let dir = std::env::temp_dir().join(format!("dlm-endpoint-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let path = dir.join("endpoint.json");
    let endpoint = Endpoint {
        port: 51234,
        token: "tok".into(),
        pid: 7,
        started_at: 9,
        api: crate::gui::AGENT_API,
    };
    write_endpoint(&path, &endpoint).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["port"], 51234);
    assert_eq!(value["token"], "tok");
    assert_eq!(value["pid"], 7);
    assert_eq!(value["started_at"], 9);
    let _ = fs::remove_dir_all(dir);
}

// ---------------------------------------------------------------- 速度 / 剩余 / 抽屉（本轮）

fn task_view_named(name: &str, status: TaskStatus) -> TaskView {
    let task = Task {
        video: false,
        id: name.to_string(),
        url: "https://example.com/a.bin".into(),
        name: name.to_string(),
        referer: None,
        status,
        dir: None,
        pid: None,
        exit_code: None,
        log: "a.log".into(),
        created_at: 0,
        updated_at: 0,
        start_at: None,
        hold_until: None,
        on_complete: None,
        attempts: 0,
        total_len: None,
        delivered: None,
        needs_secret: false,
    };
    TaskView::from_task(&task, std::path::Path::new("D:/dl"))
}

/// `fmt_speed` 只负责把字节数翻译成人话：K/M 的进位、以及 0 也要有话说。
#[test]
fn fmt_speed_reads_like_a_rate() {
    assert_eq!(super::app::list::fmt_speed(0.0), "0 B/s");
    assert_eq!(super::app::list::fmt_speed(900.0), "900 B/s");
    assert_eq!(super::app::list::fmt_speed(1024.0), "1.0 KiB/s");
    assert_eq!(
        super::app::list::fmt_speed(1.5 * 1024.0 * 1024.0),
        "1.5 MiB/s"
    );
    assert_eq!(
        super::app::list::fmt_speed(f64::INFINITY),
        "—",
        "算坏了就别硬显示一个数"
    );
}

/// 剩余时间的量级：秒 / 分 / 小时。60 秒不许显示成「1 分 0 秒」。
#[test]
fn fmt_eta_picks_a_readable_unit() {
    assert_eq!(super::app::list::fmt_eta(45), "45 秒");
    assert_eq!(super::app::list::fmt_eta(60), "1 分");
    assert_eq!(super::app::list::fmt_eta(90), "1 分 30 秒");
    assert_eq!(super::app::list::fmt_eta(3600), "1 小时");
    assert_eq!(super::app::list::fmt_eta(3900), "1 小时 5 分");
}

/// 速度列的三条判据：没在跑 ⇒「—」；跑着但还没采到两个点 ⇒「—」；有速率 ⇒ 真数字。
#[test]
fn speed_text_refuses_to_invent_a_number() {
    use super::app::list::speed_text;
    let running = task_view_named("a.bin", TaskStatus::Running);
    assert_eq!(speed_text(&running, None), "—", "一个点算不出斜率，不许编");
    assert_eq!(speed_text(&running, Some(1536.0)), "1.5 KiB/s");

    let paused = task_view_named("a.bin", TaskStatus::Paused);
    assert_eq!(
        speed_text(&paused, Some(1536.0)),
        "—",
        "暂停还显示速度就是界面在说谎"
    );
}

/// 剩余时间要有速率才敢算；算不出来就老实说「—」。
#[test]
fn eta_text_needs_both_a_rate_and_a_total() {
    use super::app::list::eta_text;
    let mut view = task_view_named("a.bin", TaskStatus::Running);
    view.total_len = Some(1000);
    view.delivered = Some(400);

    assert_eq!(eta_text(&view, None), "—", "没速率不算剩余");
    assert_eq!(eta_text(&view, Some(100.0)), "6 秒", "(1000-400)/100");

    let done = task_view_named("a.bin", TaskStatus::Done);
    assert_eq!(eta_text(&done, Some(100.0)), "—");

    let mut waiting = task_view_named("a.bin", TaskStatus::Queued);
    waiting.hold_until = Some(1);
    assert_eq!(eta_text(&waiting, Some(100.0)), "等待");
}

/// 抽屉必须**真的能画**：跑一帧 egui，不 panic、不偷偷返回"用户点了按钮"。
///
/// 这条存在的理由：抽屉是纯 UI，肉眼不点就看不出画崩了；而它一旦 panic，
/// 用户是点一下任务整个窗口就没了。
#[test]
fn the_drawer_renders_a_task_without_panicking() {
    use super::app::drawer::{DrawerActions, drawer_body};
    let view = task_view_named("a.bin", TaskStatus::Running);
    let ctx = egui::Context::default();
    let mut got: Option<DrawerActions> = None;
    // egui 0.37 的入口是 `run_ui(RawInput, |ui|)`：直接给一个根 `Ui`，
    // 与 eframe 0.37 的 `App::ui(&mut Ui)` 是同一个形状。
    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
        got = Some(drawer_body(
            ui,
            &view,
            &super::app::drawer::DrawerDiag {
                speed: Some(1024.0),
                history: vec![512.0, 1024.0, 768.0],
                long: vec![512.0, 1024.0, 768.0],
                stalled_secs: None,
            },
            "line 1\nline 2",
        ));
    });
    // 没有真实渲染后端，字体图集的 delta 没人消费；不 clear 会在 Drop 时 panic
    // （epaint 的 "Dropped TexturesDelta with 1 unapplied deltas"）。
    output.textures_delta.clear();
    assert_eq!(
        got,
        Some(DrawerActions::default()),
        "只是画一帧，不该产生任何动作"
    );
}

/// 日志尾巴只留最后 N 行：抽屉里显示整份日志会把面板撑爆。
#[test]
fn the_log_tail_keeps_only_the_last_lines() {
    use super::app::drawer::read_log_tail;
    let mut path = std::env::temp_dir();
    path.push(format!("dlm-drawer-log-{}.txt", std::process::id()));
    std::fs::write(&path, "1\n2\n3\n4\n5\n").unwrap();
    assert_eq!(read_log_tail(&path, 2), "4\n5");
    assert_eq!(read_log_tail(&path, 99), "1\n2\n3\n4\n5");
    let _ = std::fs::remove_file(&path);
    assert_eq!(read_log_tail(&path, 5), "", "读不到就是空串，不许 panic");
}

/// 「默认保存目录」的解析：留空 = 用兜底；相对路径必须拒（它会按"进程当前目录"落地，
/// 用户根本找不到文件）。
#[test]
fn out_dir_input_is_optional_but_must_be_absolute() {
    use crate::gui::settings::parse_out_dir_input;
    assert_eq!(parse_out_dir_input("").unwrap(), None);
    assert_eq!(parse_out_dir_input("   ").unwrap(), None);
    assert_eq!(
        parse_out_dir_input("  D:\\Downloads  ").unwrap(),
        Some(std::path::PathBuf::from("D:\\Downloads"))
    );
    assert!(
        parse_out_dir_input("Downloads").is_err(),
        "相对路径不许通过：落点会跟着进程当前目录跑"
    );
}

/// 落点优先级：设置里的 > `--out-dir` 的兜底。反了就会把测试和便携用法指到 Downloads。
#[test]
fn the_settings_out_dir_wins_over_the_cli_fallback() {
    use crate::gui::RuntimeTuning;
    let mut s = crate::gui::settings::Settings::default();
    let fallback = std::path::Path::new("E:/tmp/dlm-fallback");

    let tuning = RuntimeTuning::from_settings_with(&s, fallback, false);
    assert_eq!(tuning.out_dir, fallback, "没设就用兜底");

    s.out_dir = Some(std::path::PathBuf::from("D:\\dl"));
    let tuning = RuntimeTuning::from_settings_with(&s, fallback, false);
    assert_eq!(
        tuning.out_dir,
        std::path::PathBuf::from("D:\\dl"),
        "用户显式设了就以它为准"
    );
}

/// 搜索：名字与 URL 都参与、大小写不敏感；空串（含全空白）全通过。
#[test]
fn search_matches_names_and_urls_case_insensitively() {
    use super::app::list::matches_search;
    let mut view = task_view_named("Movie.TS", TaskStatus::Running);
    view.url = "https://Example.COM/a/B.zip".into();

    assert!(matches_search(&view, ""), "空串 = 不过滤");
    assert!(matches_search(&view, "   "), "全空白也不算关键词");
    assert!(matches_search(&view, "movie"), "名字要大小写不敏感");
    assert!(matches_search(&view, "example.com"), "URL 也要参与");
    assert!(matches_search(&view, "b.zip"), "URL 的路径部分也要能搜到");
    assert!(!matches_search(&view, "nope"), "不匹配就是不匹配");
}

/// **长日志不能把抽屉撑宽**（0.6.1 缺陷 3）。
///
/// 病根是日志 label 被包在 `ui.horizontal` 里：横轴无限宽 ⇒ 永不换行 ⇒ 撑破窗口。
/// 判据：给一个 360 宽的画布，塞一条 300 字的单行日志，画完的宽度必须还在 360 左右。
#[test]
fn a_long_single_line_log_wraps_instead_of_widening_the_drawer() {
    use super::app::drawer::{DrawerDiag, drawer_body};
    let view = task_view_named("a.bin", TaskStatus::Failed);
    let long = "dlm 无法启动：error sending request for url (http://127.0.0.1:1/seed.bin): \
client error (Connect): tcp connect error: 目标计算机拒绝连接 (os error 10061) "
        .repeat(4);

    let ctx = egui::Context::default();
    let mut width = 0.0f32;
    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
        ui.set_max_width(360.0);
        let _ = drawer_body(
            ui,
            &view,
            &DrawerDiag {
                speed: None,
                history: Vec::new(),
                long: Vec::new(),
                stalled_secs: None,
            },
            &long,
        );
        width = ui.min_rect().width();
    });
    output.textures_delta.clear();

    assert!(
        width <= 361.0,
        "日志把抽屉撑宽了：画完 {width} 宽（应当不超过 360）"
    );
}

/// 关窗判定：开关开着且托盘可用，就收进托盘 —— **与有没有任务无关**。
///
/// 0.6.0 的判据多了一个"还有任务在跑"，导致空闲时点 × 直接退出：用户刚装上、
/// 队列还空着，点一下窗口就没了，而设置里那一项写的是「关闭窗口时收进托盘」。
#[test]
fn closing_hides_whenever_the_switch_is_on_and_a_tray_exists() {
    use super::app::hide_on_close;

    assert!(
        hide_on_close(true, true),
        "开关开着且托盘可用 ⇒ 收进托盘（空闲也一样：开关就是开关）"
    );
    assert!(
        !hide_on_close(true, false),
        "托盘没建起来就绝不能藏 —— 窗口一藏就再也没有入口找回来"
    );
    assert!(
        !hide_on_close(false, true),
        "用户关掉「收进托盘」就照做：直接退出"
    );
}

/// **界面上真正会出现的符号，必须在装好的字体里有字形**。
///
/// 这台机器的 Microsoft YaHei 缺一批符号字形，缺的会画成**空心方框**。0.6.0 阶段 1~2
/// 的截图连抓三回（`▾`、`✓`、`⋯`/`＋` 早先也踩过）。眼睛看不出是因为方框很小、
/// 只有那几处；这条用例把它变成一次机械检查：列清楚我们打算画出去的符号，
/// 缺一个就红，并指名道姓。
///
/// 往界面里加新符号时，先把它加进这个表 —— 加得进、跑得绿，才说明字体认它。
#[test]
fn every_symbol_we_put_in_the_ui_has_a_glyph() {
    let ctx = egui::Context::default();
    assert!(
        super::app::fonts::install(&ctx),
        "这台机器上装不到中文字体，后面的检查没意义"
    );
    // 字体表要等第一帧才建起来（"No fonts available until first call to Context::run()"）：
    // 空画一帧再问，不然后面每个字都会被当成缺字形。
    let mut warmup = ctx.run_ui(frame_input(), |_ui| {});
    warmup.textures_delta.clear();
    // 现役符号：省略号（截断、菜单里的「…」）、中点（已选 · / 速度分隔）、
    // 乘号（删一条限速计划 / 关抽屉），以及中文标点。
    //
    // ⚠ 已知缺字形、**界面里一律不许直接用**：`▾ ✓ ✕ ⋯ ＋ ▶`。
    // 前四个都是 0.6.0 自己的截图抓出来的（各画成一个空心方框），`▶`/`＋` 更早也踩过。
    // 箭头与三点一律用 `icons::draw_icon` 画，其它位置换文字或 `×`。
    let used = ['…', '·', '×', '↓', '→', '「', '」', '（', '）', '，', '：'];
    let font = egui::FontId::proportional(12.0);
    for ch in used {
        assert!(
            // `has_glyph` 要 `&mut`（缺字形时它会顺手记一笔），所以走 `fonts_mut`。
            ctx.fonts_mut(|f| f.has_glyph(&font, ch)),
            "字体里没有 {ch:?} 的字形 —— 界面会画成空心方框，得换成画出来的图标或别的字符"
        );
    }
}

/// **抓取窗口画得完**（0.6.0 阶段 3）。
///
/// 清单是一张 `Grid` + `ScrollArea`：列数、勾选数组、跳过折叠都容易写错一格就 panic。
/// 这里塞一份"有本体 / 有镜像 / 有跳过"的清单画一帧 —— 正好是三条分支都要走到的那份。
#[test]
fn the_grab_window_renders_a_plan_with_duplicates_and_skips() {
    use crate::grab::{GrabFile, GrabPlan};

    let (mut app, dir) = test_app("grab-window", Vec::new());
    let plan = GrabPlan {
        files: vec![
            GrabFile {
                url: "https://a.example/f/1.zip".into(),
                from: "起始页".into(),
                duplicate: false,
            },
            GrabFile {
                url: "https://a.example/f/1.zip?v=2".into(),
                from: "/more.html".into(),
                duplicate: true,
            },
        ],
        pages: vec!["https://a.example/more.html".into()],
        skipped: vec![(
            "https://b.example/x.zip".into(),
            "不同站点（b.example）".into(),
        )],
    };
    app.main_view = super::app::MainView::Grab;
    app.grab_url = "https://a.example/".into();
    app.grab_checked = vec![true, false];
    app.grab_plan = Some(plan);

    let ctx = egui::Context::default();
    let mut output = ctx.run_ui(frame_input(), |ui| app.ui_frame(ui));
    output.textures_delta.clear();

    // 空清单 + 扫描中也要能画（这时候分支完全不同）。
    app.grab_plan = None;
    app.grab_busy = true;
    app.grab_started = Some(std::time::Instant::now());
    let mut output = ctx.run_ui(frame_input(), |ui| app.ui_frame(ui));
    output.textures_delta.clear();

    let _ = fs::remove_dir_all(dir);
}

/// **夜间批次在 runner 侧的两个接线点**（0.6.0 阶段 4-1）。
///
/// 纯逻辑在 `batch` 模块里测过了；这里测的是"设置里那个开关真的接到了 runner 的两个出口"：
/// 派发门（`may_dispatch_now`）与限速（`max_speed_now`）。少接一个，写进设置也不会生效，
/// 而界面上看起来一切正常。
#[test]
fn the_night_batch_switch_reaches_the_dispatch_gate_and_the_speed_cap() {
    use crate::gui::batch::NightBatch;
    use crate::gui::speed_schedule::local_minute_of_day;

    let now_hour = (local_minute_of_day() / 60) as u8;
    let mk = |batch: NightBatch| crate::gui::settings::Settings {
        max_speed_kib: 4096,
        night_batch: batch,
        ..Default::default()
    };

    // 1) 开着 + 窗口覆盖此刻（start == end 表示全天）⇒ 用批次那一档限速。
    let tuning = RuntimeTuning::from_settings(&mk(NightBatch {
        on: true,
        start_hour: 9,
        end_hour: 9,
        speed_kib: 256,
        shutdown_when_done: false,
    }));
    assert_eq!(
        tuning.max_speed_now(),
        256,
        "窗口内用批次那一档，不叠加全局限速"
    );
    assert!(tuning.may_dispatch_now(), "全天窗口里当然可以派发");

    // 2) 窗口在两小时后（1 小时长）⇒ 此刻不许派发，限速回全局。
    let tuning = RuntimeTuning::from_settings(&mk(NightBatch {
        on: true,
        start_hour: (now_hour + 2) % 24,
        end_hour: (now_hour + 3) % 24,
        speed_kib: 256,
        shutdown_when_done: false,
    }));
    assert!(!tuning.may_dispatch_now(), "窗口外不派发新任务");
    assert_eq!(tuning.max_speed_now(), 4096, "窗口外用全局限速");

    // 3) 关掉总开关 ⇒ 两道门都放开（与没有这个功能时完全一致）。
    let tuning = RuntimeTuning::from_settings(&mk(NightBatch {
        on: false,
        speed_kib: 256,
        ..NightBatch::default()
    }));
    assert!(tuning.may_dispatch_now());
    assert_eq!(tuning.max_speed_now(), 4096);
}

/// 造一个只连着空队列的 `App`，给"整帧渲染"类用例用。
///
/// 托盘在门禁里不建（`DLM_NO_TRAY=1`，见 `tray::suppressed`）：测试线程没有消息泵，
/// 图标会留在用户任务栏上且点了没反应。
fn test_app(tag: &str, tasks: Vec<TaskView>) -> (super::app::App, std::path::PathBuf) {
    use std::sync::mpsc::channel;
    use std::sync::{Arc, Mutex};

    let dir = std::env::temp_dir().join(format!("dlm-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let snapshot: super::app::SnapshotSlot = Arc::new(Mutex::new(tasks));
    let quota: super::app::QuotaSlot = Arc::new(Mutex::new(None));
    let update: super::app::UpdateSlot =
        Arc::new(Mutex::new(super::snapshot::UpdateView::disabled()));
    let (tx, _rx) = channel();
    let app = super::app::App::new(
        snapshot,
        quota,
        update,
        tx,
        super::app::AppWiring {
            settings_dir: dir.clone(),
            default_out_dir: dir.join("dl"),
            default_category_dirs: false,
            update_url: None,
            agent_gate: std::sync::Arc::new(
                std::sync::Mutex::new(crate::gui::AgentGate::default()),
            ),
        },
        crate::updater::LocalState {
            release: "0.0.0".to_string(),
            extension: None,
        },
    );
    (app, dir)
}

/// 1120×700 的一帧输入。窗口尺寸给死，好让面板算宽度时有个确定的分母。
fn frame_input() -> egui::RawInput {
    egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(1120.0, 700.0),
        )),
        ..Default::default()
    }
}

/// 同上，但视口大小可以指定 —— 用来复现"窗口很矮"的情形。
fn frame_input_sized(width: f32, height: f32) -> egui::RawInput {
    egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(width, height),
        )),
        ..Default::default()
    }
}

/// **整帧渲染**（0.6.0 阶段 1）：工具条的自绘按钮与 `⋯` 菜单、上下文动作条、
/// 状态栏的限速胶囊，全都只在"真的画一帧"时才被走到。
///
/// 这条用例存在的理由：这些东西一旦 panic，用户是**打开窗口就没了**；而它们
/// 又都是自绘的（不画字符，改用 `Painter` 画线 —— 字符会变成方框），
/// 光看代码看不出有没有画歪或算错矩形。判据只有一条：这一帧跑得完、且选中状态
/// 真的让动作条出现了。
#[test]
fn a_whole_frame_renders_with_and_without_a_selection() {
    let (mut app, dir) = test_app("frame", vec![task_view_named("a.bin", TaskStatus::Running)]);
    let ctx = egui::Context::default();
    let input = frame_input();

    // 1) 没选中：动作条不该占位（整帧照样要画得完）。
    assert_eq!(app.selected, None);
    let mut output = ctx.run_ui(input.clone(), |ui| app.ui_frame(ui));
    let shapes_without_selection = output.shapes.len();
    output.textures_delta.clear();

    // 2) 选中一条：右栏详情出现，整帧仍然画得完。
    //
    //    **判据在 0.7.x 改过**：原先断言"选中后图元变多"来钉顶部上下文动作条，
    //    但那条 38pt 横条已被删除（用户 2026-11-18：任务动作已经在右键菜单里，
    //    顶部再冒一行是重复）。现在选中带来的是**右栏详情**（330pt 宽的那块），
    //    图元同样会变多 —— 判据形状不变，指向的东西变了。
    app.selected = Some("a.bin".to_string());
    let mut output = ctx.run_ui(input, |ui| app.ui_frame(ui));
    assert!(
        output.shapes.len() > shapes_without_selection,
        "选中后右栏详情该多画出图元：选中 {} 个 vs 没选中 {} 个",
        output.shapes.len(),
        shapes_without_selection
    );
    output.textures_delta.clear();

    let _ = fs::remove_dir_all(dir);
}

/// **命令面板画得完**（0.6.0 阶段 4-3）。
///
/// 三种状态各一帧：空查询（全表）、有命中、没命中。命令表本身的对账在
/// `palette::tests` 里，这里只管"画的时候不 panic、且选中下标不会越界"。
#[test]
fn the_command_palette_renders_in_all_three_states() {
    let (mut app, dir) = test_app("palette", vec![task_view_named("a.bin", TaskStatus::Done)]);
    let ctx = egui::Context::default();

    app.palette_open = true;
    app.palette_take_focus = true;
    let mut output = ctx.run_ui(frame_input(), |ui| app.ui_frame(ui));
    output.textures_delta.clear();

    app.palette_query = "设置".into();
    let mut output = ctx.run_ui(frame_input(), |ui| app.ui_frame(ui));
    output.textures_delta.clear();

    // 没命中时下标要夹回 0，不能停在上一轮的位置上 —— 否则回车会执行"看不见的那条"。
    app.palette_query = "绝对没有这条命令".into();
    app.palette_sel = 5;
    let mut output = ctx.run_ui(frame_input(), |ui| app.ui_frame(ui));
    output.textures_delta.clear();
    assert_eq!(app.palette_sel, 0, "命中为空时选中下标必须归零");

    let _ = fs::remove_dir_all(dir);
}

/// **设置面板每一页都画得完**（0.6.0 阶段 2）。
///
/// 七个分类 + 搜索态各渲染一帧。这条替代不了人眼，但它挡的是这类大改版最容易伤到
/// 用户的那种错：某一页一打开就 panic（点一下设置，整个窗口消失）。
/// 每条设置项走的是 `SettingKey` 的穷举 `match`，所以这一轮也等于把每个控件都画了一遍。
#[test]
fn every_settings_page_renders() {
    use super::app::settings_spec::Category;

    let (mut app, dir) = test_app(
        "settings-pages",
        vec![task_view_named("a.bin", TaskStatus::Done)],
    );
    let ctx = egui::Context::default();
    app.settings_open = true;

    for category in Category::ALL {
        app.settings_category = *category;
        let mut output = ctx.run_ui(frame_input(), |ui| app.ui_frame(ui));
        output.textures_delta.clear();
    }

    // 搜索态：跨分类的命中列表。
    app.settings_search = "连接".to_string();
    let mut output = ctx.run_ui(frame_input(), |ui| app.ui_frame(ui));
    output.textures_delta.clear();
    assert!(
        !super::app::settings_spec::search(&app.settings_search).is_empty(),
        "搜索『连接』必须有命中，否则这一段什么都没画"
    );

    // 搜不到时也要有话说，不能一片空白。
    app.settings_search = "绝对不会命中的关键词".to_string();
    let mut output = ctx.run_ui(frame_input(), |ui| app.ui_frame(ui));
    output.textures_delta.clear();
    assert!(super::app::settings_spec::search(&app.settings_search).is_empty());

    // Agent 接入页：CLI 复制一直可用、MCP 复制看有没有装 dlm-mcp。
    // 画得完就是这条用例的判据（上面每次 run_ui 都是），这里只补一句为什么单列它：
    // 那一页有 `ui.ctx().copy_text(...)` 与置灰分支，是本面板里唯一带副作用的页。
    app.settings_search.clear();
    app.settings_category = Category::Agent;
    let mut output = ctx.run_ui(frame_input(), |ui| app.ui_frame(ui));
    output.textures_delta.clear();

    let _ = fs::remove_dir_all(dir);
}

/// **Ctrl+K 真的打开命令面板**（用户报"按了没反应"，所以这里连 App 的接线一起测）。
///
/// 判据只有一条：往窗口喂一个「Ctrl+K 按下」的事件，`palette_open` 必须为真。
/// `shortcut_for` 的映射另有单测，这条管的是"按键 → App 状态"这段接线。
/// **命令面板必须真的画出来**（0.6.1 缺陷 1）。
///
/// 0.6.0 的病根是：`Window::open(&mut false)` 被 egui 当成"窗口已关闭"，于是每帧跳过绘制 ——
/// 状态置上了、快捷键也触发了，屏幕上什么都没有。所以这条只断言一件事：
/// 面板开着的那一帧，**画出了东西**（shapes 非空），而不是只看 `palette_open`。
#[test]
fn the_palette_actually_paints_while_it_is_open() {
    let (mut app, dir) = test_app("palette-paints", Vec::new());
    let ctx = egui::Context::default();

    // 先跑一帧关着的，取个基准：整帧本来就有大量 shapes，所以不能只断言"大于某个常数"
    // （第一版用例就是这么写的，把 bug 放回去它照样绿 —— 无效断言）。
    let mut closed = ctx.run_ui(frame_input(), |ui| app.ui_frame(ui));
    closed.textures_delta.clear();
    let base = closed.shapes.len();

    app.palette_open = true;
    app.palette_take_focus = true;
    let mut opened = ctx.run_ui(frame_input(), |ui| app.ui_frame(ui));
    opened.textures_delta.clear();

    assert!(
        opened.shapes.len() > base,
        "面板开着却比关着画得更少（{} vs {}）—— 多半是 `.open(初值 false)` 那个坑又回来了",
        opened.shapes.len(),
        base
    );
    // 面板一打开就要求焦点给输入框；没有焦点说明它根本没被画出来。
    assert!(
        ctx.memory(|m| m.focused()).is_some(),
        "面板开着时应当有输入框拿到焦点"
    );

    let _ = fs::remove_dir_all(dir);
}

// **`Ctrl+K` 的端到端按键不走单元用例**（0.6.1 补丁）。
//
// 理由是这里的脚手架表达不了修饰键：手造 `Event::Key { modifiers: ctrl /// **主区三个 pane 互斥**（2026-11-18 把弹窗改成 pane）。
///
/// 设计稿 v3 里 `#pane-list` / `#pane-new` / `#pane-grab` 是三选一；0.7.0 把后两个
/// 做成了 `egui::Window` 弹窗，于是"新建任务"和"抓取"可以同时开、还能叠在列表上。
/// 用户 2026-11-17：新建任务和站点抓取不是单独界面形式，和 html 画的不太一样。
///
/// 这条用例钉的是**状态只有一个来源**：`main_view` 一个字段决定画哪一屏，
/// 不再有 `adding` / `grab_open` 两个布尔可以同时为真。
#[test]
fn the_main_area_shows_exactly_one_pane_at_a_time() {
    let (mut app, dir) = test_app("pane", Vec::new());

    // 默认在列表。
    assert_eq!(app.main_view, super::app::MainView::List);
    assert!(app.main_view.is_list());

    let ctx = egui::Context::default();
    // 每一屏都要能单独画出来（自绘屏没画 = 白屏，比报错更难发现）。
    for view in [
        super::app::MainView::List,
        super::app::MainView::NewTask,
        super::app::MainView::Grab,
    ] {
        app.main_view = view;
        let mut output = ctx.run_ui(frame_input(), |ui| app.ui_frame(ui));
        assert!(!output.shapes.is_empty(), "{view:?} 这一屏没画出任何图元");
        output.textures_delta.clear();
    }

    // 三者里只有一个能被选为"列表"。
    assert!(super::app::MainView::List.is_list());
    assert!(!super::app::MainView::NewTask.is_list());
    assert!(!super::app::MainView::Grab.is_list());

    let _ = fs::remove_dir_all(dir);
}

/// **右栏滑入动画：连续帧必须单调趋近 1，且"缺席一段时间再求值"会直接补齐。**
///
/// 这条记录的是 egui `animate_bool` 的**实测行为**：它按 Id 存状态，
/// 缺席期间不求值 ⇒ 回来时 elapsed 已超长 ⇒ 直接跳到目标值。
/// 正是这个行为导致"右栏只有第一次打开有滑入"，`drawer::reset_drawer_anim` 就是解法
/// （下一条用例钉住）。
#[test]
fn the_drawer_slide_animation_progresses_monotonically() {
    let ctx = egui::Context::default();
    let id = egui::Id::unique(super::app::drawer::DRAWER_ANIM_ID);
    let anim = 0.16;
    let mut clock = 0.0f64;

    let tick = |ctx: &egui::Context, clock: &mut f64, draw: bool| -> f32 {
        *clock += 0.016;
        let mut input = frame_input();
        input.time = Some(*clock);
        input.predicted_dt = 0.016;
        let mut v = 0.0;
        let mut output = ctx.run_ui(input, |ui| {
            if draw {
                v = ui.ctx().animate_bool_with_time(id, true, anim);
            }
        });
        output.textures_delta.clear();
        v
    };

    let mut prev = tick(&ctx, &mut clock, true);
    assert!((0.0..=1.0).contains(&prev), "首次求值越界：{prev}");
    for _ in 0..40 {
        let now = tick(&ctx, &mut clock, true);
        assert!(now + 1e-6 >= prev, "动画值倒退：{prev} -> {now}");
        prev = now;
    }
    assert!(
        (prev - 1.0).abs() < 1e-3,
        "推了 40 帧（0.64s）还没走完：{prev}"
    );

    // 缺席 100 帧后回来：直接补齐（这是 egui 的行为，不是我们要的效果，
    // 所以要靠 reset_drawer_anim 主动拨回 0 —— 见下一条用例）。
    for _ in 0..100 {
        tick(&ctx, &mut clock, false);
    }
    let after_gap = tick(&ctx, &mut clock, true);
    assert!(
        (after_gap - 1.0).abs() < 1e-2,
        "缺席后再求值应当直接补齐：{after_gap}"
    );
}

/// **右栏关掉再打开，滑入动画必须重播。**
///
/// 没有 `drawer::reset_drawer_anim` 的话，动画状态会在关闭期间冻结，
/// 下次打开时 elapsed 已超长 ⇒ 直接跳 1.0 ⇒ **只有第一次打开有滑入**。
/// 这类错门禁抓不到（不崩、不警告），只能靠这条用例。
#[test]
fn closing_the_drawer_resets_its_slide_animation() {
    use super::app::drawer::{DRAWER_ANIM_ID, reset_drawer_anim};

    let ctx = egui::Context::default();
    let id = egui::Id::unique(DRAWER_ANIM_ID);
    let anim = 0.16;
    let mut clock = 0.0f64;

    let tick = |ctx: &egui::Context, clock: &mut f64, open: bool| -> f32 {
        *clock += 0.016;
        let mut input = frame_input();
        input.time = Some(*clock);
        input.predicted_dt = 0.016;
        let mut v = 0.0;
        let mut output = ctx.run_ui(input, |ui| {
            if open {
                v = ui.ctx().animate_bool_with_time(id, true, anim);
            } else {
                reset_drawer_anim(ui.ctx());
                v = ui.ctx().animate_bool_with_time(id, false, anim);
            }
        });
        output.textures_delta.clear();
        v
    };

    let mut last = 0.0;
    for _ in 0..40 {
        last = tick(&ctx, &mut clock, true);
    }
    assert!((last - 1.0).abs() < 1e-3, "打开后没走完：{last}");

    let mut closed = 1.0;
    for _ in 0..20 {
        closed = tick(&ctx, &mut clock, false);
    }
    assert!(
        closed < 0.01,
        "关闭后动画值没回到 0：{closed} —— 下次打开就不会有滑入"
    );

    let reopened = tick(&ctx, &mut clock, true);
    assert!(
        reopened < 0.9,
        "重开时直接给了 {reopened:.2}（应当低值起步）—— 滑入没有重播"
    );
}

/// **`App` 真的会在右栏隐藏时调用 `reset_drawer_anim`**（接线用例）。
///
/// 上一条用例直接调那个函数，测的是"函数本身对不对"；**测不到"有没有接上"** ——
/// 实测变异验证：把 `App::ui` 里的调用删掉，上一条用例照样绿（假绿）。
///
/// 这条走完整的 `App::ui_frame`，模拟"开 → 关 → 开"：
/// 关着的那几帧必须把动画值压回 0，再开时才会从低值起步。
#[test]
fn the_app_resets_the_drawer_animation_when_nothing_is_selected() {
    use super::app::drawer::DRAWER_ANIM_ID;

    let (mut app, dir) = test_app("drawer-anim", vec![task_view("t-1")]);
    let ctx = egui::Context::default();
    let id = egui::Id::unique(DRAWER_ANIM_ID);
    let mut clock = 0.0f64;

    let frame = |app: &mut super::app::App, clock: &mut f64| -> Option<f32> {
        *clock += 0.016;
        let mut input = frame_input();
        input.time = Some(*clock);
        input.predicted_dt = 0.016;
        let mut probed: Option<f32> = None;
        let mut output = ctx.run_ui(input, |ui| {
            app.ui_frame(ui);
            // 画完之后问一次当前动画进度（不改状态，只读）。
            probed = Some(ui.ctx().animate_value_with_time(id, 0.0, 0.0));
        });
        output.textures_delta.clear();
        probed
    };

    // 1) 选中一条，跑满：动画应当推进到接近 1。
    app.selected = Some("t-1".to_string());
    for _ in 0..44 {
        frame(&mut app, &mut clock);
    }
    // 2) 取消选中，跑 20 帧：`App::ui` 每帧都会调 reset，动画该被压回 0。
    app.selected = None;
    for _ in 0..20 {
        frame(&mut app, &mut clock);
    }
    // 3) 再选中：这一帧的动画值必须从低处起步（重播滑入）。
    app.selected = Some("t-1".to_string());
    frame(&mut app, &mut clock);
    // 直接问 animate_bool 的当前值（同样的 Id）。
    let mut input = frame_input();
    clock += 0.016;
    input.time = Some(clock);
    input.predicted_dt = 0.016;
    let mut t = 1.0;
    let mut output = ctx.run_ui(input, |ui| {
        t = ui
            .ctx()
            .animate_bool_with_time(id, true, super::app::drawer::ANIM_SECS);
    });
    output.textures_delta.clear();
    assert!(
        t < 0.9,
        "重开时动画值是 {t:.2}（应当从低处起步）—— App 没有在隐藏时 reset，\
         只有第一次打开会有滑入"
    );

    let _ = fs::remove_dir_all(dir);
}

/// 造一条最小可用的 `TaskView`。
fn task_view(id: &str) -> TaskView {
    TaskView {
        id: id.to_string(),
        url: "https://example.com/a.bin".to_string(),
        name: "a.bin".to_string(),
        path: "C:\\dl\\a.bin".to_string(),
        referer: None,
        status: "running".to_string(),
        pid: None,
        exit_code: None,
        log: "C:\\dl\\a.log".to_string(),
        progress: 0.0,
        total_len: Some(1024),
        delivered: Some(0),
        created_at: 0,
        updated_at: 0,
        start_at: None,
        hold_until: None,
        on_complete: None,
        attempts: 0,
        segments: Vec::new(),
        category: "other",
    }
}

/// **窗口图标与托盘同源**：都来自 `packaging/make-icon.py` 烘出的同一份画。
///
/// 窗口图标用 64×64（系统会按 DPI 缩放，源像素大一点更清楚），托盘用 32×32；
/// 两者必须是同一张图的两个分辨率，不能一个是新手绘、一个是旧手绘。
/// 托盘那一侧的立体判据见 `tray.rs` 的 `the_tray_icon_pixels_are_the_baked_asset`。
#[test]
fn the_window_icon_comes_from_the_same_baked_asset() {
    let icon = super::window_icon();
    assert_eq!(icon.width, 64, "窗口图标用 64×64");
    assert_eq!(icon.height, 64);
    assert_eq!(
        icon.rgba.len(),
        (64 * 64 * 4) as usize,
        "IconData 必须是 width*height*4 字节"
    );

    let px = |x: usize, y: usize| -> &[u8] {
        let i = (y * 64 + x) * 4;
        &icon.rgba[i..i + 4]
    };
    assert_eq!(px(0, 0)[3], 0, "squircle 之外必须透明");

    // 与新图标的三支箭结构对齐（判据理由见 tray.rs 同名用例）。
    let cream = |c: &[u8]| c[0] > 200 && c[1] > 180 && c[2] > 160;
    assert!(cream(px(64 * 30 / 100, 64 * 32 / 100)), "左上应是第二支箭");
    assert!(cream(px(64 * 70 / 100, 64 * 32 / 100)), "右上应是第三支箭");
    let gap = px(64 * 40 / 100, 64 * 40 / 100);
    assert!(
        !cream(gap),
        "两支箭之间应是背景色，实际 {gap:?} —— 单箭头的形态"
    );
    assert!(cream(px(32, 32)), "中心应是中间那支箭的杆");
}

/// **分段数据真的接到了界面上**：断点文件 → `TaskView::segments`。
///
/// 这条钉的是「接线」而不是「几何」（几何有 `segment_bar::tests`）。
/// 接线断掉时界面不会红、不会报错，只是那条分段条**永远不出现** ——
/// 所以必须有东西证明它真的被填进去了。
#[test]
fn a_task_view_carries_the_covered_intervals_from_the_state_file() {
    use crate::queue;

    let dir = std::env::temp_dir().join(format!("dlm-seg-view-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // 断点文件的命名由 queue::state_path 决定，别自己拼 —— 那是它的实现细节。
    let state = queue::state_path(&dir, "a.bin");
    std::fs::write(
        &state,
        r#"{"v":1,"validator":{"total_len":1000},"segments":[{"start":0,"end":99},{"start":300,"end":399},{"start":700,"end":999}]}"#,
    )
    .unwrap();

    let task = Task {
        video: false,
        id: "1".into(),
        url: "https://example.com/a.bin".into(),
        name: "a.bin".into(),
        referer: None,
        status: TaskStatus::Paused,
        dir: None,
        pid: None,
        exit_code: None,
        log: dir.join("a.log"),
        created_at: 0,
        updated_at: 0,
        start_at: None,
        hold_until: None,
        on_complete: None,
        attempts: 0,
        total_len: None,
        delivered: None,
        needs_secret: false,
    };
    let view = TaskView::from_task(&task, &dir);
    assert_eq!(
        view.segments,
        vec![(0, 99), (300, 399), (700, 999)],
        "断点里的覆盖集必须原样进到界面视图里"
    );
    assert_eq!(view.total_len, Some(1000), "归一化要用同一个总长");

    // 没有断点文件时必须老实给空 —— 界面靠它决定"画分段条"还是"说暂无"，
    // 给它一个假的满条比不给更糟。
    std::fs::remove_file(&state).unwrap();
    let view = TaskView::from_task(&task, &dir);
    assert!(view.segments.is_empty(), "没有断点就不许编出分段");

    let _ = std::fs::remove_dir_all(dir);
}

/// **暂停/删除后必须把 host 连接预算还回来**（2026-11-27 用户报的「继续后一直排队」）。
///
/// 默认 `connections = 8` 且 `per_host = 8`：一个任务就把这个 host 的额度吃满。
/// 暂停会把子进程从 `children` 移除，于是「子进程退出」那条归还路径再也看不到它 ——
/// 不靠每轮对账收回来，这个 host 就永久废掉，**任何**同 host 任务都起不来。
#[test]
fn a_finished_or_paused_task_had_to_return_its_host_budget() {
    let mut gate = super::runner::HostGate::new(8);
    gate.take("t-1", "https://example.com/a.bin", 8);
    assert!(
        !gate.allows("https://example.com/b.bin", 8),
        "8 + 8 > 8：额度吃满时同 host 起不来第二单（这就是 bug 的前提）"
    );

    // 任务已经不在 children 里（暂停会先移出再 kill）⇒ 对账要把它收回
    let changed = gate.reconcile(|_| false);
    assert!(changed, "有漏账就该报告变化，好让调用方落盘");
    assert!(
        gate.allows("https://example.com/b.bin", 8),
        "归还之后同 host 必须能再派 —— 否则就是用户看到的「永远排队」"
    );

    // 还在跑的绝不能被对账误收
    gate.take("t-2", "https://example.com/c.bin", 8);
    assert!(!gate.reconcile(|id| id == "t-2"), "还在跑的条目不该被回收");
    assert!(
        !gate.allows("https://example.com/d.bin", 8),
        "t-2 仍占着额度，这里必须还是假"
    );

    // 别的 host 不受影响（对账是按条目还，不是清空整张表）
    assert!(
        gate.allows("https://other.example/x.bin", 8),
        "不同 host 各算各的"
    );
}

/// **端点的 `pid` 是宿主"要不要拉起桌面端"的判据**，不能悄悄丢掉。
///
/// `host.rs` 的 `ensure_gui()` 靠"端点文件里的 pid 变了"判断新实例起来了 ——
/// 只判"文件存在"会读到上次崩溃留下的死端口，然后误判成"已经开着了"，
/// 于是一次下载都送不进队列。这个字段一旦被删，宿主侧只会表现为"永远超时"，
/// 而宿主和 GUI 各自都有用例绿着，谁也不会红。所以在这里钉住。
#[test]
fn the_endpoint_file_carries_the_pid_the_native_host_needs() {
    let endpoint = super::Endpoint {
        port: 1234,
        token: "tok".to_string(),
        pid: std::process::id(),
        started_at: 1,
        api: super::AGENT_API,
    };
    let text = serde_json::to_string(&endpoint).expect("端点应当能序列化");
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(
        value.get("pid").and_then(|v| v.as_u64()).is_some(),
        "端点文件必须带 pid：宿主靠它区分「新实例」与「上次崩溃留下的旧文件」，实际：{text}"
    );
}

/// **命令面板在矮窗口里不许冲出视口**（2026-11-27 用户截图：面板底部被裁，
/// 「打开保存目录」「检查更新」那几条看不见）。
///
/// 根因是 `egui::Window` 默认随内容长高，而这里既没 `max_height` 也没 `ScrollArea`。
/// 修法是「加滚动、不做分页」（命令总数固定十几条，分页要多两个交互，不值）。
///
/// 这条用例断言的是**上一帧面板的真实上下边**，不是"代码里写了 max_height"。
#[test]
fn the_command_palette_stays_inside_a_short_window() {
    let (mut app, dir) = test_app("palette-short", vec![]);
    let ctx = egui::Context::default();
    app.palette_open = true;
    app.palette_query.clear();

    // 420 高：比"15 条命令 + 每条一行说明"矮得多，修之前底边会远超这个数。
    let mut output = ctx.run_ui(frame_input_sized(900.0, 420.0), |ui| app.ui_frame(ui));
    output.textures_delta.clear();
    // 第二帧：窗口尺寸要一帧才稳（首帧还在测量）。
    let mut output = ctx.run_ui(frame_input_sized(900.0, 420.0), |ui| app.ui_frame(ui));
    output.textures_delta.clear();

    let (top, bottom) = app.palette_last_rect.expect("命令面板应当画出来了");
    assert!(top >= 0.0, "面板上边 {top} 跑出视口");
    assert!(
        bottom <= 420.5,
        "面板底边 {bottom} 超出 420 高的视口 —— 用户会看不见最后几条命令"
    );

    let _ = fs::remove_dir_all(dir);
}

/// 高度上限的算术：矮窗口压到下限，常规窗口按视口让出锚点与底部呼吸。
#[test]
fn palette_height_is_clamped_to_the_viewport() {
    use super::app::palette::palette_max_height;
    assert_eq!(palette_max_height(700.0), 586.0, "700 - 90 - 24");
    assert_eq!(
        palette_max_height(200.0),
        180.0,
        "极小窗口也要有个下限，别塌成一条缝"
    );
}

/// **「滚到选中项」的标志必须活到下一帧的绘制**。
///
/// 第一版把这个标志在键盘处理里置真、又在**同一帧末尾**无条件清掉：
/// 绘制时它永远是假，方向键把选中项挪出视野后，列表一动不动 ——
/// 而所有用例照样绿（它们只断言"面板没超出视口"，管不到"滚没滚"）。
///
/// 这个 bug 是真界面自动化按方向键截图才发现的。
/// 这里必须**喂真的 ArrowDown 事件**：手动置标志测不出来 ——
/// 那样帧首 take 就能读到，帧尾再清也不影响这一帧（第一版用例就写错了）。
#[test]
fn the_palette_scroll_flag_survives_into_the_next_frame() {
    let (mut app, dir) = test_app("palette-scroll-flag", vec![]);
    let ctx = egui::Context::default();
    app.palette_open = true;
    app.palette_query.clear();

    // 帧 1：空跑，把标志清干净
    let mut output = ctx.run_ui(frame_input_sized(900.0, 420.0), |ui| app.ui_frame(ui));
    output.textures_delta.clear();
    assert!(!app.palette_scroll_seen, "没按方向键时不该要求滚动");

    // 帧 2：真的按一次方向键 —— 标志在这一帧**末尾**被置真
    let mut input = frame_input_sized(900.0, 420.0);
    input.events.push(egui::Event::Key {
        key: egui::Key::ArrowDown,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::default(),
    });
    let mut output = ctx.run_ui(input, |ui| app.ui_frame(ui));
    output.textures_delta.clear();

    // 帧 3：不按键。绘制时**必须**读到上一次留下的标志
    let mut output = ctx.run_ui(frame_input_sized(900.0, 420.0), |ui| app.ui_frame(ui));
    output.textures_delta.clear();
    assert!(
        app.palette_scroll_seen,
        "方向键之后的那一帧没读到「滚到选中项」—— 标志被同一帧清掉了，\
         选中项会走到看不见的地方"
    );
    assert!(
        !app.palette_scroll_to_sel,
        "读到之后要消费掉（take），否则每帧都往中间拽"
    );

    let _ = fs::remove_dir_all(dir);
}

/// **外部下载并进列表**（用户：那条独立横带「很丑」，要并进队列并加「外部」标签）。
///
/// 两条要守的：
/// 1. 队列里已有的同名任务必须排掉 —— 否则同一个文件会同时出现在任务行和外部行；
/// 2. 有外部下载时这一帧要画得出来，而且**不改变它的数据**（纯只读）。
///
/// 外部行**不计入**左侧计数：计数来自 `tasks()`，外部下载不是任务，天然不在里面。
#[test]
fn foreign_downloads_become_read_only_rows_in_the_list() {
    use crate::queue::External;

    let foreign = |name: &str| External {
        name: name.to_string(),
        total: 1000,
        delivered: 250,
        segments: vec![(0, 249)],
        path: std::path::PathBuf::from(name),
    };

    let known: std::collections::HashSet<String> = ["queued.mp4".to_string()].into_iter().collect();
    let kept = super::app::externals::without_known(
        vec![foreign("queued.mp4"), foreign("outside.mp4")],
        &known,
    );
    assert_eq!(kept.len(), 1, "队列里已有的必须排掉");
    assert_eq!(kept[0].name, "outside.mp4");
    assert!((kept[0].percent() - 25.0).abs() < 1e-6, "250/1000");

    // 真有外部下载时，这一帧要画得出来（与任务行共用滚动区），且不许改动数据
    let (mut app, dir) = test_app(
        "externals-rows",
        vec![task_view_named("a.bin", TaskStatus::Done)],
    );
    app.externals = vec![foreign("outside.mp4")];
    // 把"下次扫描"推到很远的将来：否则这一帧会去扫**真实的** Downloads 目录
    app.externals_next_at = Some(std::time::Instant::now() + std::time::Duration::from_secs(600));
    let ctx = egui::Context::default();
    let mut output = ctx.run_ui(frame_input(), |ui| app.ui_frame(ui));
    output.textures_delta.clear();
    assert_eq!(app.externals.len(), 1, "渲染不该把外部列表冲掉");

    let _ = fs::remove_dir_all(dir);
}

/// **右键菜单必须在行的任何位置都能出来，与右栏开没开无关**。
///
/// 用户 2026-11-27 报「右键菜单只会在右侧栏打开时触发」。物理右键在无头模式下
/// 被策略禁掉，所以这里直接喂 `PointerButton::Secondary` 事件来定位：
/// 在**名称区 / 中段 / 右侧空白**三处各点一次，分别在不打开与打开右栏两种状态下。
///
/// 这条用例的价值在于"哪一处失灵"是打印出来的，不是猜的。
#[test]
fn right_click_opens_the_row_menu_anywhere_on_the_row() {
    let (mut app, dir) = test_app("ctx-menu", vec![task_view_named("a.bin", TaskStatus::Done)]);
    let ctx = egui::Context::default();

    // 先跑两帧让布局稳定（首帧还在测量）
    for _ in 0..2 {
        let mut out = ctx.run_ui(frame_input(), |ui| app.ui_frame(ui));
        out.textures_delta.clear();
    }

    let right_click = |ctx: &egui::Context, app: &mut super::app::App, pos: egui::Pos2| {
        let mut input = frame_input();
        input.events.push(egui::Event::PointerMoved(pos));
        input.events.push(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed: true,
            modifiers: egui::Modifiers::default(),
        });
        input.events.push(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed: false,
            modifiers: egui::Modifiers::default(),
        });
        let mut out = ctx.run_ui(input, |ui| app.ui_frame(ui));
        out.textures_delta.clear();
        app.context_menu_for.take()
    };

    // 行大致在 y≈100（工具条 50 + 表头）；x 从侧栏 212 之后开始。
    // 三个位置分别代表：名称区、中段（进度条）、右侧空白。
    let probes = [
        ("名称区", egui::pos2(320.0, 100.0)),
        ("中段", egui::pos2(620.0, 100.0)),
        ("右侧空白", egui::pos2(870.0, 100.0)),
    ];

    let mut closed_failures = Vec::new();
    for (label, pos) in probes {
        // 每次先关掉右栏，再右键
        app.selected = None;
        let mut out = ctx.run_ui(frame_input(), |ui| app.ui_frame(ui));
        out.textures_delta.clear();
        if right_click(&ctx, &mut app, pos).is_none() {
            closed_failures.push(label);
        }
    }
    assert!(
        closed_failures.is_empty(),
        "右栏关着时，这些位置右键没出菜单：{closed_failures:?}"
    );

    let mut open_failures = Vec::new();
    for (label, pos) in probes {
        app.selected = Some("a.bin".to_string());
        let mut out = ctx.run_ui(frame_input(), |ui| app.ui_frame(ui));
        out.textures_delta.clear();
        if right_click(&ctx, &mut app, pos).is_none() {
            open_failures.push(label);
        }
    }
    assert!(
        open_failures.is_empty(),
        "右栏打开时，这些位置右键没出菜单：{open_failures:?}"
    );

    let _ = fs::remove_dir_all(dir);
}

/// **表头与行必须拿到同样的宽度**，否则列一定错位（图 2 里表头压到右栏底下就是它）。
///
/// 两者都调 `columns(rect)`，错位只可能来自"传进去的 rect 不同"。
/// 这条用例把两个宽度直接比出来 —— 不是靠看截图。
///
/// **踩过的坑**：第一版跑出来两个都是 908（"通过"），因为测试里**时间不前进**，
/// 右栏的滑入动画（`animate_bool_with_time`）永远停在起点，宽度根本没缩小。
/// 所以这里显式推进 `RawInput::time`，让动画真的走完再量。
#[test]
fn the_table_header_and_rows_share_the_same_width() {
    let (mut app, dir) = test_app(
        "thead-width",
        vec![task_view_named("a.bin", TaskStatus::Done)],
    );
    let ctx = egui::Context::default();

    let mut clock = 0.0f64;
    let frame = |app: &mut super::app::App, clock: &mut f64| {
        *clock += 0.2;
        let mut input = frame_input();
        input.time = Some(*clock);
        let mut out = ctx.run_ui(input, |ui| app.ui_frame(ui));
        out.textures_delta.clear();
    };

    for _ in 0..3 {
        frame(&mut app, &mut clock);
    }
    let (closed_thead, closed_row) = (app.thead_w, app.row_w);
    println!("右栏关闭: 表头宽 {closed_thead:.1} / 行宽 {closed_row:.1}");
    assert!(
        (closed_thead - closed_row).abs() <= 12.0,
        "右栏关闭时表头宽 {closed_thead:.1} 与行宽 {closed_row:.1} 差太多"
    );

    app.selected = Some("a.bin".to_string());
    // 右栏是滑入的：多跑几帧把动画走完
    for _ in 0..12 {
        frame(&mut app, &mut clock);
    }
    let (open_thead, open_row) = (app.thead_w, app.row_w);
    println!("右栏打开: 表头宽 {open_thead:.1} / 行宽 {open_row:.1}");
    assert!(
        open_row < closed_row - 100.0,
        "右栏打开后行宽应当明显变窄（关时 {closed_row:.1}，开时 {open_row:.1}）—— \
         如果没变，说明这条用例没真正测到右栏占位"
    );
    assert!(
        (open_thead - open_row).abs() <= 12.0,
        "右栏打开时表头宽 {open_thead:.1} 与行宽 {open_row:.1} 差太多 —— \
         表头没跟着右栏收窄，列头就会跑到抽屉底下"
    );

    let _ = fs::remove_dir_all(dir);
}

/// **用时与平均速度**（用户：剩余时间右边加"实际用时"；原来的速度改平均速度）。
///
/// 两件事要说清：
/// 1. 用时是**墙钟时间**，含排队与暂停 —— 队列里拿不到"纯下载"的时间，内核也没回报；
/// 2. 进行中用 `now`，已完成/失败用 `updated_at`，否则已完成的任务用时会一直涨。
#[test]
fn elapsed_and_average_speed_use_wall_clock_not_instantaneous() {
    use super::app::list::{avg_speed_text, elapsed_text};

    let mut task = task_view_named("a.bin", TaskStatus::Running);
    task.created_at = 1_000;
    task.updated_at = 1_090;
    task.delivered = Some(10 * 1_048_576);

    // 进行中：拿 now 算
    assert_eq!(elapsed_text(&task, 1_120), "2 分", "1120-1000 = 120 秒");
    // 已完成：拿 updated_at 算，与 now 无关
    task.status = "done".to_string();
    assert_eq!(
        elapsed_text(&task, 9_999),
        "1 分 30 秒",
        "已完成的任务不能用 now，否则用时会一直涨"
    );
    // 平均速度 = 已下 / 用时（10 MiB / 90 秒）
    let avg = avg_speed_text(&task, 9_999);
    assert!(avg.ends_with("/s"), "平均速度要有单位：{avg}");
    assert!(
        avg.starts_with("113") || avg.starts_with("114"),
        "10 MiB / 90s ≈ 116508 B/s，实际 {avg}"
    );

    // 边界：还没下到东西 / 时间为 0 ⇒ 都给「—」，不许显示 0 B/s 或 inf
    task.delivered = None;
    assert_eq!(avg_speed_text(&task, 9_999), "—");
    task.delivered = Some(1024);
    task.created_at = 5_000;
    task.updated_at = 5_000;
    assert_eq!(
        elapsed_text(&task, 5_000),
        "—",
        "零秒不给 0 秒，给一个破折号"
    );
    assert_eq!(avg_speed_text(&task, 5_000), "—");
}

/// **文件名中间省略**（用户：图4 那些超长文件名把「大小」列顶开了）。
///
/// 关键是**尾巴要留住**：扩展名和 `(1)` 这种重名序号在结尾，正是"这是哪个文件"
/// 的判据。旧的 `elide(name, 46)` 写死字数，右栏一打开列变窄就直接压到下一列上。
#[test]
fn long_file_names_keep_their_tail_when_elided() {
    use super::app::list::elide_middle;

    // 短名字一个字都不动
    assert_eq!(elide_middle("a.bin", 30), "a.bin");
    assert_eq!(
        elide_middle("Inkling-2-Mini.gguf", 30),
        "Inkling-2-Mini.gguf"
    );

    // 长名字：中间省略，但扩展名与序号必须还在
    let long = "Inkling-2-Mini-UD-IQ3_XXS (1).gguf";
    let out = elide_middle(long, 20);
    assert!(out.contains('…'), "该省略：{out}");
    assert!(out.ends_with(".gguf"), "尾巴（扩展名）必须留住：{out}");
    assert!(out.starts_with("Inkling"), "开头也该留一点：{out}");
    assert!(out.chars().count() <= 20, "不能超预算：{out}");

    // 极小的预算也不许 panic，且仍然带省略号
    let tiny = elide_middle(long, 3);
    assert!(tiny.contains('…'), "{tiny}");

    // 全中文名字同样适用
    let cn = "这是一个特别长的中文文件名字用来测试省略逻辑.zip";
    let out = elide_middle(cn, 16);
    assert!(out.ends_with(".zip"), "中文名也要留住扩展名：{out}");
}

/// **视频任务派发时带 `--video`**，普通任务不带。
///
/// 这条守住的是"界面里那个勾选框真的一路走到了命令行"：
/// `Ticket::Add` → `queue::Task.video`（落盘）→ `child_args`。
/// 中间任何一环丢了，用户在界面上勾了也白勾 —— 而且失败得很晚（下回来一个网页）。
#[test]
fn a_video_task_is_dispatched_with_the_video_flag() {
    let mut task = Task {
        video: false,
        id: "1-0".to_string(),
        url: "https://www.bilibili.com/video/BV1atse6EEfx".to_string(),
        name: "BV1atse6EEfx.mp4".to_string(),
        referer: None,
        status: TaskStatus::Queued,
        pid: None,
        exit_code: None,
        log: std::path::PathBuf::from("x.log"),
        created_at: 0,
        updated_at: 0,
        start_at: None,
        hold_until: None,
        on_complete: None,
        attempts: 0,
        dir: None,
        total_len: None,
        delivered: None,
        needs_secret: false,
    };

    let plain: Vec<String> = child_args(&task, None, &RuntimeTuning::default())
        .iter()
        .map(|a| a.to_string_lossy().to_string())
        .collect();
    assert!(
        !plain.iter().any(|a| a == "--video"),
        "普通任务不该带 --video：{plain:?}"
    );

    task.video = true;
    let video: Vec<String> = child_args(&task, None, &RuntimeTuning::default())
        .iter()
        .map(|a| a.to_string_lossy().to_string())
        .collect();
    assert!(
        video.iter().any(|a| a == "--video"),
        "视频任务必须带 --video，否则下回来的是网页：{video:?}"
    );
}

/// **`/api/add` 收下 video 标记**，而且只认真正的布尔 true。
///
/// 判错有两个方向：把普通文件当视频（白等 yt-dlp）、把视频当普通文件
/// （下回来一个网页）。所以字符串 "true"、数字 1 一律不算 —— 不靠猜。
#[test]
fn add_fields_only_accept_a_real_boolean_video_flag() {
    use crate::gui::http::parse_add_fields;

    let base = r#"{"url":"https://www.bilibili.com/video/BV1","name":"BV1.mp4"}"#;
    let plain = parse_add_fields(base.as_bytes()).expect("基础入参要能过");
    assert!(!plain.video, "没给就是普通下载");

    let with_true = base.replace('}', r#","video":true}"#);
    let yes = parse_add_fields(with_true.as_bytes()).expect("带 video:true 要能过");
    assert!(yes.video, "扩展明确说是视频，就得是视频");

    let with_string = base.replace('}', r#","video":"true"}"#);
    let no = parse_add_fields(with_string.as_bytes()).expect("非布尔也不该报错");
    assert!(!no.video, "字符串 true 不算");

    let with_one = base.replace('}', r#","video":1}"#);
    let no2 = parse_add_fields(with_one.as_bytes()).expect("数字也不该报错");
    assert!(!no2.video, "数字 1 不算");
}

/// **右键菜单必须在右栏关着时也活得下去。**
///
/// 用户 2026-11-27 报「右键菜单只会在右侧栏打开时触发」。三版观测才定位到：
/// 一版看 `context_menu_for`（只记本帧）、一版查 `any_popup_open`（0.37 是私有的），
/// 都不成立；最后用 `Memory::areas().visible_layer_ids()`（菜单是独立图层）才看清：
///
/// ```
/// 修前 drawer_open=false: 点前 1 / 当帧 2 / 次帧 1 / 再一帧 1   ← 一帧就没了
/// 修前 drawer_open=true : 点前 1 / 当帧 2 / 次帧 2 / 再一帧 2   ← 一直活着
/// ```
///
/// 根因：右键顺带设了 `selected` ⇒ 右栏张开 ⇒ 列表同一帧变窄 ⇒ 弹窗失去锚点。
/// 修法：右键只设 `context_target`（只做高亮），不碰 `selected`。
#[test]
fn the_row_menu_survives_a_right_click_with_the_drawer_closed() {
    let (mut app, dir) = test_app(
        "ctx-layers",
        vec![task_view_named("a.bin", TaskStatus::Done)],
    );
    let ctx = egui::Context::default();
    let mut clock = 0.0f64;
    let frame = |app: &mut super::app::App, clock: &mut f64, events: Vec<egui::Event>| {
        *clock += 0.2;
        let mut input = frame_input();
        input.time = Some(*clock);
        input.events = events;
        let mut out = ctx.run_ui(input, |ui| app.ui_frame(ui));
        out.textures_delta.clear();
        ctx.memory(|m| m.areas().visible_layer_ids().len())
    };

    let probe = |app: &mut super::app::App, clock: &mut f64, drawer_open: bool| -> (usize, usize) {
        app.selected = if drawer_open {
            Some("a.bin".to_string())
        } else {
            None
        };
        for _ in 0..6 {
            frame(app, clock, Vec::new());
        }
        let before = frame(app, clock, Vec::new());
        let pos = egui::pos2(400.0, 110.0);
        let mut events = vec![egui::Event::PointerMoved(pos)];
        for pressed in [true, false] {
            events.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Secondary,
                pressed,
                modifiers: egui::Modifiers::default(),
            });
        }
        let on_click = frame(app, clock, events);
        // 再看两帧：如果菜单被"右栏张开导致的重排"带走，这两帧之后层数会掉回来
        let after1 = frame(app, clock, Vec::new());
        let after2 = frame(app, clock, Vec::new());
        println!(
            "drawer_open={drawer_open}: 点前 {before} / 点当帧 {on_click} / 次帧 {after1} / 再一帧 {after2}"
        );
        (on_click, after2)
    };

    let (click_closed, later_closed) = probe(&mut app, &mut clock, false);
    let (click_open, later_open) = probe(&mut app, &mut clock, true);

    assert!(
        click_closed > 0 || click_open > 0,
        "一帧都没多出来 ⇒ 这个探针本身不成立（菜单不是独立图层？）"
    );
    assert_eq!(
        click_closed, click_open,
        "右栏开/关两种状态下，右键当帧多出来的图层数应当一致"
    );
    assert_eq!(
        later_closed, later_open,
        "两帧之后：右栏关着时菜单消失了、开着时还在 —— 这正是用户报的那个现象"
    );
    // 再钉一条读得懂的：右键**不该**把右栏打开（那正是菜单被带走的起因）
    app.selected = None;
    app.context_target = None;
    for _ in 0..6 {
        frame(&mut app, &mut clock, Vec::new());
    }
    let pos = egui::pos2(400.0, 110.0);
    let mut events = vec![egui::Event::PointerMoved(pos)];
    for pressed in [true, false] {
        events.push(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: egui::Modifiers::default(),
        });
    }
    frame(&mut app, &mut clock, events);
    assert!(
        app.selected.is_none(),
        "右键把右栏打开了 —— 列表会因此变窄、菜单下一帧就被带走"
    );
    assert_eq!(
        app.context_target.as_deref(),
        Some("a.bin"),
        "右键该把「菜单在说哪一行」标出来（只高亮）"
    );
    let _ = fs::remove_dir_all(dir);
}

/// **表头与行算出来的列坐标必须一模一样**（H3「表头与列错位」的判据）。
///
/// 之前只比了宽度（相等），那是**不够的**：`columns()` 是按 `rect.left()/right()`
/// 定位的，宽度一样而**原点**不同，列照样会整体错位。
/// 这条比四个实数：矩形的左边界、文件名列左缘、大小列右缘、状态列左缘。
#[test]
fn the_table_header_and_rows_compute_the_same_column_positions() {
    let (mut app, dir) = test_app(
        "thead-cols",
        vec![task_view_named("a.bin", TaskStatus::Done)],
    );
    let ctx = egui::Context::default();
    let mut clock = 0.0f64;
    let frame = |app: &mut super::app::App, clock: &mut f64| {
        *clock += 0.2;
        let mut input = frame_input();
        input.time = Some(*clock);
        let mut out = ctx.run_ui(input, |ui| app.ui_frame(ui));
        out.textures_delta.clear();
    };

    for drawer_open in [false, true] {
        app.selected = if drawer_open {
            Some("a.bin".to_string())
        } else {
            None
        };
        for _ in 0..8 {
            frame(&mut app, &mut clock);
        }
        let (tl, tn, ts, tt) = app.thead_cols;
        let (rl, rn, rs, rt) = app.row_cols;
        println!(
            "drawer_open={drawer_open}: 表头 左{tl:.1} 名{tn:.1} 大小{ts:.1} 状态{tt:.1} / 行 左{rl:.1} 名{rn:.1} 大小{rs:.1} 状态{rt:.1}"
        );
        // 列坐标一致还不够：**列内文字的起点**也要对齐。
        // 图 2 那张截图里"表头与列错位"，其实是行里的文件名被类型图标右推了 19pt
        // 而表头标签没跟着移 —— 列坐标一直是对的。
        assert!(
            (app.thead_name_x - app.row_name_x).abs() <= 0.5,
            "「文件名」文字起点不一致：表头 {:.1} / 行 {:.1} —— 行里让了图标的位置，表头也要让",
            app.thead_name_x,
            app.row_name_x
        );
        for (name, a, b) in [
            ("矩形左边界", tl, rl),
            ("文件名列左缘", tn, rn),
            ("大小列右缘", ts, rs),
            ("状态列左缘", tt, rt),
        ] {
            assert!(
                (a - b).abs() <= 1.0,
                "drawer_open={drawer_open} 时「{name}」表头 {a:.1} 与行 {b:.1} 差了 {:.1}pt —— 列一定错位",
                (a - b).abs()
            );
        }
    }
    let _ = fs::remove_dir_all(dir);
}

/// **设置里的代理必须真的传到下载子进程**（2026-11-27 实测漏过一次）。
///
/// 那次的表现：把代理填成一个必然拒绝连接的端口，下载照样成功 —— 因为
/// `proxy::env_pairs` 定义了却**一次都没被调用**，`dlm.exe` 子进程完全不知道有代理。
/// 这条用例钉的是"派发前把环境变量组好"这一步。
#[test]
fn the_proxy_setting_reaches_the_download_child() {
    use super::runner::child_env;

    // 没配代理 ⇒ 一个变量都不设。
    // 不许设成空串：那会让 reqwest 以为"要走一个空代理"，比不设更糟。
    let plain = child_env(&RuntimeTuning::default());
    assert!(plain.is_empty(), "没配代理时不该设任何代理变量：{plain:?}");

    let tuning = RuntimeTuning {
        max_parallel: 2,
        proxy: crate::proxy::parse_proxy("http://127.0.0.1:7890").expect("写法合法"),
        ..RuntimeTuning::default()
    };
    let env = child_env(&tuning);
    let names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
    for want in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        assert!(names.contains(&want), "缺 {want}：{names:?}");
        let value = env
            .iter()
            .find(|(k, _)| k == want)
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert!(value.contains("127.0.0.1:7890"), "{want} 的值不对：{value}");
    }
}

/// **检查更新失败时要改用代理再试一次**（用户 2026-11-28 的要求）。
///
/// 这条在两个死端口上验：直连端口没人听、代理端口也没人听，
/// 于是最终错误里必须**同时**提到"直连失败"与"改用代理"，并且带上代理地址。
/// 它证明的是"第二条路真的走了"，而不是"报了错"。
#[test]
fn the_update_check_falls_back_to_the_proxy_when_direct_fails() {
    // 两个"必然没人听"的端口：先要一个，再要一个，避免撞上同一个。
    let free_port = || {
        let l = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("要临时端口");
        l.local_addr().expect("addr").port()
    };
    // 用 `.invalid` 域名而不是回环地址：回环地址按设计**不走代理**（那是本机 API），
    // 拿它测会永远走"直连失败就算完"那一支。`.invalid` 是保留 TLD，DNS 必然解析失败，
    // 所以既触发回退、又不需要真联网。
    let url = "http://dlm-update-fallback.invalid/latest.json".to_string();
    let proxy_text = format!("http://127.0.0.1:{}", free_port());
    let proxy = crate::proxy::parse_proxy(&proxy_text)
        .expect("写法合法")
        .expect("是 Some");

    let view = super::check_update(&url, &local_now(), Some(&proxy));
    let err = view.error.unwrap_or_default();
    assert!(err.contains("直连失败"), "要说明第一次是怎么失败的：{err}");
    assert!(err.contains("改用代理"), "要说明试过代理：{err}");
    assert!(
        err.contains(&proxy_text),
        "要带出用的是哪个代理（脱敏后）：{err}"
    );

    // 没配代理时不该出现"代理"字样 —— 那条路不存在。
    let view = super::check_update(&url, &local_now(), None);
    let err = view.error.unwrap_or_default();
    assert!(err.contains("直连失败") || err.contains("error"), "{err}");
    assert!(!err.contains("改用代理"), "没配代理就别提代理：{err}");
}

/// **同时跑几个任务**现在是设置项（以前写死 2），而且要能搜到、范围合理。
#[test]
fn the_parallel_task_limit_is_a_setting_with_sane_bounds() {
    // 默认值：与旧行为一致（2），不能让老用户升级后突然变成一次跑 8 个
    let fresh = crate::gui::settings::Settings::default();
    assert_eq!(fresh.max_parallel, 2, "默认值要等于旧行为");

    // 旧的 settings.json 没有这一位，必须还能读出来并落到默认值
    let old = r#"{"connections":4}"#;
    let parsed: crate::gui::settings::Settings =
        serde_json::from_str(old).expect("缺字段不该让整个文件失效");
    assert_eq!(parsed.max_parallel, 2);

    // 设置页能搜到它
    let hits = super::app::settings_spec::search("同时");
    assert!(
        hits.iter()
            .any(|s| s.key == super::app::settings_spec::SettingKey::MaxParallel),
        "标题里提到「同时」就该搜到"
    );

    // RuntimeTuning 真的把它带过去（否则改了设置不生效）
    let tuned =
        super::RuntimeTuning::from_settings_with(&fresh, std::path::Path::new("D:/x"), false);
    assert_eq!(tuned.max_parallel, fresh.max_parallel);

    // 改设置 ⇒ tuning 跟着变。这是"改完立刻生效"的前提：
    // 派发那一步读的是 `tuning.max_parallel`，这里没接上就永远是默认值。
    let mut bumped = fresh.clone();
    bumped.max_parallel = 5;
    let tuned =
        super::RuntimeTuning::from_settings_with(&bumped, std::path::Path::new("D:/x"), false);
    assert_eq!(
        tuned.max_parallel, 5,
        "设置改了 tuning 没跟着变，说明没接线"
    );
}

/// **视频任务的进度要能显示在列表里**（2026-11-28：视频任务看着像没在动）。
///
/// 普通任务的进度来自断点文件；视频任务没有断点文件，进度由 yt-dlp 写进
/// 日志旁边那个小文件。这条用例钉住两件事：
/// 1. 路径规则（`<日志>.progress.json`）—— 两边算出来必须是同一个；
/// 2. 快照真的会读它，并且算成百分比。
#[test]
fn a_video_task_reads_its_progress_from_the_sidecar() {
    use super::runner::video_progress_path;

    let dir = std::env::temp_dir().join(format!("dlm-vprog-snap-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let log = dir.join("t1.log");
    let sidecar = video_progress_path(&log);
    assert_eq!(
        sidecar.file_name().unwrap().to_string_lossy(),
        "t1.log.progress.json",
        "路径规则要一眼看得出来"
    );

    fs::write(&sidecar, r#"{"total_len":1000,"delivered":250}"#).unwrap();
    let mut task = task_view_named("v.mp4", TaskStatus::Running);
    task.log = log.to_string_lossy().to_string();
    // 用队列真实的建任务通路造一条视频任务（Task 没有 Default，手拼容易漏字段）
    let mut store = crate::queue::QueueStore::load(dir.join("queue.json")).expect("建队列");
    let built = store
        .add_with_dir(
            "https://x.example/v",
            "v.mp4",
            None,
            None,
            None,
            None,
            None,
            &dir,
        )
        .expect("建任务");
    {
        if let Some(t) = store.find_mut(&built.id) {
            t.video = true;
            t.log = std::path::PathBuf::from(&task.log);
        }
        let queued = store.tasks().iter().find(|t| t.id == built.id).unwrap();
        let view = crate::gui::snapshot::TaskView::from_task(queued, &dir);
        assert_eq!(view.total_len, Some(1000), "大小要来自小文件");
        assert_eq!(view.delivered, Some(250));
        assert!(
            (view.progress - 25.0).abs() < 0.01,
            "进度 {}%",
            view.progress
        );
    }

    let _ = fs::remove_dir_all(&dir);
}
