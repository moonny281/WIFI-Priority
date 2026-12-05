//! 校园网自动认证模块（Tauri 版）：
//!  - 支持「隐藏 WebView2 自动填表」（默认，通用含 JS 加密/动态参数的校园网）与「HTTP 直连」（毫秒级，零 WebView）；
//!  - 支持「可视化测试认证」与「内置浏览器登录并自动抓取凭证」（带顶部地址栏、前进后退刷新、一键设为认证链接）；
//!  - 注入脚本实时回传诊断日志（找到的输入框、按钮、点击结果），并兼容隐藏窗口 0×0 布局、非标准按钮与协议勾选；
//!  - 与链路监视（link.rs）协同：校园网未认证或中途下线时自动认证并定时重试，不判死、不回落低优先级，
//!    仅当更高优先级网络（如手机热点）出现时才由决策器切换过去。

use crate::link;
use crate::model::{CampusAuthConfig, CampusAuthStatus};
use crate::state::Shared;
use crate::util::{now_ms, time_stamp, unix_now};
use serde::Deserialize;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, Url, WebviewUrl, WebviewWindowBuilder, WindowEvent};

const AUTH_WIN_LABEL: &str = "campus-auth-hidden";
const CAPTURE_WIN_LABEL: &str = "campus-auth-capture";
const PORTAL_WIN_LABEL: &str = "campus-auth-view";
const DEFAULT_PROBE_URL: &str = "http://www.msftconnecttest.com/redirect";

#[derive(Debug)]
pub enum AuthReq {
    /// 链路监视检测到指定校园网「网关通但公网不通」时自动触发（受重试间隔约束）
    Auto { ssid: String, if_index: u32, reason: String },
    /// 用户在界面手动点击「立即测试认证」（visible=true 时弹出可见窗口方便观察排查）
    Manual { visible: bool },
    /// 切换离开校园网时取消/清理后台认证窗口
    Cancel,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct CapturePayload {
    kind: Option<String>, // "capture" | "learn" | "submitted" | "set_url" | "log"
    log_msg: Option<String>,
    portal_url: Option<String>,
    username: Option<String>,
    password: Option<String>,
    user_selector: Option<String>,
    pass_selector: Option<String>,
    submit_selector: Option<String>,
    http_url: Option<String>,
    http_method: Option<String>,
    http_content_type: Option<String>,
    http_headers: Option<String>,
    http_body: Option<String>,
}

fn push_log(app: &AppHandle, sh: &Arc<Shared>, msg: &str) {
    let line = format!("{}  {}", time_stamp(), msg);
    if let Ok(mut l) = sh.logs.lock() {
        l.push(line.clone());
        if l.len() > 400 {
            l.drain(0..100);
        }
    }
    let _ = app.emit("log", &line);
}

fn set_status(app: &AppHandle, sh: &Arc<Shared>, state: &str, message: String, retry_count: u32) {
    let st = CampusAuthStatus {
        state: state.to_string(),
        message,
        last_at: unix_now(),
        retry_count,
    };
    if let Ok(mut g) = sh.campus_auth_status.lock() {
        *g = st.clone();
    }
    let _ = app.emit("campus-auth-status", &st);
}

fn close_window(app: &AppHandle, label: &str) {
    if let Some(w) = app.get_webview_window(label) {
        let _ = w.destroy();
    }
}

/// 启动校园网认证后台工作线程。
pub fn spawn(app: AppHandle, sh: Arc<Shared>) {
    let (tx, rx) = mpsc::channel::<AuthReq>();
    if let Ok(mut g) = sh.campus_auth_tx.lock() {
        *g = Some(tx);
    }
    let _ = std::thread::Builder::new().name("campus-auth".into()).spawn(move || {
        let mut last_try_ms: i64 = -1_000_000;
        let mut retry_count: u32 = 0;
        while let Ok(req) = rx.recv() {
            let mut latest = req;
            while let Ok(next) = rx.try_recv() {
                match next {
                    AuthReq::Cancel | AuthReq::Manual { .. } => {
                        latest = next;
                        break;
                    }
                    AuthReq::Auto { .. } => {
                        if matches!(latest, AuthReq::Auto { .. }) {
                            latest = next;
                        }
                    }
                }
            }

            match latest {
                AuthReq::Cancel => {
                    close_window(&app, AUTH_WIN_LABEL);
                    retry_count = 0;
                    sh.campus_auth_busy.store(false, Ordering::Relaxed);
                }
                AuthReq::Auto { ssid, if_index, reason } => {
                    let cfg = sh.settings.lock().unwrap().campus_auth.clone();
                    if !cfg.matches_ssid(&ssid) {
                        continue;
                    }
                    let gap_ms = cfg.retry_interval_sec.clamp(5, 300) * 1000;
                    let now = now_ms();
                    if now - last_try_ms < gap_ms {
                        continue;
                    }
                    last_try_ms = now;
                    retry_count = retry_count.saturating_add(1);
                    let ok = run_auth(&app, &sh, &cfg, if_index, &reason, retry_count, false);
                    if ok {
                        retry_count = 0;
                    }
                }
                AuthReq::Manual { visible } => {
                    let cfg = sh.settings.lock().unwrap().campus_auth.clone();
                    let if_index = current_if_index(&sh).unwrap_or(0);
                    last_try_ms = now_ms();
                    let reason = if visible { "可视化测试认证" } else { "手动测试认证" };
                    let ok = run_auth(&app, &sh, &cfg, if_index, reason, 0, visible);
                    if ok {
                        retry_count = 0;
                    }
                }
            }
        }
    });
}

fn current_if_index(sh: &Arc<Shared>) -> Option<u32> {
    let cur = sh.cur_link.lock().ok()?.clone()?;
    link::read_if(&cur.guid).map(|snap| snap.if_index)
}

fn still_on_campus(sh: &Arc<Shared>, cfg: &CampusAuthConfig, manual: bool) -> bool {
    if manual {
        return true;
    }
    match sh.cur_link.lock().ok().and_then(|g| g.clone()) {
        Some(c) => cfg.matches_ssid(&c.ssid),
        None => false,
    }
}

fn check_wan(if_index: u32) -> bool {
    check_wan_fast(if_index, 900)
}

fn check_wan_fast(if_index: u32, timeout_ms: u64) -> bool {
    if if_index > 0 {
        link::wan_ok(if_index, Duration::from_millis(timeout_ms))
    } else {
        crate::netsh::has_internet()
    }
}

fn format_elapsed(ms: u128) -> String {
    if ms < 1000 {
        format!("{} ms", ms)
    } else {
        format!("{:.2} 秒", ms as f64 / 1000.0)
    }
}

fn run_auth(
    app: &AppHandle,
    sh: &Arc<Shared>,
    cfg: &CampusAuthConfig,
    if_index: u32,
    reason: &str,
    retry_count: u32,
    visible: bool,
) -> bool {
    let manual = retry_count == 0;
    let has_http = !cfg.http_url.trim().is_empty();
    let http_only = cfg.mode == "Http" && !visible;
    if http_only && !has_http {
        let msg = "HTTP 直连模式未填写认证接口 URL，请先配置或使用“内置登录并抓取凭证”".to_string();
        set_status(app, sh, "failed", msg.clone(), retry_count);
        push_log(app, sh, &format!("校园网认证：{}", msg));
        return false;
    }
    if (!http_only && !has_http) && (cfg.username.is_empty() || cfg.password.is_empty()) {
        let msg = "未填写校园网账号或密码".to_string();
        set_status(app, sh, "failed", msg.clone(), retry_count);
        push_log(app, sh, &format!("校园网认证：{}", msg));
        return false;
    }

    sh.campus_auth_busy.store(true, Ordering::Relaxed);
    let t0 = Instant::now();
    let try_http_first = !visible && has_http;
    let mode_label = if try_http_first {
        "HTTP 极速直连"
    } else if visible {
        "可视化自动填表"
    } else {
        "自动填表"
    };
    let start_msg = if retry_count > 1 {
        format!("正在进行校园网认证（{}，第 {} 次重试）…", mode_label, retry_count)
    } else {
        format!("正在进行校园网认证（{}，{}）…", mode_label, reason)
    };
    set_status(app, sh, "authenticating", start_msg.clone(), retry_count);
    push_log(app, sh, &format!("校园网认证：{}", start_msg));

    let res = if try_http_first {
        match run_http_auth(cfg, if_index) {
            Ok(detail) => Ok(detail),
            Err(http_err) if !http_only && !cfg.username.is_empty() && !cfg.password.is_empty() => {
                push_log(
                    app,
                    sh,
                    &format!("校园网认证：HTTP 极速直连未通过（{}），自动回退至 WebView2 自动填表…", http_err),
                );
                run_webview_auth(app, sh, cfg, if_index, manual, false)
            }
            Err(http_err) => Err(http_err),
        }
    } else {
        run_webview_auth(app, sh, cfg, if_index, manual, visible)
    };

    sh.campus_auth_busy.store(false, Ordering::Relaxed);

    match res {
        Ok(detail) => {
            let ms = t0.elapsed().as_millis();
            let msg = format!("认证成功（{}，用时 {}）", detail, format_elapsed(ms));
            set_status(app, sh, "ok", msg.clone(), 0);
            push_log(app, sh, &format!("校园网认证：{}", msg));
            true
        }
        Err(err) => {
            let msg = format!(
                "认证未通过：{}（保持连接，{} 秒后自动重试）",
                err,
                cfg.retry_interval_sec.clamp(5, 300)
            );
            set_status(app, sh, "failed", msg.clone(), retry_count);
            push_log(app, sh, &format!("校园网认证：{}", msg));
            false
        }
    }
}

fn read_loopback_payload(listener: &TcpListener) -> Option<CapturePayload> {
    let (mut stream, _) = listener.accept().ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = vec![0u8; 64 * 1024];
    let n = stream.read(&mut buf).ok()?;
    let req = String::from_utf8_lossy(&buf[..n]);
    let _ = stream.write_all(
        b"HTTP/1.1 200 OK\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK",
    );
    let pos = req.find("\r\n\r\n")?;
    let body = req[pos + 4..].trim();
    serde_json::from_str::<CapturePayload>(body).ok()
}

// ---------------------------------------------------------------------------
// 模式 A：WebView2 自动填表登录（支持隐藏模式与可视化排查模式，实时回传诊断日志）
// ---------------------------------------------------------------------------

fn run_webview_auth(
    app: &AppHandle,
    sh: &Arc<Shared>,
    cfg: &CampusAuthConfig,
    if_index: u32,
    manual: bool,
    visible: bool,
) -> Result<String, String> {
    close_window(app, AUTH_WIN_LABEL);

    let target = if cfg.portal_url.trim().is_empty() {
        DEFAULT_PROBE_URL.to_string()
    } else {
        normalize_url(&cfg.portal_url)
    };
    let parsed = Url::parse(&target).map_err(|e| format!("认证链接格式无效：{}", e))?;

    // 本地回环接收自动填表脚本的诊断日志（以及可视化模式下地址栏的“设为认证链接”）
    let listener = TcpListener::bind("127.0.0.1:0").ok();
    let port = listener.as_ref().and_then(|l| l.local_addr().ok()).map(|a| a.port()).unwrap_or(0);
    if let Some(ref l) = listener {
        let _ = l.set_nonblocking(true);
    }

    let mut js = build_autofill_js(cfg, port);
    if visible {
        js.push('\n');
        js.push_str(&build_toolbar_js(port, "自动填表测试模式"));
    }

    let built = WebviewWindowBuilder::new(app, AUTH_WIN_LABEL, WebviewUrl::External(parsed))
        .title(if visible { "校园网自动填表测试" } else { "校园网自动认证" })
        .inner_size(960.0, 680.0)
        .center()
        .visible(visible)
        .skip_taskbar(!visible)
        .focused(visible)
        .additional_browser_args(crate::winmgr::WV_ARGS)
        .initialization_script(&js)
        .build();

    if let Err(e) = built {
        return Err(format!("创建认证窗口失败：{}", e));
    }

    // 轮询公网连通性 + 消费脚本诊断日志 / 自动学习 HTTP 接口（最长 15 秒）
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut wan_ok = false;
    let mut submitted = false;
    let mut learned: Option<CapturePayload> = None;
    let mut next_wan_check = Instant::now() + Duration::from_millis(600);
    while Instant::now() < deadline {
        if let Some(ref l) = listener {
            while let Some(p) = read_loopback_payload(l) {
                match p.kind.as_deref() {
                    Some("submitted") => {
                        submitted = true;
                        next_wan_check = Instant::now();
                    }
                    Some("learn") => {
                        learned = Some(p);
                    }
                    _ => handle_aux_payload(app, sh, &p),
                }
            }
        }
        if !still_on_campus(sh, cfg, manual) {
            close_window(app, AUTH_WIN_LABEL);
            return Err("已切换到其他网络，取消本次认证".into());
        }
        if Instant::now() >= next_wan_check {
            if check_wan_fast(if_index, 450) {
                wan_ok = true;
                break;
            }
            next_wan_check = Instant::now() + Duration::from_millis(if submitted { 200 } else { 450 });
        }
        std::thread::sleep(Duration::from_millis(30));
    }

    if visible && !wan_ok {
        // 可视化测试未通过时保留窗口，方便用户查看页面提示/验证码/地址栏
        return Err("15 秒内公网未连通，已保留测试窗口供你查看原因".into());
    }

    close_window(app, AUTH_WIN_LABEL);
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(1000));
        crate::util::trim_memory();
    });

    if wan_ok {
        if let Some(ref lp) = learned {
            apply_learned_http(app, sh, lp);
        }
        Ok("公网已连通".into())
    } else {
        Err("已提交表单但公网仍未连通（请点“可视化测试认证”查看页面情况，或检查日志）".into())
    }
}

