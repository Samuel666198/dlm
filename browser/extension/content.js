// 页面里的 dlm 悬浮球：检测到的下载、进行中进度、确认后交付。
// 组件住在 shadow DOM 里，避免被站点 CSS 污染；所有用户数据只用 textContent 写入。
// 悬浮球可拖动，位置存 chrome.storage.local；空闲 5 秒后降到 55% 透明。
//
// ===================================================================
// 存活守卫（2026-11-18）—— 修 "Uncaught Error: Extension context invalidated"
// ===================================================================
//
// ## 错误是怎么来的
//
// 扩展被重载或更新后，浏览器让**旧的 content script 失去扩展上下文**：
// `chrome.runtime` 变成空的/失效的，再调用就抛 `Extension context invalidated`。
// 但旧脚本**还在页面里活着**，它注册的定时器、监听器照旧触发 —— 而本文件
// 第 1062 行有一个 `setInterval(refreshMedia, 1500)`，于是**每 1.5 秒抛一次**
// 未捕获异常，直到用户关掉那个标签页。用户截图里刷屏的就是这个。
//
// ## 三条原则
//
// 1. **所有 chrome.* 调用必须走本层**。原来 15 处 `chrome.runtime.*` + 9 处
//    `chrome.storage.*` 散在各处，只有两处零散 try/catch（L1082/L1108），
//    而抛错的那一处（refreshMedia 的第一句）恰好没有 —— 散着写必然漏。
// 2. **一旦确认失效就立刻自杀**：清掉所有定时器、摘掉悬浮球，不再执行任何逻辑。
//    否则报错只是变少，不会停。
// 3. **对用户说一句**：悬浮球变成"扩展已更新，刷新页面生效"。悄悄死掉的话，
//    用户只会觉得球坏了。
//
// ## 为什么不用 `chrome.runtime.onDisconnect`
//
// content script 直接 load 时没有 port 可断，也不保证能拿到 SW 的连接事件；
// 最可靠的信号就是**调用本身抛错**（或 `chrome.runtime?.id` 变 undefined）。
// 所以判据是"调一次看结果"，而不是"等一个事件"。

/** 脚本是否还活着。一旦置 false，所有 chrome.* 调用与渲染都早退。 */
let alive = true;

/** 注册过的一次性清理动作（定时器 id、要摘的 DOM 回调等）。 */
const cleanups = [];

/** 记一个要在失效时执行的清理动作。 */
function onDeath(fn) {
  cleanups.push(fn);
}

/** 整个脚本退役：清定时器、摘监听、把球换成提示。幂等。 */
function die(reason) {
  if (!alive) return;
  alive = false;
  // 清定时器：这是止住"每 1.5 秒刷一次错"的关键。
  for (const fn of cleanups.splice(0)) {
    try {
      fn();
    } catch (_) {
      /* 清理本身失败就算了，不能因此再抛一次 */
    }
  }
  try {
    if (shadow && host) {
      // 不要直接 remove：让人看到"为什么球不动了"，比球凭空消失好。
      const ball = shadow.getElementById("dlm-ball");
      if (ball) {
        ball.textContent = "⟳";
        ball.title = reason || "扩展已更新，点一下刷新本页";
        // 不压到 0.45 那么淡：这个是"要用户做点什么"的状态，
        // 太淡会让人以为球坏了，然后就再也不看这里。
        ball.style.opacity = "0.65";
        // 退役之后球本身已经没有功能了，与其把点击也关掉、留个死球，
        // 不如让它变成"点一下刷新本页"的入口 —— 刷新是用户主动点的。
        ball.style.pointerEvents = "auto";
        ball.style.cursor = "pointer";
        ball.onclick = () => {
          try {
            location.reload();
          } catch (_) {
            /* 刷新失败就算了，别在退役路径上再抛一次 */
          }
        };
      }
      const ver = shadow.getElementById("dlm-ver");
      if (ver) ver.textContent = "需刷新";
    }
  } catch (_) {
    /* shadow 可能已经被别处摘掉 */
  }
}

/**
 * 判断一次失败是不是"扩展上下文没了"。
 *
 * 三路证据，任意一条成立就算：
 * - 抛出的错误消息里带 `Extension context invalidated` / `context invalidated`
 * - `chrome.runtime` 或它的 `id` 已经没了（重载后这是常态）
 * - 回调里 `chrome.runtime.lastError` 报的是同一类消息
 */
function isContextGone(err) {
  const msg = (err && (err.message || String(err))) || "";
  if (/context invalidated|Extension context invalidated|Receiving end does not exist/i.test(msg)) {
    return true;
  }
  try {
    if (!chrome || !chrome.runtime) return true;
    // 重载后 `chrome.runtime.id` 会变成 undefined —— 这是最直接的证据。
    if (!chrome.runtime.id) return true;
  } catch (_) {
    // 连 `chrome` 都读不到，就是没了。
    return true;
  }
  return false;
}

/**
 * 判断当前上下文是否还可用（不抛错）。
 *
 * 用于**定时器回调的第一句**：比 try/catch 更便宜，也更早。
 */
function contextOk() {
  if (!alive) return false;
  try {
    return !!(chrome && chrome.runtime && chrome.runtime.id);
  } catch (_) {
    return false;
  }
}

/**
 * 包一次 chrome.* 调用：失效即退役，绝不把异常漏到页面。
 *
 * `fn` 里做实际的 chrome 调用；返回值原样返回。抛错时返回 `undefined`
 * 并在确认是上下文失效时调 [`die`]。
 *
 * **所有 chrome.* 调用都必须包在这里** —— 这是本文件唯一的纪律。
 */
function guarded(fn) {
  if (!contextOk()) {
    die("扩展已更新，刷新页面生效");
    return undefined;
  }
  try {
    return fn();
  } catch (err) {
    if (isContextGone(err)) {
      die("扩展已更新，刷新页面生效");
    } else {
      // 不是失效导致的错：既不吞也不刷屏，记一条就够。
      console.warn("dlm: chrome 调用失败", err);
    }
    return undefined;
  }
}

/**
 * `chrome.runtime.sendMessage` 的安全版。
 *
 * 回调里 `chrome.runtime.lastError` 也要接住 —— 那是 Chrome 报"没接收方"的
 * 方式（它**不会**抛异常，只设 lastError）。漏了它就是一个未捕获错误。
 */
function sendMessage(payload, callback) {
  if (!contextOk()) {
    die("扩展已更新，刷新页面生效");
    return;
  }
  guarded(() =>
    chrome.runtime.sendMessage(payload, (reply) => {
      // 读一下 lastError 把它"消费"掉：不读的话 Chrome 会往控制台丢警告，
      // 而且下一次读到的还是同一个错误。
      let lastError = null;
      try {
        lastError = chrome.runtime.lastError;
      } catch (_) {
        /* 上下文已经没了，下面统一处理 */
      }
      if (lastError && isContextGone(lastError)) {
        die("扩展已更新，刷新页面生效");
        return;
      }
      if (callback) callback(reply, lastError);
    })
  );
}

/** `chrome.storage.local.get` 的安全版。 */
function storageGet(keys, callback) {
  guarded(() =>
    chrome.storage.local.get(keys, (values) => {
      let lastError = null;
      try {
        lastError = chrome.runtime.lastError;
      } catch (_) {
        /* 同上 */
      }
      if (lastError && isContextGone(lastError)) {
        die("扩展已更新，刷新页面生效");
        return;
      }
      if (callback) callback(values);
    })
  );
}

/** `chrome.storage.local.set` 的安全版。 */
function storageSet(values) {
  guarded(() => chrome.storage.local.set(values));
}

/** `chrome.storage.local.remove` 的安全版。 */
function storageRemove(key) {
  guarded(() => chrome.storage.local.remove(key));
}

/** 取扩展版本；上下文失效时给一个占位，绝不抛。 */
function extVersion() {
  try {
    if (!chrome || !chrome.runtime || !chrome.runtime.id) return "";
    return chrome.runtime.getManifest().version;
  } catch (_) {
    return "";
  }
}

/**
 * 用 `setInterval` 注册一个**受守卫**的周期任务。
 *
 * 与裸 `setInterval` 的区别：每次触发前先查 [`contextOk`]，
 * 失效就自杀并停止。这就是当初那个刷屏错误的根治办法。
 */
function guardedInterval(fn, ms) {
  const id = setInterval(() => {
    if (!contextOk()) {
      die("扩展已更新，刷新页面生效");
      return;
    }
    guarded(() => fn());
  }, ms);
  onDeath(() => clearInterval(id));
  return id;
}