fn apply_learned_http(app: &AppHandle, sh: &Arc<Shared>, p: &CapturePayload) {
    let Some(hurl) = p.http_url.as_deref().map(str::trim).filter(|x| x.starts_with("http")) else {
        return;
    };
    let (ip, _) = current_if_index(sh).map(link::iface_ipv4_mac).unwrap_or_default();
    let new_settings = {
        let mut s = sh.settings.lock().unwrap();
        let c = &mut s.campus_auth;
        let user = c.username.clone();
        let pass = c.password.clone();
        c.http_url = parameterize(hurl, &user, &pass, &ip);
        if let Some(m) = p.http_method.as_deref() {
            c.http_method = if m.eq_ignore_ascii_case("GET") { "GET".into() } else { "POST".into() };
        }
        if let Some(ct) = p.http_content_type.as_deref().map(str::trim).filter(|x| !x.is_empty()) {
            c.http_content_type = ct.to_string();
        }
        if let Some(hd) = p.http_headers.as_deref().map(str::trim).filter(|x| !x.is_empty()) {
            c.http_headers = hd.to_string();
        }
        if let Some(bd) = p.http_body.as_deref() {
            c.http_body = parameterize(bd, &user, &pass, &ip);
        }
        c.sanitize();
        s.clone()
    };
    crate::util::save_settings(&new_settings);
    let _ = app.emit("settings", &new_settings);
    push_log(
        app,
        sh,
        &format!(
            "校园网认证：已自动学习认证接口（{} {}），下次将自动启用毫秒级 HTTP 极速直连",
            new_settings.campus_auth.http_method, new_settings.campus_auth.http_url
        ),
    );
}

fn handle_aux_payload(app: &AppHandle, sh: &Arc<Shared>, p: &CapturePayload) {
    match p.kind.as_deref() {
        Some("log") => {
            if let Some(m) = p.log_msg.as_deref().map(str::trim).filter(|x| !x.is_empty()) {
                push_log(app, sh, &format!("校园网认证[页面]：{}", m));
            }
        }
        Some("set_url") => {
            if let Some(u) = p.portal_url.as_deref().map(str::trim).filter(|x| x.starts_with("http")) {
                let new_s = {
                    let mut s = sh.settings.lock().unwrap();
                    s.campus_auth.portal_url = u.to_string();
                    s.campus_auth.sanitize();
                    s.clone()
                };
                crate::util::save_settings(&new_s);
                let _ = app.emit("settings", &new_s);
                push_log(app, sh, &format!("校园网认证：已将认证链接设为 {}", u));
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// 模式 B：HTTP 直连认证（WinHTTP 原生调用，毫秒级，零 WebView）
// ---------------------------------------------------------------------------

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn expand_template(tpl: &str, cfg: &CampusAuthConfig, ip: &str, mac: &str) -> String {
    tpl.replace("{{user_url}}", &url_encode(&cfg.username))
        .replace("{{pass_url}}", &url_encode(&cfg.password))
        .replace("{{user}}", &cfg.username)
        .replace("{{pass}}", &cfg.password)
        .replace("{{ip}}", ip)
        .replace("{{mac}}", mac)
}

fn run_http_auth(cfg: &CampusAuthConfig, if_index: u32) -> Result<String, String> {
    let (ip, mac) = if if_index > 0 {
        link::iface_ipv4_mac(if_index)
    } else {
        (String::new(), String::new())
    };
    let url = normalize_url(&expand_template(&cfg.http_url, cfg, &ip, &mac));
    let body = expand_template(&cfg.http_body, cfg, &ip, &mac);
    let headers = expand_template(&cfg.http_headers, cfg, &ip, &mac);
    let method = if cfg.http_method.eq_ignore_ascii_case("GET") { "GET" } else { "POST" };

    let (status, resp_body) = winhttp_request(method, &url, &cfg.http_content_type, &headers, &body)?;
    if status < 200 || status >= 400 {
        return Err(format!("认证接口返回 HTTP {}", status));
    }

    let kw = cfg.http_success_keyword.trim();
    if !kw.is_empty() && resp_body.contains(kw) {
        return Ok(format!("HTTP {}，匹配关键字“{}”", status, kw));
    }

    // 0 ms 立即首检 + 200 ms 复检（350 ms 超时）：成功时毫秒级放行，若接口失效则 <= 0.9 秒快速回退至 WebView2
    for delay_ms in [0u64, 200] {
        if delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(delay_ms));
        }
        if check_wan_fast(if_index, 350) {
            return Ok(format!("HTTP {}，公网已连通", status));
        }
    }

    if !kw.is_empty() {
        Err(format!("HTTP {}，响应未包含“{}”且公网仍不通", status, kw))
    } else {
        Err(format!("HTTP {}，公网仍未连通", status))
    }
}

// ---------------------------------------------------------------------------
// 内置浏览器登录并自动抓取凭证（带顶部地址栏、前进/刷新/前往/设为认证链接）
// ---------------------------------------------------------------------------

pub fn open_capture_window(app: AppHandle, sh: Arc<Shared>, url_override: Option<String>) -> Result<(), String> {
    close_window(&app, CAPTURE_WIN_LABEL);

    let cfg = sh.settings.lock().unwrap().campus_auth.clone();
    let raw_url = url_override
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| if cfg.portal_url.trim().is_empty() { None } else { Some(cfg.portal_url.clone()) })
        .unwrap_or_else(|| DEFAULT_PROBE_URL.to_string());
    let target = normalize_url(&raw_url);
    let parsed = Url::parse(&target).map_err(|e| format!("认证链接格式无效：{}", e))?;

    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("启动本地抓取服务失败：{}", e))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let _ = listener.set_nonblocking(true);

    let mut js = build_toolbar_js(port, "抓取模式：输入网址或直接登录，将自动保存凭证");
    js.push('\n');
    js.push_str(&build_capture_js(port, &cfg.username, &cfg.password));

    set_status(&app, &sh, "capturing", "请在弹出的窗口中输入认证链接并登录，系统将自动抓取凭证…".into(), 0);
    push_log(&app, &sh, &format!("校园网认证：已打开内置登录抓取窗口（{}）", target));

    let app_w = app.clone();
    let sh_w = sh.clone();
    std::thread::spawn(move || {
        let built = WebviewWindowBuilder::new(&app_w, CAPTURE_WIN_LABEL, WebviewUrl::External(parsed))
            .title("校园网登录 — 登录成功后自动抓取凭证")
            .inner_size(1000.0, 720.0)
            .center()
            .visible(true)
            .additional_browser_args(crate::winmgr::WV_ARGS)
            .initialization_script(&js)
            .build();
        let w = match built {
            Ok(w) => w,
            Err(e) => {
                set_status(&app_w, &sh_w, "failed", format!("打开内置登录窗口失败：{}", e), 0);
                return;
            }
        };

        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let closed_ev = closed.clone();
        w.on_window_event(move |ev| {
            if let WindowEvent::Destroyed = ev {
                closed_ev.store(true, Ordering::Relaxed);
            }
        });

        let deadline = Instant::now() + Duration::from_secs(600);
        let mut captured_any = false;
        while !closed.load(Ordering::Relaxed) && Instant::now() < deadline {
            if let Some(payload) = read_loopback_payload(&listener) {
                if matches!(payload.kind.as_deref(), Some("log") | Some("set_url")) {
                    handle_aux_payload(&app_w, &sh_w, &payload);
                } else if apply_captured(&app_w, &sh_w, &payload) {
                    captured_any = true;
                }
            } else {
                if captured_any {
                    let if_idx = current_if_index(&sh_w).unwrap_or(0);
                    if check_wan(if_idx) {
                        std::thread::sleep(Duration::from_millis(1200));
                        close_window(&app_w, CAPTURE_WIN_LABEL);
                        push_log(&app_w, &sh_w, "校园网认证：检测到已联网，自动关闭抓取窗口");
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(120));
            }
        }
    });

    Ok(())
}

/// 打开带地址栏的可见认证页面（方便手输网址、处理验证码或查看校园网状态）。
pub fn open_portal_window(app: AppHandle, sh: Arc<Shared>) -> Result<(), String> {
    let cfg = sh.settings.lock().unwrap().campus_auth.clone();
    let raw = if cfg.portal_url.trim().is_empty() {
        DEFAULT_PROBE_URL.to_string()
    } else {
        cfg.portal_url.clone()
    };
    let parsed = Url::parse(&normalize_url(&raw)).map_err(|e| format!("认证链接格式无效：{}", e))?;
    close_window(&app, PORTAL_WIN_LABEL);

    let listener = TcpListener::bind("127.0.0.1:0").ok();
    let port = listener.as_ref().and_then(|l| l.local_addr().ok()).map(|a| a.port()).unwrap_or(0);
    if let Some(ref l) = listener {
        let _ = l.set_nonblocking(true);
    }
    let js = build_toolbar_js(port, "认证页面（可在顶部输入网址或点“设为认证链接”）");

    let app_w = app.clone();
    let sh_w = sh.clone();
    std::thread::spawn(move || {
        let built = WebviewWindowBuilder::new(&app_w, PORTAL_WIN_LABEL, WebviewUrl::External(parsed))
            .title("校园网认证页面")
            .inner_size(1000.0, 720.0)
            .center()
            .visible(true)
            .additional_browser_args(crate::winmgr::WV_ARGS)
            .initialization_script(&js)
            .build();
        let Ok(w) = built else { return; };
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let closed_ev = closed.clone();
        w.on_window_event(move |ev| {
            if let WindowEvent::Destroyed = ev {
                closed_ev.store(true, Ordering::Relaxed);
            }
        });
        if let Some(l) = listener {
            let deadline = Instant::now() + Duration::from_secs(600);
            while !closed.load(Ordering::Relaxed) && Instant::now() < deadline {
                if let Some(p) = read_loopback_payload(&l) {
                    handle_aux_payload(&app_w, &sh_w, &p);
                } else {
                    std::thread::sleep(Duration::from_millis(150));
                }
            }
        }
    });
    Ok(())
}

fn parameterize(raw: &str, user: &str, pass: &str, ip: &str) -> String {
    let mut s = raw.to_string();
    if !pass.is_empty() {
        let ep = url_encode(pass);
        if ep != pass {
            s = s.replace(&ep, "{{pass_url}}");
        }
        s = s.replace(pass, "{{pass}}");
    }
    if !user.is_empty() {
        let eu = url_encode(user);
        if eu != user {
            s = s.replace(&eu, "{{user_url}}");
        }
        s = s.replace(user, "{{user}}");
    }
    if !ip.is_empty() {
        s = s.replace(ip, "{{ip}}");
    }
    s
}

fn is_probe_url(u: &str) -> bool {
    let low = u.to_ascii_lowercase();
    low.contains("msftconnecttest.com") || low.contains("msftncsi.com") || low.contains("generate_204")
}

fn apply_captured(app: &AppHandle, sh: &Arc<Shared>, p: &CapturePayload) -> bool {
    let (ip, _) = current_if_index(sh)
        .map(link::iface_ipv4_mac)
        .unwrap_or_default();

    let mut updated = false;
    let mut summary_parts: Vec<String> = Vec::new();
    let new_settings = {
        let mut s = sh.settings.lock().unwrap();
        let c = &mut s.campus_auth;

        if let Some(u) = p.portal_url.as_deref().map(str::trim).filter(|x| x.starts_with("http") && !is_probe_url(x)) {
            if c.portal_url != u {
                c.portal_url = u.to_string();
                updated = true;
            }
        }
        if let Some(u) = p.username.as_deref().map(str::trim).filter(|x| !x.is_empty()) {
            c.username = u.to_string();
            summary_parts.push(format!("账号 {}", u));
            updated = true;
        }
        if let Some(pw) = p.password.as_deref().filter(|x| !x.is_empty()) {
            c.password = pw.to_string();
            summary_parts.push("密码已加密保存".into());
            updated = true;
        }
        if let Some(sel) = p.user_selector.as_deref().map(str::trim).filter(|x| !x.is_empty()) {
            c.user_selector = sel.to_string();
            updated = true;
        }
        if let Some(sel) = p.pass_selector.as_deref().map(str::trim).filter(|x| !x.is_empty()) {
            c.pass_selector = sel.to_string();
            updated = true;
        }
        if let Some(sel) = p.submit_selector.as_deref().map(str::trim).filter(|x| !x.is_empty()) {
            c.submit_selector = sel.to_string();
            updated = true;
        }
        if let Some(hurl) = p.http_url.as_deref().map(str::trim).filter(|x| x.starts_with("http")) {
            let user = c.username.clone();
            let pass = c.password.clone();
            c.http_url = parameterize(hurl, &user, &pass, &ip);
            if let Some(m) = p.http_method.as_deref() {
                c.http_method = if m.eq_ignore_ascii_case("GET") { "GET".into() } else { "POST".into() };
            }
            if let Some(ct) = p.http_content_type.as_deref().map(str::trim).filter(|x| !x.is_empty()) {
                c.http_content_type = ct.to_string();
            }
            if let Some(hd) = p.http_headers.as_deref().map(str::trim).filter(|x| !x.is_empty()) {
                c.http_headers = hd.to_string();
            }
            if let Some(bd) = p.http_body.as_deref() {
                c.http_body = parameterize(bd, &user, &pass, &ip);
            }
            summary_parts.push(format!("请求模板 {} {}（后续将自动启用毫秒级 HTTP 极速直连）", c.http_method, c.http_url));
            updated = true;
        }
        if c.ssid.is_empty() {
            if let Some(cur) = sh.cur_link.lock().ok().and_then(|g| g.clone()) {
                c.ssid = cur.ssid;
            }
        }
        c.sanitize();
        s.clone()
    };

    if updated {
        crate::util::save_settings(&new_settings);
        let _ = app.emit("settings", &new_settings);
        let desc = if summary_parts.is_empty() {
            "已更新认证页地址与表单信息".to_string()
        } else {
            summary_parts.join("，")
        };
        let msg = format!("已自动抓取凭证：{}", desc);
        set_status(app, sh, "ok", msg.clone(), 0);
        push_log(app, sh, &format!("校园网认证：{}", msg));
    }
    updated
}

// ---------------------------------------------------------------------------
// 注入脚本：顶部地址栏（Shadow DOM）+ 增强版自动填表 + 凭证抓取
// ---------------------------------------------------------------------------

fn js_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

fn build_toolbar_js(port: u16, hint: &str) -> String {
    format!(
        r#"(function() {{
  if (window.top !== window.self) return;
  if (window.__wpToolbarInit) return;
  window.__wpToolbarInit = true;
  const PORT = {port};
  const HINT = {hint};

  function postAux(obj) {{
    if (!PORT) return;
    try {{
      const b = JSON.stringify(obj);
      if (navigator.sendBeacon) navigator.sendBeacon('http://127.0.0.1:' + PORT + '/capture', b);
      else fetch('http://127.0.0.1:' + PORT + '/capture', {{ method: 'POST', mode: 'no-cors', body: b }}).catch(() => {{}});
    }} catch (e) {{}}
  }}

  function mount() {{
    if (document.getElementById('__wp_nav_host')) return;
    const host = document.createElement('div');
    host.id = '__wp_nav_host';
    host.style.cssText = 'position:fixed;top:0;left:0;right:0;height:44px;z-index:2147483647;margin:0;padding:0;';
    const shadow = host.attachShadow({{ mode: 'open' }});
    shadow.innerHTML = `
      <style>
        .bar {{ display:flex; align-items:center; gap:6px; height:44px; padding:0 10px; box-sizing:border-box;
          background:#1e232e; color:#e6e9f0; border-bottom:1px solid rgba(255,255,255,0.14);
          font-family:"Segoe UI","Microsoft YaHei UI",sans-serif; font-size:13px; }}
        button {{ background:#2d3444; color:#e6e9f0; border:1px solid rgba(255,255,255,0.15); border-radius:6px;
          padding:4px 10px; cursor:pointer; font:inherit; white-space:nowrap; }}
        button:hover {{ background:#3a4358; }}
        button.acc {{ background:#0a6cff; border-color:transparent; color:#fff; font-weight:600; }}
        input {{ flex:1; min-width:120px; background:#12161f; color:#fff; border:1px solid rgba(255,255,255,0.18);
          border-radius:6px; padding:5px 10px; font:inherit; outline:none; }}
        input:focus {{ border-color:#4cc2ff; }}
        .tip {{ font-size:12px; color:#9aa5b8; white-space:nowrap; max-width:220px; overflow:hidden; text-overflow:ellipsis; }}
      </style>
      <div class="bar">
        <button id="b-back" title="后退">←</button>
        <button id="b-fwd" title="前进">→</button>
        <button id="b-rel" title="刷新">↻</button>
        <input id="u-in" type="text" spellcheck="false" placeholder="输入校园网认证链接，按回车跳转" />
        <button id="b-go" class="acc">前往</button>
        <button id="b-save" title="将当前网址保存为固定认证链接">设为认证链接</button>
        <span id="tip" class="tip"></span>
      </div>`;
    const uIn = shadow.getElementById('u-in');
    const tip = shadow.getElementById('tip');
    uIn.value = location.href;
    tip.textContent = HINT;

    function go() {{
      let v = (uIn.value || '').trim();
      if (!v) return;
      if (!/^https?:\/\//i.test(v)) v = 'http://' + v;
      location.href = v;
    }}
    shadow.getElementById('b-back').onclick = () => history.back();
    shadow.getElementById('b-fwd').onclick = () => history.forward();
    shadow.getElementById('b-rel').onclick = () => location.reload();
    shadow.getElementById('b-go').onclick = go;
    uIn.addEventListener('keydown', (e) => {{ if (e.key === 'Enter') go(); }});
    shadow.getElementById('b-save').onclick = () => {{
      const u = location.href;
      postAux({{ kind: 'set_url', portalUrl: u }});
      tip.textContent = '已保存为认证链接';
      tip.style.color = '#3ddc97';
    }};

    window.__wpSetTip = (text, ok) => {{
      tip.textContent = text;
      tip.style.color = ok ? '#3ddc97' : '#ffc857';
    }};

    (document.documentElement || document.body).appendChild(host);
    if (document.body) document.body.style.paddingTop = '46px';
    setInterval(() => {{
      if (shadow.activeElement !== uIn && uIn.value !== location.href) uIn.value = location.href;
    }}, 800);
  }}

  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', mount);
  else mount();
}})();"#,
        port = port,
        hint = js_str(hint),
    )
}