document.documentElement.setAttribute("data-dlm-version", extVersion() || "unknown");

const FILE_LINK_RE = /\.(zip|rar|7z|tar|gz|bz2|xz|iso|cab|pdf|docx?|xlsx?|pptx?|txt|md|epub|mobi|csv|exe|msi|apk|dmg|pkg|deb|rpm|mp4|mkv|avi|mov|webm|m4[av]|mp3|flac|wav|aac|ogg|opus|wma|jpg|jpeg|png|gif|bmp|webp|svg|tiff?|heic|ts|bin)(?:$|[?#])/i;

const POS_KEY = "dlmBallPos";
const BALL_SIZE = 48;
const MARGIN = 8;
const DRAG_THRESHOLD = 4;
const IDLE_AFTER_MS = 5000;

const state = {
  items: [],
  active: new Map(),
  done: new Set(),
  finished: [],
  // 队列任务（进了桌面端那些）的进度：id → { status, progress, total_len, delivered }。
  // 这些数字只有桌面端知道，靠宿主代问 `GET /api/tasks`。
  queueProgress: new Map(),
  confirm: null,
  collapsed: true,
  hostReady: false,
  tab: "active",
};

let renderTimer = null;
let shadow = null;
let host = null;
let rootEl = null;
let drag = null;
let suppressClick = false;
let lastActivity = Date.now();

function el(tag, cls, text) {
  const node = document.createElement(tag);
  if (cls) node.className = cls;
  if (text != null) node.textContent = text;
  return node;
}

function fileName(url) {
  try {
    const seg = new URL(url).pathname.split("/").pop() || "";
    return seg || "download.bin";
  } catch {
    return "download.bin";
  }
}

function hostOf(url) {
  try {
    return new URL(url).host;
  } catch {
    return "";
  }
}

function fmtBytes(bytes) {
  if (!bytes || bytes < 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let i = 0;
  while (value >= 1024 && i < units.length - 1) {
    value /= 1024;
    i += 1;
  }
  return (i === 0 ? Math.round(value) : value.toFixed(1)) + " " + units[i];
}

// 直连（独立进程）原因的文案。
//
// 2026-11-27：宿主发现下载不能进队列时会回一个 `reason`。那些下载**不会出现在
// 桌面端窗口里**，所以必须在这里说出来 —— 否则用户看到的是"扩展有进度、软件里没有"。
// 键必须与 src/host.rs 的 DIRECT_* 常量逐字一致（静态检查会核对两侧）。
const DIRECT_REASON_TEXT = {
  "hls": "独立进程下载（流媒体），桌面端不显示",
  "cookie-direct": "带登录凭证，已交给独立进程",
  "queue-unavailable": "桌面端未运行，已交给独立进程",
};

/** 直连条目要显示的那句解释；进了队列或没有原因时返回 null。 */
function directReasonText(entry) {
  if (!entry || entry.mode !== "direct") return null;
  return DIRECT_REASON_TEXT[entry.reason] || "独立进程下载，桌面端不显示";
}

function fmtEta(seconds) {
  if (!seconds || seconds <= 0) return "";
  const m = Math.floor(seconds / 60);
  const s = Math.round(seconds % 60);
  return m > 0 ? m + " 分 " + String(s).padStart(2, "0") + " 秒" : s + " 秒";
}

function aggregate() {
  let done = 0;
  let total = 0;
  let percent = 0;
  let count = 0;
  for (const item of state.active.values()) {
    count += 1;
    done += item.done || 0;
    total += item.total || 0;
    percent += item.percent || 0;
  }
  if (total > 0) return { percent: Math.round((done / total) * 100), count };
  return { percent: count ? Math.round(percent / count) : 0, count };
}

const STYLE = `
  :host {
    all: initial;
    display: block;
    position: fixed; right: 12px; bottom: 12px; left: auto; top: auto;
    z-index: 2147483647;
    color-scheme: light dark;
    font-family: "Segoe UI Variable", "Segoe UI", system-ui, "Microsoft YaHei", sans-serif;
    font-size: 13px; line-height: 1.4; color: #2a2720;
    /* 暖纸 + 陶土橙：与原生窗口同一套语言（src/gui/app/theme.rs） */
    --card: light-dark(#fffdf8, #221f1b);
    --ink: light-dark(#2a2720, #ede8dc);
    --muted: light-dark(#6c6860, #a09a8e);
    --line: light-dark(#e4dfd2, #332e28);
    --page: light-dark(#f1ede4, #17150f);
    --track: light-dark(#e7e2d5, #2e2a24);
    --accent: light-dark(#c06340, #d97757);
    --accent-2: light-dark(#d0855f, #e08a66);
    --accent-soft: light-dark(#f2e1d7, #3a2a22);
    --accent-ink: light-dark(#fff9f4, #1a1210);
    --danger: light-dark(#a2443a, #e07a6e);
    --shadow: light-dark(0 14px 36px rgba(42,39,32,.18), 0 14px 36px rgba(0,0,0,.5));
  }
  * { box-sizing: border-box; }
  button { font: inherit; }
  .root { position: relative; width: ${BALL_SIZE}px; height: ${BALL_SIZE}px; }
  .ball {
    position: relative; width: ${BALL_SIZE}px; height: ${BALL_SIZE}px; padding: 0;
    border: 0; border-radius: 50%; cursor: grab; touch-action: none;
    display: grid; place-items: center;
    background: linear-gradient(145deg, var(--accent), #a34f31);
    color: #fff9f4; box-shadow: 0 8px 24px rgba(42,39,32,.30);
    transition: opacity .28s ease, transform .15s ease, box-shadow .2s ease;
  }
  .ball:hover { transform: translateY(-1px); box-shadow: 0 10px 30px rgba(42,39,32,.36); }
  .ball:focus-visible { outline: 2px solid var(--accent-2); outline-offset: 3px; }
  .root.dragging .ball { cursor: grabbing; transform: scale(1.04); }
  .root.idle .ball { opacity: .55; }
  .root.idle:hover .ball, .root.dragging .ball { opacity: 1; }
  .ring { position: absolute; inset: -5px; width: 58px; height: 58px; transform: rotate(-90deg); pointer-events: none; }
  .ring circle { fill: none; stroke: var(--accent-2); stroke-width: 3; stroke-linecap: round; }
  .badge {
    position: absolute; top: -4px; right: -4px; min-width: 18px; height: 18px; padding: 0 4px;
    border: 2px solid var(--card); border-radius: 999px; background: var(--danger); color: #fff;
    font: 600 10px/14px ui-monospace, Consolas, monospace; text-align: center;
  }
  .sr { position: absolute; width: 1px; height: 1px; overflow: hidden; clip: rect(0 0 0 0); white-space: nowrap; }
  .panel {
    position: absolute; left: 0; bottom: 58px; width: min(340px, calc(100vw - 24px));
    max-height: min(70vh, 560px); display: flex; flex-direction: column; overflow: hidden;
    background: var(--card); border: 1px solid var(--line); border-radius: 14px; box-shadow: var(--shadow);
  }
  .panel.side-left { left: auto; right: 0; }
  .panel.dir-down { bottom: auto; top: 58px; }
  .panel[hidden] { display: none; }
  .ph { display: flex; align-items: center; gap: 8px; padding: 10px 12px; border-bottom: 1px solid var(--line); background: var(--page); }
  .mark {
    width: 26px; height: 26px; flex: 0 0 auto; border-radius: 8px; display: grid; place-items: center;
    background: var(--accent); color: var(--accent-ink); font: 500 14px/1 ui-monospace, Consolas, monospace;
  }
  .ph b { font-size: 13px; font-weight: 600; color: var(--ink); }
  .ph .sub { min-width: 0; margin-right: auto; font-size: 11px; color: var(--muted); overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }
  .ph .icon {
    min-width: 30px; height: 30px; border: 0; border-radius: 7px; background: transparent;
    color: var(--muted); cursor: pointer; font-size: 12px; padding: 0 6px;
  }
  .ph .icon:hover { background: var(--card); color: var(--ink); }
  .ph .icon:last-child { margin-left: 0; }
  .tabs { display: flex; align-items: center; gap: 2px; padding: 6px 8px; border-bottom: 1px solid var(--line); }
  .tab {
    display: flex; align-items: center; gap: 5px; border: 0; border-radius: 7px; padding: 6px 8px;
    background: transparent; color: var(--muted); font-size: 11px; cursor: pointer;
  }
  .tab:hover { background: var(--page); color: var(--ink); }
  .tab.active { background: var(--accent-soft); color: var(--accent); font-weight: 600; }
  .tab .n {
    min-width: 15px; height: 15px; padding: 0 3px; border-radius: 999px; background: var(--page);
    color: var(--muted); font: 500 9px/15px ui-monospace, Consolas, monospace; text-align: center;
  }
  .tab.active .n { background: var(--card); color: var(--accent); }
  .body { padding: 10px 12px 12px; overflow: auto; max-height: min(56vh, 420px); }
  .pane[hidden] { display: none; }
  .ask { border: 1px solid var(--accent); background: var(--accent-soft); border-radius: 10px; padding: 11px; margin-bottom: 10px; }
  .ask-title { font-size: 13px; font-weight: 500; margin-bottom: 6px; color: var(--ink); }
  .ask-name { font-size: 12px; color: var(--ink); overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }
  .ask-src { font: 10px/1.4 ui-monospace, Consolas, monospace; color: var(--muted); margin-top: 4px; }
  .ask-actions { display: flex; justify-content: flex-end; gap: 6px; margin-top: 9px; }
      /* 批量确认的清单：限定高度可滚动，别把悬浮球撑成一整屏。 */
      .ask-list { max-height: 150px; overflow: auto; margin: 6px 0 2px; }
      .ask-list div { font-size: 11px; line-height: 1.5; color: var(--ink-2, #555); overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }
      .ask-list .more { color: var(--muted); }
  .active { border: 1px solid var(--line); border-radius: 9px; padding: 10px; background: var(--page); margin-bottom: 8px; }
  .active:last-child { margin-bottom: 0; }
  .rowhead { display: flex; align-items: baseline; gap: 8px; }
  .name { flex: 1; min-width: 0; font-size: 12px; font-weight: 500; color: var(--ink); overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }
  .pct { flex: 0 0 auto; font: 600 11px/1 ui-monospace, Consolas, monospace; color: var(--accent); }
  .bar { width: 100%; height: 6px; border-radius: 999px; background: var(--track); overflow: hidden; margin: 8px 0 6px; }
  .bar i { display: block; height: 100%; border-radius: 999px; background: linear-gradient(90deg, var(--accent), var(--accent-2)); }
  .meta { display: flex; flex-wrap: wrap; gap: 8px; font: 10px/1.3 ui-monospace, Consolas, monospace; color: var(--muted); }
  .actions { display: flex; justify-content: flex-end; margin-top: 7px; }
  .ghost, .primary, .dl, .copy {
    border-radius: 7px; font: 500 11px/1 inherit; cursor: pointer; min-height: 30px; padding: 0 10px;
  }
  .ghost { border: 1px solid var(--line); background: var(--card); color: var(--muted); }
  .ghost:hover { color: var(--ink); }
  .primary { border: 0; background: var(--accent); color: var(--accent-ink); padding: 0 14px; }
  .done { display: flex; align-items: center; gap: 7px; padding: 8px 2px; border-bottom: 1px solid var(--line); }
  .done:last-child { border-bottom: 0; }
  .done .name { flex: 1; font-weight: 400; }
  .done .meta { font-size: 10px; }
  /* 队列任务的整体进度条：与桌面端列表同样的"一条实心条"语义 */
  .done .qbar { flex: 0 0 64px; height: 4px; border-radius: 99px; background: var(--line); overflow: hidden; }
  .done .qfill { display: block; height: 100%; border-radius: 99px; background: var(--accent); }
  /* E16：继续按钮。比 .ghost 小一号 —— 它挂在列表行里，不能把行撑高。 */
  .done button.ghost {
    min-height: 22px; padding: 0 8px; font-size: 10px; flex: 0 0 auto;
  }
  .check { color: var(--accent); font-weight: 500; }
  .cross { color: var(--danger); font-weight: 500; }
  .link { display: flex; align-items: center; gap: 8px; padding: 8px 2px; border-bottom: 1px solid var(--line); }
  .link:last-child { border-bottom: 0; }
  .chip {
    flex: 0 0 auto; border: 1px solid var(--line); border-radius: 4px; padding: 1px 4px;
    font: 9px/1.4 ui-monospace, Consolas, monospace; color: var(--muted);
  }
  .chip.hls { color: var(--accent); border-color: var(--accent-soft); background: var(--accent-soft); }
  .linkinfo { flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 1px; }
  .url { overflow: hidden; white-space: nowrap; text-overflow: ellipsis; font: 11px/1.35 ui-monospace, Consolas, monospace; color: var(--ink); }
  .host { overflow: hidden; white-space: nowrap; text-overflow: ellipsis; font: 9px/1.3 ui-monospace, Consolas, monospace; color: var(--muted); }
      /* 文件大小：与 host 同一行节奏，等宽数字，右对齐更好扫 */
      .size { font: 9px/1.3 ui-monospace, Consolas, monospace; color: var(--muted); font-variant-numeric: tabular-nums; }
  .dl { flex: 0 0 auto; border: 0; background: var(--accent-soft); color: var(--accent); padding: 0 9px; }
  .dl:hover { background: var(--accent); color: var(--accent-ink); }
  /* 复制是兜底动作：比「下载」弱一档，不抢主按钮 */
  .copy { border: 0; background: transparent; color: var(--muted); padding: 0 7px; }
  .copy:hover { background: var(--page); color: var(--ink); }
  .copy:disabled { opacity: 0.6; cursor: default; }
  .empty, .note { font-size: 11px; color: var(--muted); padding: 8px 2px; }
  .note { color: var(--danger); }
  .pf { display: flex; align-items: center; justify-content: space-between; padding: 7px 12px; border-top: 1px solid var(--line); background: var(--page); }
  .linkbtn { border: 0; background: transparent; color: var(--muted); font-size: 10px; cursor: pointer; padding: 4px 0; }
  .linkbtn:hover { color: var(--accent); }
  .ver { font: 9px/1 ui-monospace, Consolas, monospace; color: var(--muted); }
  @media (max-width: 520px) {
    .panel, .panel.side-left, .panel.dir-down {
      position: fixed; left: 12px; right: 12px; top: auto; bottom: 12px; width: auto; max-height: 70vh;
    }
  }
`;

function ensureWidget() {
  if (host) return;
  host = document.createElement("div");
  host.id = "dlm-native-box";
  shadow = host.attachShadow({ mode: "open" });
  const style = document.createElement("style");
  style.textContent = STYLE;
  const root = el("div", "root");
  root.id = "dlm-root";
  root.innerHTML = `
    <button id="dlm-toggle" class="ball" type="button" aria-label="打开 dlm 下载面板" aria-expanded="false" title="dlm">
      <svg viewBox="0 0 24 24" width="22" height="22" aria-hidden="true">
        <path d="M12 4v12m-6-6 6 6 6-6" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"/>
      </svg>
      <svg id="dlm-ring" class="ring" viewBox="0 0 58 58" hidden><circle cx="29" cy="29" r="26"/></svg>
      <span id="dlm-badge" class="badge" hidden>0</span>
      <span id="dlm-pill-meta" class="sr"></span>
    </button>
    <div id="dlm-panel" class="panel" hidden>
      <div class="ph">
        <span class="mark">↓</span><b>dlm</b><span id="dlm-sub" class="sub"></span>
        <button id="dlm-submit" class="icon" type="button" title="把当前页交给 dlm">本页</button>
        <button id="dlm-fold" class="icon" type="button" aria-label="收起面板">×</button>
      </div>
      <div class="tabs" role="tablist" aria-label="下载视图">
        <button class="tab" data-tab="active" role="tab">进行中 <span id="dlm-active-count" class="n">0</span></button>
        <button class="tab" data-tab="links" role="tab">可下载 <span id="dlm-links-count" class="n">0</span></button>
        <button class="tab" data-tab="recent" role="tab">最近 <span id="dlm-recent-count" class="n">0</span></button>
      </div>
      <div class="body">
        <div id="dlm-confirm" class="ask" hidden>
          <div id="dlm-confirm-title" class="ask-title">用 dlm 下载这个文件？</div>
          <div id="dlm-confirm-name" class="ask-name"></div>
          <div id="dlm-confirm-src" class="ask-src"></div>
          <div id="dlm-confirm-list" class="ask-list" hidden></div>
          <div class="ask-actions">
            <button id="dlm-confirm-copy" class="ghost" type="button" hidden>复制链接</button>
            <button id="dlm-confirm-no" class="ghost" type="button">取消</button>
            <button id="dlm-confirm-yes" class="primary" type="button">下载</button>
          </div>
        </div>
        <div id="dlm-pane-active" class="pane">
          <div id="dlm-active"></div>
          <div id="dlm-active-empty" class="empty" hidden>没有进行中的下载。</div>
        </div>
        <div id="dlm-pane-links" class="pane" hidden>
          <div id="dlm-list"></div>
          <div id="dlm-links-empty" class="empty" hidden>没有检测到可下载的链接。</div>
        </div>
        <div id="dlm-pane-recent" class="pane" hidden>
          <div id="dlm-finished"></div>
          <div id="dlm-recent-empty" class="empty" hidden>还没有最近记录。</div>
        </div>
        <div id="dlm-host-note" class="note" hidden>宿主未连接，点击不会接管。</div>
      </div>
      <div class="pf">
        <button id="dlm-reset" class="linkbtn" type="button">重置位置</button>
        <span id="dlm-ver" class="ver"></span>
      </div>
    </div>`;
  shadow.append(style, root);
  document.documentElement.appendChild(host);
  rootEl = root;
  shadow.getElementById("dlm-ver").textContent = "v" + (extVersion() || "?");

  const ball = shadow.getElementById("dlm-toggle");
  // 点击不挂在这里：统一走 window 捕获路由（onWindowClick）。挂在元素上时，
  // 站点只要在 document 捕获阶段 stopPropagation()，事件就到不了 shadow DOM，
  // 球就点不开了（实测复现）。
  ball.addEventListener("pointerdown", onPointerDown);
  ball.addEventListener("pointermove", onPointerMove);
  ball.addEventListener("pointerup", onPointerUp);
  ball.addEventListener("pointercancel", onPointerUp);
  ball.addEventListener("pointerenter", markActivity);

  // 面板里的按钮和标签页也不挂监听：同样走 onWindowClick 统一路由。

  storageGet([POS_KEY], (values) => {
    const pos = values && values[POS_KEY];
    if (pos && Number.isFinite(pos.x) && Number.isFinite(pos.y)) {
      moveTo(pos.x, pos.y);
    }
  });
}

function scheduleRender() {
  if (renderTimer) return;
  renderTimer = setTimeout(() => {
    renderTimer = null;
    render();
  }, 150);
}

function markActivity() {
  lastActivity = Date.now();
  if (rootEl) rootEl.classList.remove("idle");
}

function updateIdle() {
  if (!rootEl) return;
  const idle =
    state.collapsed &&
    state.active.size === 0 &&
    !state.confirm &&
    Date.now() - lastActivity > IDLE_AFTER_MS;
  rootEl.classList.toggle("idle", idle);
}

function moveTo(x, y) {
  if (!host) return;
  const maxX = Math.max(MARGIN, window.innerWidth - BALL_SIZE - MARGIN);
  const maxY = Math.max(MARGIN, window.innerHeight - BALL_SIZE - MARGIN);
  const left = Math.min(Math.max(MARGIN, x), maxX);
  const top = Math.min(Math.max(MARGIN, y), maxY);
  host.style.left = Math.round(left) + "px";
  host.style.top = Math.round(top) + "px";
  host.style.right = "auto";
  host.style.bottom = "auto";
  if (!state.collapsed) placePanel();
}

function savePosition() {
  const rect = host.getBoundingClientRect();
  storageSet({ [POS_KEY]: { x: Math.round(rect.left), y: Math.round(rect.top) } });
}

function resetPosition() {
  storageRemove(POS_KEY);
  host.style.left = "auto";
  host.style.top = "auto";
  host.style.right = "12px";
  host.style.bottom = "12px";
  markActivity();
  if (!state.collapsed) placePanel();
}

function onPointerDown(ev) {
  if (ev.button !== 0) return;
  // 新的一次按下：清掉上一次拖拽留下的点击抑制。
  suppressClick = false;
  const rect = host.getBoundingClientRect();
  drag = {
    id: ev.pointerId,
    startX: ev.clientX,
    startY: ev.clientY,
    originX: rect.left,
    originY: rect.top,
    moved: false,
  };
  shadow.getElementById("dlm-toggle").setPointerCapture(ev.pointerId);
  markActivity();
  ev.preventDefault();
}

function onPointerMove(ev) {
  if (!drag || ev.pointerId !== drag.id) return;
  const dx = ev.clientX - drag.startX;
  const dy = ev.clientY - drag.startY;
  if (!drag.moved && Math.hypot(dx, dy) < DRAG_THRESHOLD) return;
  drag.moved = true;
  rootEl.classList.add("dragging");
  moveTo(drag.originX + dx, drag.originY + dy);
}

function onPointerUp(ev) {
  if (!drag || ev.pointerId !== drag.id) return;
  const moved = drag.moved;
  drag = null;
  rootEl.classList.remove("dragging");
  if (moved) {
    savePosition();
    // 只置位，由随后的 click 消费。原来这里 setTimeout(0) 清零，
    // 和 click 到达的时序是竞态 —— 常常在 click 之前就清了，拖完反而开面板。
    suppressClick = true;
  }
}

function placePanel() {
  if (!host || state.collapsed) return;
  const panel = shadow.getElementById("dlm-panel");
  const rect = host.getBoundingClientRect();
  if (window.innerWidth <= 520) {
    panel.style.maxHeight = "";
    return;
  }
  const spaceRight = window.innerWidth - rect.left - 12;
  const spaceLeft = rect.left + BALL_SIZE + 12;
  panel.classList.toggle("side-left", spaceLeft > spaceRight);
  const spaceBelow = window.innerHeight - rect.top - 70;
  const spaceAbove = rect.top - 70;
  const down = spaceBelow >= spaceAbove;
  panel.classList.toggle("dir-down", down);
  panel.style.maxHeight = Math.max(200, Math.min(560, down ? spaceBelow : spaceAbove)) + "px";
}

function setTab(tab) {
  if (!["active", "links", "recent"].includes(tab)) return;
  state.tab = tab;
  markActivity();
  render();
}

function openPanel() {
  state.collapsed = false;
  if (state.confirm || state.active.size > 0) state.tab = "active";
  else if (state.items.length > 0) state.tab = "links";
  else state.tab = "recent";
  markActivity();
  render();
}

function closePanel() {
  state.collapsed = true;
  render();
}

function togglePanel() {
  markActivity();
  if (state.collapsed) openPanel();
  else closePanel();
}

function sendDownload(url, kind, fromPage) {
  // DASH 只识别不下载：点它只解释，不发任务，也不偷偷改成普通下载。
  if (kind === "dash") {
    state.finished.unshift({ name: fileName(url), ok: false, code: null, message: "DASH 需音视频合并，dlm 暂不支持" });
    render();
    return;
  }
  sendMessage(
    { op: "page-download", url, referer: location.href, hls: kind === "hls" },
    (reply, lastError) => {
      if (!alive) return;
      if (lastError || !reply || reply.ok === false) {
        if (fromPage) {
          window.location.assign(url);
        } else {
          state.finished.unshift({
            name: fileName(url),
            ok: false,
            code: null,
            message: "投递失败",
            url,
          });
          state.finished = state.finished.slice(0, 3);
          render();
        }
      }
    }
  );
}

function cancelJob(job) {
  const entry = state.active.get(job);
  if (entry) {
    entry.stopping = true;
    render();
  }
  sendMessage({ op: "cancel", job }, (reply, lastError) => {
    if (!alive) return;
    if (lastError || !reply || !reply.ok) {
      const current = state.active.get(job);
      if (current) {
        current.stopping = false;
        current.error = (reply && reply.message) || "停止失败";
      }
      render();
    }
  });
}

// E16：点「继续」。
//
// 两条路：
//   - 队列任务：发 {op:"resume", queue:id}，宿主转 POST /api/resume。
//   - 直连任务：发 {op:"resume", url}，宿主重投同一个 URL；
//     dlm 看到同名目标旁的 .dlm.json 就判 Resume，接着下。
//
// 两条都**不假设成功**：回执 ok=false 时把错误显示在这一行上，
// 而不是假装已经继续了。
function resumeJob(item, index) {
  item.resuming = true;
  render();
  const payload = item.queue
    ? { op: "resume", queue: item.queue }
    : { op: "resume", url: item.url, name: item.name, referer: item.referer };
  sendMessage(payload, (reply, lastError) => {
    if (!alive) return;
    item.resuming = false;
    if (lastError) {
      item.message = "继续失败：扩展未响应";
      render();
      return;
    }
    if (!reply || reply.ok === false) {
      item.message = (reply && reply.message) || "继续失败";
      render();
      return;
    }
    // 成功：把这一条从「最近」拿掉 —— 它已经回到进行中（队列）或被重新投递（直连）。
    // 留在「最近」里会让人以为还有两条。
    state.finished = state.finished.filter((_, i) => i !== index);
    if (reply.mode === "redeliver" || reply.job) {
      // 直连重投：宿主会给一个新的 job，交给既有的 job-accepted 处理流程。
      state.tab = "active";
    }
    render();
  });
}

function renderActive() {
  const box = shadow.getElementById("dlm-active");
  box.replaceChildren();
  let index = 0;
  for (const [job, entry] of state.active) {
    const row = el("div", "active");
    const head = el("div", "rowhead");
    head.appendChild(el("span", "name", entry.name || "下载任务"));
    head.appendChild(el("span", "pct", Math.round(entry.percent || 0) + "%"));
    row.appendChild(head);
    const bar = el("div", "bar");
    const fill = el("i");
    fill.style.width = Math.max(0, Math.min(100, entry.percent || 0)) + "%";
    bar.appendChild(fill);
    bar.setAttribute("role", "progressbar");
    bar.setAttribute("aria-valuemin", "0");
    bar.setAttribute("aria-valuemax", "100");
    bar.setAttribute("aria-valuenow", String(Math.round(entry.percent || 0)));
    row.appendChild(bar);
    const meta = el("div", "meta");
    if (entry.total > 0) meta.appendChild(el("span", null, fmtBytes(entry.done) + " / " + fmtBytes(entry.total)));
    else meta.appendChild(el("span", null, "连接中…"));
    if (entry.speed > 0) meta.appendChild(el("span", null, fmtBytes(entry.speed) + "/s"));
    if (entry.eta > 0) meta.appendChild(el("span", null, "剩余 " + fmtEta(entry.eta)));
    if (entry.error) meta.appendChild(el("span", null, entry.error));
    const why = directReasonText(entry);
    if (why) {
      const note = el("span", null, why);
      if (entry.detail) note.title = entry.detail;
      meta.appendChild(note);
    }
    row.appendChild(meta);
    const actions = el("div", "actions");
    const stop = el("button", "ghost", entry.stopping ? "停止中…" : "停止");
    stop.type = "button";
    stop.disabled = !!entry.stopping;
    stop.dataset.job = job;
    actions.appendChild(stop);
    row.appendChild(actions);
    box.appendChild(row);
    index += 1;
  }
  shadow.getElementById("dlm-active-count").textContent = String(index);
  shadow.getElementById("dlm-active-empty").hidden = index > 0;
}

/// 问一次队列进度。**只在面板打开且确实有队列任务时问** ——
/// 面板关着还每 2 秒发一次请求是纯浪费。
function refreshQueueProgress() {
  const queued = state.finished.filter((it) => it.queue).map((it) => it.queue);
  if (state.collapsed || queued.length === 0) return;
  sendMessage({ op: "task-progress" }, (reply) => {
    if (!reply || !reply.ok || !Array.isArray(reply.tasks)) return;
    let changed = false;
    for (const task of reply.tasks) {
      if (!task || task.id == null) continue;
      const before = state.queueProgress.get(task.id);
      const after = {
        status: task.status || "",
        progress: typeof task.progress === "number" ? task.progress : null,
        total_len: typeof task.total_len === "number" ? task.total_len : null,
        delivered: typeof task.delivered === "number" ? task.delivered : null,
      };
      if (
        !before ||
        before.status !== after.status ||
        before.progress !== after.progress ||
        before.delivered !== after.delivered
      ) {
        state.queueProgress.set(task.id, after);
        changed = true;
      }
    }
    if (changed) render();
  });
}

function renderFinished() {
  const box = shadow.getElementById("dlm-finished");
  box.replaceChildren();
  for (const item of state.finished) {
    const row = el("div", "done");
    row.appendChild(el("span", item.ok ? "check" : "cross", item.ok ? "✓" : "✕"));
    row.appendChild(el("span", "name", item.name || "下载任务"));
    let text;
    if (item.queue) {
      const live = state.queueProgress.get(item.queue);
      if (live && live.progress != null) {
        const size = live.total_len
          ? " · " + fmtBytes(live.delivered || 0) + " / " + fmtBytes(live.total_len)
          : "";
        text = "已加入队列 " + Math.round(live.progress) + "%" + size;
      } else {
        text = "已加入队列 " + item.queue;
      }
    }
    else if (item.canceled) text = "已停止（断点保留）";
    else if (item.ok) text = "完成";
    else if (item.message) text = item.message;
    else text = "失败（退出码 " + (item.code ?? "?") + "）";
    row.appendChild(el("span", "meta", text));

    // 队列任务：在行里画一条**整体进度条**（用户要的"插件也能看到进度"）。
    if (item.queue) {
      const live = state.queueProgress.get(item.queue);
      if (live && live.progress != null) {
        const bar = el("span", "qbar");
        const fill = el("span", "qfill");
        fill.style.width = Math.max(0, Math.min(100, live.progress)) + "%";
        bar.appendChild(fill);
        row.appendChild(bar);
      }
    }
    // 队列任务已经在跑，「继续」对它没有意义 —— 有意义的是把桌面端叫出来看进度。
    if (item.queue) {
      const open = el("button", "ghost", "打开");
      open.type = "button";
      open.dataset.openGui = "1";
      row.appendChild(open);
    }
    // E16：暂停/停止/失败之后要能接着下。
    //
    // 之前这一行只有一个 <span>，一个按钮都没有 —— 用户停了就再也点不到"继续"，
    // 只能自己回去重找链接。断点其实一直在（`.dlm.json` 就躺在目标文件旁边），
    // 缺的只是这个入口。
    //
    // 两种续法在数据上不同，所以按钮带不同的 data 属性：
    //   data-queue → 队列任务，走宿主 POST /api/resume
    //   data-resume-url → 直连任务，重投同一个 URL 让 dlm 自己判 Resume
    if (canResume(item)) {
      const resume = el("button", "ghost", item.resuming ? "继续中…" : "继续");
      resume.type = "button";
      resume.disabled = !!item.resuming;
      if (item.queue) resume.dataset.queue = item.queue;
      else resume.dataset.resumeUrl = item.url;
      if (item.kind) resume.dataset.resumeKind = item.kind;
      row.appendChild(resume);
    }
    // 兜底：投递失败的那一行给"复制链接"。
    // 这一格是为「点了下载没反应」准备的退路 —— 至少能把地址拿走，别把人堵死。
    if (!item.ok && item.url) {
      const copy = el("button", "copy", "复制链接");
      copy.type = "button";
      copy.dataset.copyUrl = item.url;
      row.appendChild(copy);
    }
    box.appendChild(row);
  }
  shadow.getElementById("dlm-recent-count").textContent = String(state.finished.length);
  shadow.getElementById("dlm-recent-empty").hidden = state.finished.length > 0;
}

/// 这一条能不能续。
///
/// - 队列任务：只要不是"下载完成"就可能有进度可续（队列里的 paused/failed 都能 resume）。
/// - 直连任务：被停止或失败过、且我们记得它的 URL，就能重投。
/// - 完成的（ok）不给按钮：没什么可续的，点了只会重新下一份。
function canResume(item) {
  if (!item || item.ok) return false;
  // 队列任务归「打开」那一支管（见 renderFinished）；这里返回 false，
  // 否则同一行会同时出现「继续」和「打开」两个按钮。
  if (item.queue) return false;
  return !!item.url && (item.canceled || item.failed);
}

// ---- 复制链接（兜底）------------------------------------------------------
//
// 用户 2026-11-27：「顺便给网页插件做个兜底，不仅可以下载还可以选择复制下载链接」。
// 为什么要有：桌面端没开、宿主连不上、或者站点要求登录时，把链接交出去是
// 唯一还能做点什么的动作 —— 用户可以丢给别的工具、或者自己贴进浏览器的地址栏。
//
// 两级实现：`navigator.clipboard` 在非安全上下文（http 页面）里是 undefined，
// 所以留一条 `execCommand("copy")` 的老路。
function copyText(text) {
  return new Promise((resolve) => {
    const fallback = () => {
      try {
        const area = document.createElement("textarea");
        area.value = text;
        area.setAttribute("readonly", "");
        area.style.position = "fixed";
        area.style.left = "-9999px";
        document.body.appendChild(area);
        area.select();
        const ok = document.execCommand("copy");
        area.remove();
        resolve(!!ok);
      } catch (err) {
        resolve(false);
      }
    };
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(text).then(() => resolve(true), fallback);
      return;
    }
    fallback();
  });
}

/// 点完给个"已复制"的就地反馈：不弹 toast，也不占版面。
function flashCopied(btn) {
  if (!btn) return;
  const label = btn.textContent;
  btn.textContent = "已复制";
  btn.disabled = true;
  setTimeout(() => {
    btn.textContent = label;
    btn.disabled = false;
  }, 1200);
}

// ---- 文件大小（用户：悬浮菜单增加显示文件大小）------------------------------
//
// 只能问后台：内容脚本发 HEAD 会被 CORS 挡（站点不给 Access-Control-Allow-Origin），
// 而扩展进程有 `<all_urls>` 权限，不受这条限制。
//
// 三个约束：
// · 一次最多探 **8 个**（看不见的不探），失败的记 `null` 显示「—」且**不重试**；
// · 已经探过的记在 `sizeCache` 里，滚动/重绘不再重复请求；
// · 探测期间先占位（`sizeProbing`），避免同一帧里重复入队。
const sizeCache = new Map();
const sizeProbing = new Set();

function requestSizes(urls) {
  const want = urls
    .filter((u) => !sizeCache.has(u) && !sizeProbing.has(u))
    .slice(0, 8);
  if (!want.length) return;
  for (const u of want) sizeProbing.add(u);
  sendMessage({ op: "probe-size", urls: want }, (reply) => {
    for (const u of want) sizeProbing.delete(u);
    if (!reply || !reply.ok || !reply.sizes) return;
    for (const u of want) {
      const got = reply.sizes[u];
      sizeCache.set(u, typeof got === "number" && got > 0 ? got : null);
    }
    scheduleRender();
  });
}

/// 大小这一格：没探过就是空（别显示 0），探过但拿不到是「—」。
function sizeLabel(url) {
  if (!sizeCache.has(url)) return "";
  const value = sizeCache.get(url);
  return value ? fmtBytes(value) : "—";
}

function renderLinks() {
  const box = shadow.getElementById("dlm-list");
  box.replaceChildren();
  for (const item of state.items) {
    const row = el("div", "link");
    row.appendChild(el("span", "chip" + (item.kind === "hls" ? " hls" : ""), item.kind === "hls" ? "HLS" : item.kind === "dash" ? "DASH" : "文件"));
    const info = el("div", "linkinfo");
    const url = el("span", "url", fileName(item.url));
    url.title = item.url;
    info.appendChild(url);
    const hostLabel = hostOf(item.url);
    if (hostLabel) info.appendChild(el("span", "host", hostLabel));
    const sizeText = sizeLabel(item.url);
    if (sizeText) info.appendChild(el("span", "size", sizeText));
    row.appendChild(info);
    const btn = el("button", "dl", "下载");
    btn.type = "button";
    btn.dataset.dlUrl = item.url;
    btn.dataset.dlKind = item.kind;
    row.appendChild(btn);
    // 兜底：桌面端没开、宿主连不上、或站点要登录时，至少能把链接交出去。
    const copy = el("button", "copy", "复制");
    copy.type = "button";
    copy.title = "复制下载链接";
    copy.dataset.copyUrl = item.url;
    row.appendChild(copy);
    box.appendChild(row);
  }
  shadow.getElementById("dlm-links-count").textContent = String(state.items.length);
  shadow.getElementById("dlm-links-empty").hidden = state.items.length > 0;
  // 只探**看得见的前 8 条**（列表本身可能几十条）。
  requestSizes(state.items.slice(0, 8).map((it) => it.url));
}

function renderConfirm() {
  const box = shadow.getElementById("dlm-confirm");
  box.hidden = !state.confirm;
  if (!state.confirm) return;
  const pending = state.confirm;
  const list = shadow.getElementById("dlm-confirm-list");
  const title = shadow.getElementById("dlm-confirm-title");

  // 批量形态（右键「下载本页所有链接」）：把清单摆出来，别让用户盲点。
  const copyBtnBatch = shadow.getElementById("dlm-confirm-copy");
  copyBtnBatch.hidden = true;
  if (Array.isArray(pending.items)) {
    const total = pending.items.length;
    title.textContent = "用 dlm 下载这 " + total + " 个链接？";
    shadow.getElementById("dlm-confirm-name").textContent = pending.skipped
      ? "另有 " + pending.skipped + " 个非文件链接未选中"
      : "";
    shadow.getElementById("dlm-confirm-src").textContent = pending.domain || "";
    list.hidden = false;
    list.textContent = "";
    const shown = pending.items.slice(0, 10);
    for (const item of shown) {
      const row = document.createElement("div");
      row.textContent = fileName(item.url);
      row.title = item.url;
      list.appendChild(row);
    }
    if (total > shown.length) {
      const more = document.createElement("div");
      more.className = "more";
      more.textContent = "…还有 " + (total - shown.length) + " 条";
      list.appendChild(more);
    }
    return;
  }

  // 单个文件形态：保持原样。
  const copyBtn = shadow.getElementById("dlm-confirm-copy");
  copyBtn.hidden = false;
  copyBtn.dataset.copyUrl = pending.url;
  title.textContent = "用 dlm 下载这个文件？";
  list.hidden = true;
  list.textContent = "";
  shadow.getElementById("dlm-confirm-name").textContent = pending.name;
  shadow.getElementById("dlm-confirm-src").textContent =
    pending.domain + " · " + (pending.kind === "hls" ? "HLS" : "文件");
}

function renderTabs() {
  const counts = {
    active: state.active.size,
    links: state.items.length,
    recent: state.finished.length,
  };
  const panes = {
    active: shadow.getElementById("dlm-pane-active"),
    links: shadow.getElementById("dlm-pane-links"),
    recent: shadow.getElementById("dlm-pane-recent"),
  };
  for (const tab of shadow.querySelectorAll(".tab")) {
    const key = tab.dataset.tab;
    const on = key === state.tab;
    tab.classList.toggle("active", on);
    tab.setAttribute("aria-selected", on ? "true" : "false");
    tab.querySelector(".n").textContent = String(counts[key] || 0);
    if (panes[key]) panes[key].hidden = !on;
  }
}

function render() {
  ensureWidget();
  host.dataset.dlmReady = state.hostReady ? "1" : "0";
  const anyActive = state.active.size > 0;
  const any = state.items.length > 0 || anyActive || state.finished.length > 0 || !!state.confirm;

  // 这里有两件事必须和「有没有内容」解耦，否则页面上没检测到下载时悬浮球就是废的：
  //
  // 1) 不要藏 host。原来写作 `host.hidden = !any;`，实测若为 true 则命中
  //    UA 的 [hidden]{display:none}，即使 :host 写了 display:block 也盖不住
  //    （真机上量到 hostDisplay = "none"，球根本没渲染，ballRect 全是 0）。
  //    悬浮球应当常驻，闲置靠透明度下降表达，而不是消失。
  //
  // 2) 面板开合只由用户点击（state.collapsed）决定。这两行原本在
  //    `if (!any) return;` 之后，于是空页面上 render() 提前返回，panel.hidden
  //    永不更新 —— 表现为「点球没反应，只有点了页面里的下载链接才展开面板」
  //    （链接会写入 state.confirm，让 any 变 true 才走到那两行）。
  shadow.getElementById("dlm-panel").hidden = state.collapsed;
  shadow.getElementById("dlm-toggle").setAttribute("aria-expanded", state.collapsed ? "false" : "true");

  // 不在这里提前返回。以前 `if (!any) return;` 会让「没有内容」时整块渲染被跳过，
  // 面板于是既打不开、标签状态也不会更新。各分区渲染函数自己会处理空列表。

  const agg = aggregate();
  const ring = shadow.getElementById("dlm-ring");
  const badge = shadow.getElementById("dlm-badge");
  if (agg.count > 0) {
    const circumference = 2 * Math.PI * 26;
    ring.hidden = false;
    ring.style.strokeDasharray = `${((agg.percent / 100) * circumference).toFixed(1)} ${circumference.toFixed(1)}`;
    badge.hidden = false;
    badge.textContent = String(agg.count);
  } else {
    ring.hidden = true;
    badge.hidden = true;
  }
  shadow.getElementById("dlm-pill-meta").textContent = agg.count
    ? agg.count + " 个下载"
    : "可下载 " + state.items.length;

  const ball = shadow.getElementById("dlm-toggle");
  ball.title = agg.count ? "dlm：" + agg.count + " 个下载进行中" : "dlm：可下载 " + state.items.length;
  ball.setAttribute("aria-label", state.collapsed ? "打开 dlm 下载面板" : "收起 dlm 下载面板");

  let sub = "";
  if (agg.count > 0) sub = agg.count + " 个进行中";
  else if (state.items.length > 0) sub = "可下载 " + state.items.length;
  else if (state.finished.length > 0) sub = "最近 " + state.finished.length;
  shadow.getElementById("dlm-sub").textContent = sub;

  if (state.confirm) state.tab = "active";
  renderConfirm();
  renderActive();
  renderFinished();
  renderLinks();
  renderTabs();
  // 队列任务的进度只有桌面端知道；面板打开且有队列任务时才问（见函数注释）。
  refreshQueueProgress();

  shadow.getElementById("dlm-host-note").hidden = state.hostReady;
  updateIdle();
  if (!state.collapsed) placePanel();
}

// ---- 检测与点击接管 -------------------------------------------------------

function collectFileLinks() {
  const seen = new Set();
  const out = [];
  for (const a of document.querySelectorAll("a[href]")) {
    let url = null;
    try {
      url = new URL(a.getAttribute("href"), location.href);
    } catch {
      continue;
    }
    if (!/^https?:$/i.test(url.protocol)) continue;
    // 判据是 pathname + **search**：`/download?id=9&name=x.zip` 这种把文件名放在
    // 查询串里的链接，只看 pathname 会永远认不出来 —— 用户说的"检测退化"就是这类。
    if (!FILE_LINK_RE.test(url.pathname + url.search)) continue;
    if (seen.has(url.href)) continue;
    seen.add(url.href);
    out.push({ url: url.href, kind: "file" });
    if (out.length >= 30) break;
  }
  return out;
}

function mergeItems(a, b) {
  const seen = new Set();
  const out = [];
  for (const item of [...(a || []), ...(b || [])]) {
    if (!item || !item.url || seen.has(item.url)) continue;
    seen.add(item.url);
    const kind = item.kind === "hls" || item.kind === "dash" ? item.kind : "file";
    out.push({ url: item.url, kind });
    if (out.length >= 40) break;
  }
  return out;
}

function refreshMedia() {
  // **这一句就是用户截图里报错的那行。**
  //
  // 原来直接 `chrome.runtime.sendMessage(...)`；扩展重载后本脚本的上下文失效，
  // 而 `setInterval(refreshMedia, 1500)` 还在跑 ⇒ 每 1.5 秒抛一次
  // `Uncaught Error: Extension context invalidated`，刷满控制台。
  //
  // 现在：先查上下文，再走 `sendMessage` 守卫。失效的那一次会 `die()`，
  // 把定时器和悬浮球一起清掉 —— 报错只可能出现在退役的那一瞬间。
  if (!contextOk()) {
    die("扩展已更新，刷新页面生效");
    return;
  }
  const local = collectFileLinks();
  sendMessage({ op: "page-links", items: local });
  sendMessage({ op: "media-list" }, (reply, lastError) => {
    if (!alive) return;
    if (lastError || !reply) {
      // 拿不到后台的清单就退回"只显示页面里的链接"，不是空列表。
      state.items = local;
      render();
      return;
    }
    state.items = mergeItems(reply && reply.items, local);
    render();
  });
}

function downloadKind(a, url) {
  if (a.hasAttribute("download")) return "file";
  if (url.pathname.toLowerCase().endsWith(".m3u8")) return "hls";
  if (FILE_LINK_RE.test(url.pathname + url.search)) return "file";
  return null;
}

function confirmClick(a, url, kind) {
  state.confirm = {
    url: url.href,
    kind,
    name: fileName(url.href),
    domain: url.host,
  };
  state.collapsed = false;
  state.tab = "active";
  markActivity();
  render();
}

function nativeDownload(url, name) {
  const a = document.createElement("a");
  a.href = url;
  const base = (name || "").split("/").pop();
  if (base) a.download = base;
  a.dataset.dlmNative = "1";
  document.body.appendChild(a);
  a.click();
  a.remove();
}

function onPageHookMessage(ev) {
  if (ev.source !== window) return;
  const data = ev.data;
  if (!data || data.source !== "dlm-page" || data.type !== "anchor-download") return;
  if (!/^https?:\/\//i.test(data.url || "")) return;
  if (!state.hostReady) {
    nativeDownload(data.url, data.name);
    return;
  }
  let url = null;
  try {
    url = new URL(data.url);
  } catch {
    return;
  }
  const base = (data.name || "").split("/").pop();
  state.confirm = {
    url: url.href,
    kind: url.pathname.toLowerCase().endsWith(".m3u8") ? "hls" : "file",
    name: base || fileName(url.href),
    domain: url.host,
  };
  state.collapsed = false;
  state.tab = "active";
  markActivity();
  render();
}

function onDocumentClick(ev) {
  if (ev.defaultPrevented || ev.button !== 0) return;
  if (ev.ctrlKey || ev.metaKey || ev.shiftKey || ev.altKey) return;
  if (ev.composedPath().includes(host)) return;
  const target = ev.target instanceof Element ? ev.target : null;
  const a = target && target.closest("a[href]");
  if (!a) return;
  if ((a.target || "").toLowerCase() === "_blank") return;
  let url = null;
  try {
    url = new URL(a.getAttribute("href"), location.href);
  } catch {
    return;
  }
  if (!/^https?:$/i.test(url.protocol)) return;
  const kind = downloadKind(a, url);
  if (!kind) return;
  if (!state.hostReady) return;
  ev.preventDefault();
  ev.stopPropagation();
  confirmClick(a, url, kind);
}
// host 内所有点击的统一入口。
//
// ## 为什么在 window 捕获阶段
//
// 悬浮球和面板住在页面的 shadow DOM 里，事件从真实目标冒泡到 window。
// 站点只要在 document 捕获阶段 stopPropagation()，事件就到不了 shadow DOM ——
// 球点不开、面板按钮全哑。实测：干净页能开面板，站点拦 click 后打不开，
// 再拦 pointerdown 后同样打不开。
//
// window 是捕获路径上 document 的上一站，任何 document 级拦截都盖不住它。
//
// ## 为什么不给每个按钮挂监听
//
// 挂了也没用（被拦），而且两处都在时会重复触发。所以这里一处路由全部动作。
function onWindowClick(ev) {
  if (host && ev.composedPath().includes(host)) {
    if (runHostAction(ev)) {
      ev.preventDefault();
      ev.stopPropagation();
    }
    return;
  }
  onDocumentClick(ev);
}

// 按元素 id / data-* 路由 host 内的点击。返回 true 表示已处理。
function runHostAction(ev) {
  const raw = ev.composedPath()[0];
  if (!(raw instanceof Element)) return false;
  // 点到按钮里的 <span> 也要归到按钮上。
  const el = raw.closest("button,[data-tab],[data-job],[data-dl-url]") || raw;

  switch (el.id) {
    case "dlm-toggle":
      // 拖拽结束时抑制紧随其后的这次点击。
      if (suppressClick) {
        suppressClick = false;
        return true;
      }
      togglePanel();
      return true;
    case "dlm-fold":
      closePanel();
      return true;
    case "dlm-submit":
      sendDownload(location.href, "file", true);
      return true;
    case "dlm-reset":
      resetPosition();
      return true;
    case "dlm-confirm-no":
      state.confirm = null;
      markActivity();
      render();
      return true;
    case "dlm-confirm-yes": {
      const pending = state.confirm;
      state.confirm = null;
      // 批量：二次确认过了才真的提交（用户要求「下载所有链接需要二次确认」）。
      if (pending && Array.isArray(pending.items)) {
        sendMessage({ op: "batch-add", items: pending.items });
      } else if (pending) {
        sendDownload(pending.url, pending.kind, false);
      }
      markActivity();
      render();
      return true;
    }
    default:
      break;
  }

  const data = el.dataset || {};
  if (data.tab) {
    setTab(data.tab);
    return true;
  }
  if (data.job) {
    cancelJob(data.job);
    return true;
  }
  // E16：继续。两个 data 属性二选一，队列优先。
  if (data.queue || data.resumeUrl) {
    const index = state.finished.findIndex(
      (it) => (data.queue && it.queue === data.queue) || (data.resumeUrl && it.url === data.resumeUrl)
    );
    if (index >= 0) resumeJob(state.finished[index], index);
    return true;
  }
  if (data.openGui) {
    sendMessage({ op: "open-gui" }, (reply) => {
      if (!reply || reply.ok === false) {
        state.finished.unshift({
          name: "桌面端",
          ok: false,
          code: null,
          message: (reply && reply.message) || "打开失败",
        });
        state.finished = state.finished.slice(0, 3);
        render();
      }
    });
    return true;
  }
  if (data.copyUrl) {
    const btn = el.closest ? el.closest("[data-copy-url]") : el;
    copyText(data.copyUrl).then((ok) => {
      if (ok) {
        flashCopied(btn);
      } else {
        state.finished.unshift({
          name: fileName(data.copyUrl),
          ok: false,
          code: null,
          message: "复制失败，请手动选中链接",
        });
        state.finished = state.finished.slice(0, 3);
        render();
      }
    });
    return true;
  }
  if (data.dlUrl) {
    sendDownload(data.dlUrl, data.dlKind || "file", false);
    return true;
  }
  return false;
}

// ---- 右键指向的是哪个链接 ------------------------------------------------
//
// 为什么需要这一段：Chrome 的 `contextMenus.onClicked` 对「用 JS 触发下载的按钮」
// 既不给 `linkUrl` 也不给 `srcUrl`，菜单项拿不到 URL 就只能哑掉 ——
// 用户看到的就只剩「下载本页所有链接」那一条。
//
// 用「右键时主动上报」而不是「后台来问」：不需要 sendResponse 往返，
// 也没有"元素已经变了"的时机问题（contextmenu 一定早于菜单点击）。

function urlUnderPointer(start) {
  let el = start;
  for (let depth = 0; el && depth < 6; depth += 1, el = el.parentElement) {
    if (el.href && /^https?:/i.test(el.href)) return el.href;
    for (const attr of [
      "data-url",
      "data-href",
      "data-download-url",
      "data-file",
      "src",
      "href",
    ]) {
      const value = el.getAttribute && el.getAttribute(attr);
      if (!value) continue;
      try {
        const abs = new URL(value, location.href);
        if (/^https?:$/i.test(abs.protocol)) return abs.href;
      } catch {
        /* 不是 URL 就继续往上找 */
      }
    }
  }
  return "";
}

document.addEventListener(
  "contextmenu",
  (event) => {
    if (!alive) return;
    const url = urlUnderPointer(event.target);
    sendMessage({
      op: "context-target",
      url: url || "",
      pageUrl: location.href,
      kind: /\.m3u8(?:$|[?#])/i.test(url || "") ? "hls" : "file",
    });
  },
  true,
);

guarded(() =>
  chrome.runtime.onMessage.addListener((msg) => {
    if (!alive) return;
  if (!msg) return;
  if (msg.op === "show-batch-confirm") {
    // 右键「下载本页所有链接」：**先给用户看清单**，点了「下载」才提交。
    const items = Array.isArray(msg.items) ? msg.items : [];
    if (!items.length) {
      state.finished.unshift({ name: "本页没找到可下载的文件链接", ok: false });
      state.finished = state.finished.slice(0, 3);
      state.collapsed = false;
      state.tab = "recent";
      markActivity();
      render();
      return;
    }
    state.confirm = {
      items,
      skipped: msg.skipped || 0,
      domain: msg.domain || location.host,
      kind: "file",
    };
    state.collapsed = false;
    state.tab = "active";
    markActivity();
    render();
    return;
  }
  if (msg.op === "job-accepted") {
    markActivity();
    if (msg.mode === "queue") {
      // `ok: true` 不能漏：渲染按 `item.ok ? ✓ : ✕` 画图标，漏了就是
    // 一条明明成功的记录顶着红叉（2026-11-28 用户指出）。
    state.finished.unshift({
      name: msg.name || "下载任务",
      ok: true,
      queue: msg.id,
    });
      state.finished = state.finished.slice(0, 3);
      state.collapsed = false;
      state.tab = "recent";
    } else {
      state.active.set(msg.job, {
        job: msg.job,
        name: msg.name || "下载任务",
        percent: 0,
        done: 0,
        total: 0,
        speed: 0,
        eta: 0,
        stopping: false,
        // E16：留住原始请求，停止/失败后「继续」要靠它重投。
        url: msg.url,
        referer: msg.referer,
        kind: msg.hls ? "hls" : "file",
        // 2026-11-27：直连 = 独立进程，桌面端看不见。原因留住，renderActive 里说出来。
        mode: "direct",
        reason: msg.reason || null,
        detail: msg.detail || null,
      });
      state.collapsed = false;
      state.tab = "active";
    }
    render();
    return;
  }
  if (msg.op === "job-progress") {
    if (state.done.has(msg.job)) return;
    let entry = state.active.get(msg.job);
    if (!entry) {
      entry = { job: msg.job, name: msg.name || "下载任务", stopping: false };
      state.active.set(msg.job, entry);
    }
    entry.percent = msg.percent || 0;
    entry.done = msg.done || 0;
    entry.total = msg.total || 0;
    entry.speed = msg.speed || 0;
    entry.eta = msg.eta || 0;
    scheduleRender();
    return;
  }
  if (msg.op === "job-cancel") {
    const entry = state.active.get(msg.job);
    if (entry && !msg.ok) {
      entry.stopping = false;
      entry.error = msg.message || "停止失败";
    }
    scheduleRender();
    return;
  }
  if (msg.op === "job-done") {
    state.done.add(msg.job);
    const entry = state.active.get(msg.job);
    state.active.delete(msg.job);
    state.finished.unshift({
      name: msg.name || "下载任务",
      ok: !!msg.ok,
      canceled: !!msg.canceled,
      // E16：失败要能被 canResume 认出来（不然"失败后继续"没有按钮）。
      failed: !msg.ok && !msg.canceled,
      code: msg.code,
      // E16：续传需要原始 URL —— 直连任务重投时要用它。
      // 从进行中的条目里捞；捞不到就没有按钮（宁可少给，不给一个点了没用的）。
      url: entry && entry.url ? entry.url : undefined,
      referer: entry && entry.referer ? entry.referer : undefined,
      kind: entry && entry.kind ? entry.kind : undefined,
    });
    state.finished = state.finished.slice(0, 3);
    markActivity();
    state.collapsed = false;
    state.tab = state.active.size > 0 ? "active" : "recent";
    render();
  }
})
);

window.addEventListener("resize", () => {
  if (!host) return;
  if (host.style.left && host.style.left !== "auto") {
    const rect = host.getBoundingClientRect();
    moveTo(rect.left, rect.top);
  } else if (!state.collapsed) {
    placePanel();
  }
});
document.addEventListener("keydown", (ev) => {
  if (ev.key === "Escape" && !state.collapsed) closePanel();
});

storageGet(["lastPong"], (values) => {
  if (!alive) return;
  state.hostReady = !!values.lastPong;
  render();
});
guarded(() =>
  chrome.storage.onChanged.addListener(() => {
    if (!alive) return;
    storageGet(["lastPong"], (values) => {
      if (!alive) return;
      state.hostReady = !!values.lastPong;
      render();
    });
  })
);

window.addEventListener("click", onWindowClick, true);
window.addEventListener("message", onPageHookMessage);
// **两个周期任务都必须走 `guardedInterval`**：裸 `setInterval` 在扩展重载后
// 会继续触发，而那时 `chrome.runtime` 已失效 —— 就是用户截图里每 1.5 秒刷一次的错。
guardedInterval(updateIdle, 1000);
render();
refreshMedia();
guardedInterval(refreshMedia, 1500);
sendMessage({ op: "wake" });

// ---------------------------------------------------------------- A2 / A3
// Alt+点击链接 → 交给 dlm（不抢普通点击）。站点黑名单来自扩展设置（options.html），
// 命中就完全不介入：既不 preventDefault，也不发消息。
(() => {
  if (window.__dlmAltClickInstalled) return;
  window.__dlmAltClickInstalled = true;
  const KEY = "siteBlock";
  let blocked = [];
  try {
    storageGet([KEY], (got) => {
      blocked = Array.isArray(got && got[KEY]) ? got[KEY] : [];
    });
    guarded(() =>
      chrome.storage.onChanged.addListener((changes, area) => {
        if (!alive) return;
        if (area === "local" && changes[KEY]) {
          blocked = Array.isArray(changes[KEY].newValue) ? changes[KEY].newValue : [];
        }
      })
    );
  } catch (err) {
    // 扩展被重载后旧内容脚本会失去上下文：这里静默即可，页面功能不受影响。
  }
  const isBlocked = (url) => {
    try {
      const host = new URL(url).hostname.toLowerCase();
      return blocked.some((rule) => host === rule || host.endsWith("." + rule));
    } catch (err) {
      return false;
    }
  };
  document.addEventListener(
    "click",
    (e) => {
      if (!e.altKey || !e.isTrusted || e.defaultPrevented) return;
      const link = e.target && e.target.closest ? e.target.closest("a[href]") : null;
      if (!link) return;
      const href = link.href || "";
      if (!/^https?:/i.test(href) || isBlocked(href)) return;
      e.preventDefault();
      e.stopPropagation();
      try {
        sendMessage({ op: "page-download", url: href, referer: location.href });
      } catch (err) {
        // 同上：上下文失效就什么都不做
      }
    },
    true,
  );
})();