fn build_autofill_js(cfg: &CampusAuthConfig, port: u16) -> String {
    format!(
        r#"(function() {{
  if (window.__wpAutofillInit) return;
  window.__wpAutofillInit = true;
  const PORT = {port};
  const CFG = {{
    user: {user},
    pass: {pass},
    isp: {isp},
    uSel: {u_sel},
    pSel: {p_sel},
    sSel: {s_sel}
  }};

  function postBack(obj) {{
    if (!PORT) return;
    try {{
      const b = JSON.stringify(obj);
      if (navigator.sendBeacon) navigator.sendBeacon('http://127.0.0.1:' + PORT + '/capture', b);
      else origFetch && origFetch('http://127.0.0.1:' + PORT + '/capture', {{ method: 'POST', mode: 'no-cors', body: b }}).catch(() => {{}});
    }} catch (e) {{}}
  }}
  function logPage(msg) {{ postBack({{ kind: 'log', logMsg: msg }}); }}

  function toAbs(u) {{
    try {{ return new URL(u, location.href).href; }} catch (e) {{ return String(u || ''); }}
  }}
  function looksLikeAuth(url, body) {{
    const s = (url + ' ' + body).toLowerCase();
    if (PORT && s.includes('127.0.0.1:' + PORT)) return false;
    if (CFG.user && s.includes(CFG.user.toLowerCase())) return true;
    return /login|auth|portal|drcom|eportal|webauth|do_login|srun|chkstatus|connect/i.test(s);
  }}
  function emitLearn(url, method, ct, body) {{
    if (!url || !url.startsWith('http')) return;
    postBack({{
      kind: 'learn',
      httpUrl: url,
      httpMethod: method || 'POST',
      httpContentType: ct || 'application/x-www-form-urlencoded',
      httpHeaders: location.href.startsWith('http') ? ('Referer: ' + location.href) : '',
      httpBody: body || ''
    }});
  }}

  // 自动学习认证接口：首次 WebView2 登录成功后，后续自动切换为毫秒级 HTTP 直连
  const origFetch = window.fetch ? window.fetch.bind(window) : null;
  if (origFetch) {{
    window.fetch = function(input, init) {{
      try {{
        const url = toAbs(typeof input === 'string' ? input : (input && input.url) || '');
        const method = ((init && init.method) || (input && input.method) || 'GET').toUpperCase();
        let body = '';
        if (init && init.body != null) {{
          body = typeof init.body === 'string' ? init.body
            : (init.body instanceof URLSearchParams ? init.body.toString() : '');
        }}
        if (looksLikeAuth(url, body)) {{
          let ct = '';
          if (init && init.headers) {{
            const h = init.headers;
            if (typeof h.get === 'function' && h.get('content-type')) ct = h.get('content-type');
            else if (h['Content-Type'] || h['content-type']) ct = h['Content-Type'] || h['content-type'];
          }}
          emitLearn(url, method, ct, body);
        }}
      }} catch (e) {{}}
      return origFetch.apply(this, arguments);
    }};
  }}
  const origOpen = XMLHttpRequest.prototype.open;
  const origSend = XMLHttpRequest.prototype.send;
  const origSetHdr = XMLHttpRequest.prototype.setRequestHeader;
  XMLHttpRequest.prototype.open = function(m, u) {{
    this.__wpM = (m || 'GET').toUpperCase();
    this.__wpU = toAbs(u);
    this.__wpCt = '';
    return origOpen.apply(this, arguments);
  }};
  XMLHttpRequest.prototype.setRequestHeader = function(k, v) {{
    if (String(k).toLowerCase() === 'content-type') this.__wpCt = String(v);
    return origSetHdr.apply(this, arguments);
  }};
  XMLHttpRequest.prototype.send = function(body) {{
    try {{
      const bStr = typeof body === 'string' ? body : (body instanceof URLSearchParams ? body.toString() : '');
      if (looksLikeAuth(this.__wpU || '', bStr)) {{
        emitLearn(this.__wpU || '', this.__wpM || 'POST', this.__wpCt, bStr);
      }}
    }} catch (e) {{}}
    return origSend.apply(this, arguments);
  }};
  function learnForm(form) {{
    try {{
      const fd = new FormData(form);
      const params = new URLSearchParams();
      fd.forEach((v, k) => {{ if (typeof v === 'string') params.append(k, v); }});
      emitLearn(toAbs(form.action || location.href), (form.method || 'POST').toUpperCase(), 'application/x-www-form-urlencoded', params.toString());
    }} catch (e) {{}}
  }}
  document.addEventListener('submit', (e) => {{ if (e.target instanceof HTMLFormElement) learnForm(e.target); }}, true);
  const origFormSubmit = HTMLFormElement.prototype.submit;
  HTMLFormElement.prototype.submit = function() {{
    learnForm(this);
    return origFormSubmit.apply(this, arguments);
  }};
  const origAppend = Node.prototype.appendChild;
  Node.prototype.appendChild = function(node) {{
    try {{
      if (node && node.tagName === 'SCRIPT' && node.src && looksLikeAuth(node.src, '')) {{
        emitLearn(toAbs(node.src), 'GET', '', '');
      }}
    }} catch (e) {{}}
    return origAppend.apply(this, arguments);
  }};

  function isNotHidden(el) {{
    if (!el) return false;
    if ((el.type || '').toLowerCase() === 'hidden') return false;
    if (el.disabled) return false;
    const s = window.getComputedStyle(el);
    return s.display !== 'none' && s.visibility !== 'hidden';
  }}

  function isVisuallyShown(el) {{
    if (!isNotHidden(el)) return false;
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0;
  }}

  function setVal(el, val) {{
    if (!el) return;
    try {{ el.focus(); }} catch (e) {{}}
    const proto = el.tagName === 'TEXTAREA' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
    const desc = Object.getOwnPropertyDescriptor(proto, 'value');
    if (desc && desc.set) desc.set.call(el, val);
    else el.value = val;
    el.dispatchEvent(new Event('input', {{ bubbles: true }}));
    el.dispatchEvent(new Event('change', {{ bubbles: true }}));
    el.dispatchEvent(new Event('blur', {{ bubbles: true }}));
  }}

  function clickEl(el) {{
    if (!el) return;
    try {{ el.focus(); }} catch (e) {{}}
    ['pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click'].forEach((ev) => {{
      try {{ el.dispatchEvent(new MouseEvent(ev, {{ bubbles: true, cancelable: true, view: window }})); }} catch (e) {{}}
    }});
    try {{ if (typeof el.click === 'function') el.click(); }} catch (e) {{}}
  }}

  function findPass() {{
    if (CFG.pSel) {{
      const el = document.querySelector(CFG.pSel);
      if (el) return el;
    }}
    const all = Array.from(document.querySelectorAll('input[type="password"]'));
    return all.find(isVisuallyShown) || all.find(isNotHidden) || all[0] || null;
  }}

  function findUser(passEl) {{
    if (CFG.uSel) {{
      const el = document.querySelector(CFG.uSel);
      if (el) return el;
    }}
    const all = Array.from(document.querySelectorAll('input')).filter(i => {{
      const t = (i.type || 'text').toLowerCase();
      return (t === 'text' || t === 'tel' || t === 'email' || t === '') && !i.readOnly && isNotHidden(i);
    }});
    const vis = all.filter(isVisuallyShown);
    const pool = vis.length > 0 ? vis : all;
    const kw = /user|account|login|ddddd|uid|name|学号|账号|用户|手机/i;
    const hit = pool.find(i => kw.test((i.name || '') + ' ' + (i.id || '') + ' ' + (i.placeholder || '')));
    if (hit) return hit;
    if (passEl) {{
      const inputs = Array.from(document.querySelectorAll('input')).filter(isNotHidden);
      const idx = inputs.indexOf(passEl);
      for (let i = idx - 1; i >= 0; i--) {{
        const t = (inputs[i].type || 'text').toLowerCase();
        if (t === 'text' || t === 'tel' || t === 'email' || t === '') return inputs[i];
      }}
    }}
    return pool[0] || null;
  }}

  function selectIsp() {{
    if (!CFG.isp) return;
    const kw = CFG.isp.toLowerCase();
    for (const sel of Array.from(document.querySelectorAll('select'))) {{
      for (const opt of Array.from(sel.options)) {{
        if ((opt.text || '').toLowerCase().includes(kw) || (opt.value || '').toLowerCase().includes(kw)) {{
          sel.value = opt.value;
          sel.dispatchEvent(new Event('change', {{ bubbles: true }}));
          return;
        }}
      }}
    }}
    for (const el of Array.from(document.querySelectorAll('label, input[type="radio"], button, span, a, div'))) {{
      if (el.children.length > 2 || !isNotHidden(el)) continue;
      const txt = (el.textContent || el.value || '').trim().toLowerCase();
      if (txt && txt.length <= 20 && txt.includes(kw)) {{
        clickEl(el);
        return;
      }}
    }}
  }}

  function checkAgreement() {{
    for (const cb of Array.from(document.querySelectorAll('input[type="checkbox"]'))) {{
      if (cb.checked || !isNotHidden(cb)) continue;
      const label = (cb.parentElement && cb.parentElement.textContent) || '';
      if (/同意|协议|条款|agree|terms/i.test(label)) clickEl(cb);
    }}
  }}

  function findSubmit(passEl) {{
    if (CFG.sSel) {{
      const el = document.querySelector(CFG.sSel);
      if (el) return el;
    }}
    const kw = /登录|登陆|认证|连接|上网|login|sign\s*in|connect|submit/i;
    const cands = Array.from(document.querySelectorAll('button, input[type="submit"], input[type="button"], a, div[onclick], span[onclick], [role="button"]')).filter(isNotHidden);
    const vis = cands.filter(isVisuallyShown);
    const pool = vis.length > 0 ? vis : cands;
    const hit = pool.find(el => {{
      const txt = (el.textContent || el.value || el.id || el.name || el.className || '').trim();
      return txt.length <= 40 && kw.test(txt);
    }});
    if (hit) return hit;
    const sub = pool.find(el => el.type === 'submit');
    if (sub) return sub;
    if (passEl && passEl.form) return passEl.form.querySelector('button, input[type="submit"], input[type="button"]');
    return null;
  }}

  let tries = 0;
  let submits = 0;
  let obs = null;
  function attempt() {{
    if (submits >= 2) return;
    tries++;
    const pEl = findPass();
    const uEl = findUser(pEl);
    if (uEl && pEl) {{
      if (obs) {{ try {{ obs.disconnect(); }} catch (e) {{}} obs = null; }}
      submits++;
      setVal(uEl, CFG.user);
      setVal(pEl, CFG.pass);
      selectIsp();
      checkAgreement();
      const btn = findSubmit(pEl);
      logPage('已定位表单（' + location.hostname + '），账号框=' + (uEl.id || uEl.name || uEl.tagName) + '，按钮=' + (btn ? (btn.id || btn.name || (btn.textContent || btn.value || '').trim().slice(0, 12)) : '回车/表单提交') + '（第 ' + submits + ' 次提交）');
      setTimeout(() => {{
        if (btn) {{
          clickEl(btn);
        }} else {{
          pEl.dispatchEvent(new KeyboardEvent('keydown', {{ key: 'Enter', code: 'Enter', keyCode: 13, bubbles: true }}));
          if (pEl.form) {{
            try {{ if (pEl.form.requestSubmit) pEl.form.requestSubmit(); else pEl.form.submit(); }} catch (e) {{}}
          }}
        }}
        postBack({{ kind: 'submitted' }});
      }}, 50);
      // 若页面未跳转，1.8 秒后再兜底补点一次（部分校园网首次点击只初始化校验脚本）
      if (submits < 2) setTimeout(attempt, 1800);
      return;
    }}
    if (tries === 8) {{
      const cnt = document.querySelectorAll('input').length;
      logPage('页面 ' + location.href + ' 暂未找到账号/密码框（当前共 ' + cnt + ' 个 input）');
    }}
    if (tries < 30) setTimeout(attempt, 200);
  }}

  function startWatch() {{
    attempt();
    if (submits === 0 && typeof MutationObserver !== 'undefined') {{
      obs = new MutationObserver(() => {{ if (submits === 0) attempt(); }});
      obs.observe(document.documentElement || document, {{ childList: true, subtree: true }});
    }}
  }}
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', startWatch);
  else startWatch();
}})();"#,
        port = port,
        user = js_str(&cfg.username),
        pass = js_str(&cfg.password),
        isp = js_str(&cfg.isp),
        u_sel = js_str(&cfg.user_selector),
        p_sel = js_str(&cfg.pass_selector),
        s_sel = js_str(&cfg.submit_selector),
    )
}

fn build_capture_js(port: u16, prefill_user: &str, prefill_pass: &str) -> String {
    format!(
        r#"(function() {{
  if (window.__wpCaptureInit) return;
  window.__wpCaptureInit = true;
  const ENDPOINT = 'http://127.0.0.1:{port}/capture';
  const PRE_USER = {pre_user};
  const PRE_PASS = {pre_pass};

  const state = {{
    kind: 'capture',
    portalUrl: location.href,
    username: PRE_USER || '',
    password: PRE_PASS || '',
    userSelector: '',
    passSelector: '',
    submitSelector: '',
    httpUrl: '',
    httpMethod: '',
    httpContentType: '',
    httpHeaders: '',
    httpBody: ''
  }};

  function cssPath(el) {{
    if (!el || el.nodeType !== 1) return '';
    if (el.id) return '#' + CSS.escape(el.id);
    if (el.name) return el.tagName.toLowerCase() + '[name="' + el.name.replace(/"/g, '\\"') + '"]';
    const parts = [];
    let cur = el;
    while (cur && cur.nodeType === 1 && parts.length < 4) {{
      let seg = cur.tagName.toLowerCase();
      if (cur.id) {{ parts.unshift('#' + CSS.escape(cur.id)); break; }}
      const parent = cur.parentElement;
      if (parent) {{
        const same = Array.from(parent.children).filter(c => c.tagName === cur.tagName);
        if (same.length > 1) seg += ':nth-of-type(' + (same.indexOf(cur) + 1) + ')';
      }}
      parts.unshift(seg);
      cur = parent;
    }}
    return parts.join(' > ');
  }}

  function report(tip) {{
    state.portalUrl = location.href;
    if (!state.httpHeaders && location.href.startsWith('http')) {{
      state.httpHeaders = 'Referer: ' + location.href;
    }}
    const body = JSON.stringify(state);
    try {{
      if (navigator.sendBeacon) navigator.sendBeacon(ENDPOINT, body);
      else fetch(ENDPOINT, {{ method: 'POST', mode: 'no-cors', body }}).catch(() => {{}});
      if (tip && window.__wpSetTip) window.__wpSetTip(tip, true);
    }} catch (e) {{}}
  }}

  function scanInputs() {{
    const p = document.querySelector('input[type="password"]');
    if (p) {{
      if (p.value) state.password = p.value;
      state.passSelector = cssPath(p);
      const all = Array.from(document.querySelectorAll('input')).filter(i => {{
        const t = (i.type || 'text').toLowerCase();
        return (t === 'text' || t === 'tel' || t === 'email' || t === '') && !i.disabled;
      }});
      const u = all.find(i => i.value) || all[0];
      if (u) {{
        if (u.value) state.username = u.value;
        state.userSelector = cssPath(u);
      }}
    }}
  }}

  document.addEventListener('input', (e) => {{
    const el = e.target;
    if (!(el instanceof HTMLInputElement)) return;
    const t = (el.type || 'text').toLowerCase();
    if (t === 'password') {{
      state.password = el.value;
      state.passSelector = cssPath(el);
    }} else if (t === 'text' || t === 'tel' || t === 'email' || t === '') {{
      state.username = el.value;
      state.userSelector = cssPath(el);
    }}
  }}, true);

  document.addEventListener('click', (e) => {{
    const el = e.target && e.target.closest ? e.target.closest('button, input[type="submit"], input[type="button"], a, div[onclick], span[onclick], [role="button"]') : null;
    if (!el) return;
    const txt = (el.textContent || el.value || '').trim();
    if (/登录|登陆|认证|连接|上网|login|sign|connect|submit/i.test(txt) || el.type === 'submit') {{
      state.submitSelector = cssPath(el);
      scanInputs();
      if (state.username || state.password) report('已抓取账号与表单选择器');
    }}
  }}, true);

  function toAbs(u) {{
    try {{ return new URL(u, location.href).href; }} catch (e) {{ return String(u || ''); }}
  }}

  function looksLikeAuth(url, body) {{
    const s = (url + ' ' + body).toLowerCase();
    if (s.includes('127.0.0.1:{port}')) return false;
    if (state.username && s.includes(state.username.toLowerCase())) return true;
    return /login|auth|portal|drcom|eportal|webauth|do_login|srun|chkstatus|connect/i.test(s);
  }}

  const origFetch = window.fetch;
  if (origFetch) {{
    window.fetch = function(input, init) {{
      try {{
        const url = toAbs(typeof input === 'string' ? input : (input && input.url) || '');
        const method = ((init && init.method) || (input && input.method) || 'GET').toUpperCase();
        let body = '';
        if (init && init.body != null) {{
          body = typeof init.body === 'string' ? init.body
            : (init.body instanceof URLSearchParams ? init.body.toString() : '');
        }}
        if (looksLikeAuth(url, body)) {{
          scanInputs();
          state.httpUrl = url;
          state.httpMethod = method;
          state.httpBody = body;
          if (init && init.headers) {{
            const h = init.headers;
            if (typeof h.get === 'function' && h.get('content-type')) state.httpContentType = h.get('content-type');
            else if (h['Content-Type'] || h['content-type']) state.httpContentType = h['Content-Type'] || h['content-type'];
          }}
          report('已抓取登录请求（fetch）');
        }}
      }} catch (e) {{}}
      return origFetch.apply(this, arguments);
    }};
  }}

  const origOpen = XMLHttpRequest.prototype.open;
  const origSend = XMLHttpRequest.prototype.send;
  const origSetHdr = XMLHttpRequest.prototype.setRequestHeader;
  XMLHttpRequest.prototype.open = function(m, u) {{
    this.__wpM = (m || 'GET').toUpperCase();
    this.__wpU = toAbs(u);
    this.__wpCt = '';
    return origOpen.apply(this, arguments);
  }};
  XMLHttpRequest.prototype.setRequestHeader = function(k, v) {{
    if (String(k).toLowerCase() === 'content-type') this.__wpCt = String(v);
    return origSetHdr.apply(this, arguments);
  }};
  XMLHttpRequest.prototype.send = function(body) {{
    try {{
      const bStr = typeof body === 'string' ? body : (body instanceof URLSearchParams ? body.toString() : '');
      if (looksLikeAuth(this.__wpU || '', bStr)) {{
        scanInputs();
        state.httpUrl = this.__wpU || '';
        state.httpMethod = this.__wpM || 'POST';
        state.httpBody = bStr;
        if (this.__wpCt) state.httpContentType = this.__wpCt;
        report('已抓取登录请求（XHR）');
      }}
    }} catch (e) {{}}
    return origSend.apply(this, arguments);
  }};

  function captureForm(form) {{
    try {{
      scanInputs();
      const fd = new FormData(form);
      const params = new URLSearchParams();
      fd.forEach((v, k) => {{ if (typeof v === 'string') params.append(k, v); }});
      state.httpUrl = toAbs(form.action || location.href);
      state.httpMethod = (form.method || 'POST').toUpperCase();
      state.httpContentType = 'application/x-www-form-urlencoded';
      state.httpBody = params.toString();
      report('已抓取表单登录请求');
    }} catch (e) {{}}
  }}
  document.addEventListener('submit', (e) => {{ if (e.target instanceof HTMLFormElement) captureForm(e.target); }}, true);
  const origFormSubmit = HTMLFormElement.prototype.submit;
  HTMLFormElement.prototype.submit = function() {{
    captureForm(this);
    return origFormSubmit.apply(this, arguments);
  }};

  const origAppend = Node.prototype.appendChild;
  Node.prototype.appendChild = function(node) {{
    try {{
      if (node && node.tagName === 'SCRIPT' && node.src && looksLikeAuth(node.src, '')) {{
        scanInputs();
        state.httpUrl = toAbs(node.src);
        state.httpMethod = 'GET';
        state.httpBody = '';
        report('已抓取登录请求（JSONP）');
      }}
    }} catch (e) {{}}
    return origAppend.apply(this, arguments);
  }};

  function prefill() {{
    if (!PRE_USER && !PRE_PASS) return;
    const p = document.querySelector('input[type="password"]');
    if (p && PRE_PASS && !p.value) {{
      p.value = PRE_PASS;
      p.dispatchEvent(new Event('input', {{ bubbles: true }}));
    }}
    if (PRE_USER) {{
      const u = Array.from(document.querySelectorAll('input')).find(i => {{
        const t = (i.type || 'text').toLowerCase();
        return (t === 'text' || t === 'tel' || t === 'email' || t === '') && !i.disabled && !i.value;
      }});
      if (u) {{
        u.value = PRE_USER;
        u.dispatchEvent(new Event('input', {{ bubbles: true }}));
      }}
    }}
  }}
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', () => setTimeout(prefill, 400));
  else setTimeout(prefill, 400);
}})();"#,
        port = port,
        pre_user = js_str(prefill_user),
        pre_pass = js_str(prefill_pass),
    )
}

fn normalize_url(raw: &str) -> String {
    let t = raw.trim();
    if t.starts_with("http://") || t.starts_with("https://") {
        t.to_string()
    } else {
        format!("http://{}", t)
    }
}

// ---------------------------------------------------------------------------
// 原生 WinHTTP 客户端（零第三方依赖，支持 HTTPS 自签名校园网证书）
// ---------------------------------------------------------------------------

#[cfg(windows)]
#[link(name = "winhttp")]
extern "system" {
    fn WinHttpOpen(
        agent: *const u16,
        access_type: u32,
        proxy: *const u16,
        bypass: *const u16,
        flags: u32,
    ) -> *mut std::ffi::c_void;
    fn WinHttpSetTimeouts(
        handle: *mut std::ffi::c_void,
        resolve: i32,
        connect: i32,
        send: i32,
        receive: i32,
    ) -> i32;
    fn WinHttpConnect(
        session: *mut std::ffi::c_void,
        server: *const u16,
        port: u16,
        reserved: u32,
    ) -> *mut std::ffi::c_void;
    fn WinHttpOpenRequest(
        connect: *mut std::ffi::c_void,
        verb: *const u16,
        object_name: *const u16,
        version: *const u16,
        referrer: *const u16,
        accept_types: *const *const u16,
        flags: u32,
    ) -> *mut std::ffi::c_void;
    fn WinHttpSetOption(
        handle: *mut std::ffi::c_void,
        option: u32,
        buffer: *const std::ffi::c_void,
        buffer_len: u32,
    ) -> i32;
    fn WinHttpSendRequest(
        request: *mut std::ffi::c_void,
        headers: *const u16,
        headers_len: u32,
        optional: *const std::ffi::c_void,
        optional_len: u32,
        total_len: u32,
        context: usize,
    ) -> i32;
    fn WinHttpReceiveResponse(request: *mut std::ffi::c_void, reserved: *mut std::ffi::c_void) -> i32;
    fn WinHttpQueryHeaders(
        request: *mut std::ffi::c_void,
        info_level: u32,
        name: *const u16,
        buffer: *mut std::ffi::c_void,
        buffer_len: *mut u32,
        index: *mut u32,
    ) -> i32;
    fn WinHttpQueryDataAvailable(request: *mut std::ffi::c_void, available: *mut u32) -> i32;
    fn WinHttpReadData(
        request: *mut std::ffi::c_void,
        buffer: *mut std::ffi::c_void,
        to_read: u32,
        read: *mut u32,
    ) -> i32;
    fn WinHttpCloseHandle(handle: *mut std::ffi::c_void) -> i32;
}

#[cfg(windows)]
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn winhttp_request(
    method: &str,
    url_str: &str,
    content_type: &str,
    extra_headers: &str,
    body: &str,
) -> Result<(u16, String), String> {
    let parsed = Url::parse(url_str).map_err(|e| format!("URL 解析失败：{}", e))?;
    let is_https = parsed.scheme().eq_ignore_ascii_case("https");
    let host = parsed.host_str().ok_or_else(|| "URL 缺少主机名".to_string())?;
    let port = parsed.port_or_known_default().unwrap_or(if is_https { 443 } else { 80 });
    let mut path = parsed.path().to_string();
    if path.is_empty() {
        path.push('/');
    }
    if let Some(q) = parsed.query() {
        path.push('?');
        path.push_str(q);
    }

    let mut hdr = String::new();
    if method.eq_ignore_ascii_case("POST") && !content_type.trim().is_empty() {
        hdr.push_str("Content-Type: ");
        hdr.push_str(content_type.trim());
        hdr.push_str("\r\n");
    }
    for line in extra_headers.lines() {
        let l = line.trim();
        if l.contains(':') {
            hdr.push_str(l);
            hdr.push_str("\r\n");
        }
    }

    // 复用进程级 WinHTTP Session，利用内置 HTTP Keep-Alive 连接池与 DNS 缓存实现毫秒级发包
    static WINHTTP_SESSION: OnceLock<usize> = OnceLock::new();
    unsafe {
        let sess_addr = *WINHTTP_SESSION.get_or_init(|| {
            let agent = to_wide("WifiPriority/1.3");
            let h = WinHttpOpen(agent.as_ptr(), 1, std::ptr::null(), std::ptr::null(), 0);
            if !h.is_null() {
                WinHttpSetTimeouts(h, 1000, 1500, 1500, 2500);
            }
            h as usize
        });
        let h_sess = sess_addr as *mut std::ffi::c_void;
        if h_sess.is_null() {
            return Err("WinHttpOpen 失败".into());
        }

        let w_host = to_wide(host);
        let h_conn = WinHttpConnect(h_sess, w_host.as_ptr(), port, 0);
        if h_conn.is_null() {
            return Err(format!("连接 {} 失败", host));
        }

        let w_verb = to_wide(method);
        let w_path = to_wide(&path);
        let flags = if is_https { 0x0080_0000 } else { 0 };
        let h_req = WinHttpOpenRequest(
            h_conn,
            w_verb.as_ptr(),
            w_path.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            flags,
        );
        if h_req.is_null() {
            WinHttpCloseHandle(h_conn);
            return Err("WinHttpOpenRequest 失败".into());
        }

        if is_https {
            let sec_flags: u32 = 0x0100 | 0x0200 | 0x1000 | 0x2000;
            WinHttpSetOption(h_req, 31, &sec_flags as *const u32 as *const std::ffi::c_void, 4);
        }

        let w_hdr = if hdr.is_empty() { None } else { Some(to_wide(&hdr)) };
        let body_bytes = if method.eq_ignore_ascii_case("POST") { body.as_bytes() } else { &[] };
        let sent = WinHttpSendRequest(
            h_req,
            w_hdr.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
            if w_hdr.is_some() { u32::MAX } else { 0 },
            if body_bytes.is_empty() { std::ptr::null() } else { body_bytes.as_ptr() as *const std::ffi::c_void },
            body_bytes.len() as u32,
            body_bytes.len() as u32,
            0,
        );
        if sent == 0 || WinHttpReceiveResponse(h_req, std::ptr::null_mut()) == 0 {
            WinHttpCloseHandle(h_req);
            WinHttpCloseHandle(h_conn);
            return Err("发送认证请求失败或超时".into());
        }

        let mut status: u32 = 0;
        let mut slen: u32 = 4;
        WinHttpQueryHeaders(
            h_req,
            19 | 0x2000_0000,
            std::ptr::null(),
            &mut status as *mut u32 as *mut std::ffi::c_void,
            &mut slen,
            std::ptr::null_mut(),
        );

        let mut raw = Vec::new();
        loop {
            let mut avail: u32 = 0;
            if WinHttpQueryDataAvailable(h_req, &mut avail) == 0 || avail == 0 {
                break;
            }
            let chunk_len = (avail as usize).min(16 * 1024);
            let mut buf = vec![0u8; chunk_len];
            let mut read: u32 = 0;
            if WinHttpReadData(h_req, buf.as_mut_ptr() as *mut std::ffi::c_void, chunk_len as u32, &mut read) == 0
                || read == 0
            {
                break;
            }
            raw.extend_from_slice(&buf[..read as usize]);
            if raw.len() >= 128 * 1024 {
                break;
            }
        }

        WinHttpCloseHandle(h_req);
        WinHttpCloseHandle(h_conn);

        let text = match std::str::from_utf8(&raw) {
            Ok(s) => s.to_string(),
            Err(_) => encoding_rs::GBK.decode(&raw).0.into_owned(),
        };
        Ok((status as u16, text))
    }
}

#[cfg(not(windows))]
fn winhttp_request(
    _method: &str,
    _url_str: &str,
    _content_type: &str,
    _extra_headers: &str,
    _body: &str,
) -> Result<(u16, String), String> {
    Err("仅支持 Windows".into())
}
