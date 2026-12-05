//! 切换引擎（事件驱动，独立线程）：
//!  - 原生 WLAN 接口：每 250 ms 用进程内调用读一次缓存数据（< 5 ms），WLAN 通知（断线/连上/扫描完成）立刻唤醒；
//!  - 后台按 scan_interval_sec 主动请求扫描（0 = 连续扫描），扫描结果一出来就评估；
//!  - 决策逻辑在 decide.rs（纯函数），这里只负责 IO；
//!  - 原生读取失败时自动回退到 netsh 模式（慢，但兼容）。

use crate::decide::{Decider, Plan};
use crate::freshness::Freshness;
use crate::link::{self, CurLink};
use crate::model::*;
use crate::native;
use crate::netsh;
use crate::parse;
use crate::state::Shared;
use crate::util::{now_ms, short_stamp, time_stamp, unix_now};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 引擎向外界（界面、托盘、通知）汇报的接口，由 main.rs 用 Tauri 实现。
pub trait Host: Send + Sync + 'static {
    fn on_status(&self, status: &EngineStatus);
    fn on_log(&self, line: &str);
    fn on_switched(&self, from: Option<&str>, to: &str, reason: &str);
}

pub fn spawn<H: Host>(host: Arc<H>, shared: Arc<Shared>) {
    let (tx, rx) = mpsc::channel::<u32>();
    if let Ok(mut g) = shared.wake.lock() {
        *g = Some(tx.clone());
    }
    let _ = std::thread::Builder::new().name("wifi-engine".into()).spawn(move || {
        let mut e = Engine::new(host, shared, tx);
        e.run(rx);
    });
}

fn log_line<H: Host>(host: &Arc<H>, sh: &Arc<Shared>, msg: &str) {
    let line = format!("{}  {}", time_stamp(), msg);
    if let Ok(mut l) = sh.logs.lock() {
        l.push(line.clone());
        if l.len() > 400 {
            l.drain(0..100); // 一次丢一批，避免每条日志都 O(n) 搬移
        }
    }
    host.on_log(&line);
}

/// 确保“当前连接”出现在附近网络里，并以网卡上报的信号为准。
fn ensure_current(st: &mut WifiState) {
    if !st.connected {
        return;
    }
    let idx = match st.nearby.iter().position(|n| n.ssid == st.ssid) {
        Some(i) => i,
        None => {
            st.nearby.push(NearbyNetwork { ssid: st.ssid.clone(), ..Default::default() });
            st.nearby.len() - 1
        }
    };
    let (cur_bssid, cur_band, cur_iface, signal) = (st.cur_bssid.clone(), st.cur_band, st.cur_iface, st.signal);
    let cur_profile = st.cur_profile.clone();
    let n = &mut st.nearby[idx];
    if n.profile.is_none() {
        n.profile = cur_profile;
    }
    let pos = cur_bssid
        .as_ref()
        .and_then(|cb| n.bss.iter().position(|b| b.bssid.eq_ignore_ascii_case(cb)));
    let i = match pos {
        Some(i) => i,
        None => {
            n.bss.push(BssInfo {
                bssid: cur_bssid.clone().unwrap_or_default(),
                band: cur_band,
                iface: cur_iface,
                ..Default::default()
            });
            n.bss.len() - 1
        }
    };
    n.bss[i].signal = signal;
    if n.bss[i].band == 0 {
        n.bss[i].band = cur_band;
    }
    parse::summarize(n);
}

struct Engine<H: Host> {
    host: Arc<H>,
    sh: Arc<Shared>,
    client: Option<native::Client>,
    native_ok: bool,
    dec: Decider,
    fresh: Freshness, // 识别缓存里已经消失的接入点
    last_scan_at: i64,
    connecting_seen_at: i64, // 最近一次看到“正在连接”的时间
    scan_busy: bool,
    last_scan_directed: bool, // 上一次发出的是定向扫描：完成时不推进 Freshness，避免把其他网络误标成 stale
    hunt_rr: usize, // 猎取模式定向扫描 / 全信道扫描交替计数
    last_sig: u64, // 状态指纹（哈希）：每个 tick 都比较，不再拼接大字符串
    last_pub_at: i64,
    cur_ssid: Arc<Mutex<Option<String>>>, // 仅 netsh 兼容模式的旧联网检测使用
    cur_link: Arc<Mutex<Option<CurLink>>>, // 发布给链路监视线程：当前连接的 SSID / 网卡 GUID / 连接开始时间
    mon_tx: mpsc::Sender<u32>,             // 把 WLAN 通知转发给链路监视线程，让它立即跑一轮
    mon_rx: Option<mpsc::Receiver<u32>>,
    conn_key: (String, String), // (ssid, bssid)：变了就算“新的一次连接”
    conn_at: i64,
}

impl<H: Host> Engine<H> {
    fn new(host: Arc<H>, sh: Arc<Shared>, tx: mpsc::Sender<u32>) -> Engine<H> {
        let client = native::Client::open(tx);
        let native_ok = client.is_some();
        let (mon_tx, mon_rx) = mpsc::channel::<u32>();
        let cur_link = sh.cur_link.clone();
        sh.native_mode.store(native_ok, std::sync::atomic::Ordering::Relaxed);
        Engine {
            host,
            sh,
            client,
            native_ok,
            dec: Decider::new(),
            fresh: Freshness::new(now_ms()),
            last_scan_at: -100_000,
            connecting_seen_at: 0,
            scan_busy: false,
            last_scan_directed: false,
            hunt_rr: 0,
            last_sig: 0,
            last_pub_at: 0,
            cur_ssid: Arc::new(Mutex::new(None)),
            cur_link,
            mon_tx,
            mon_rx: Some(mon_rx),
            conn_key: (String::new(), String::new()),
            conn_at: 0,
        }
    }

    fn log(&self, msg: &str) {
        log_line(&self.host, &self.sh, msg);
    }

    fn run(&mut self, rx: mpsc::Receiver<u32>) {
        if self.native_ok {
            self.log("已启用原生 WLAN 接口：事件驱动，毫秒级响应");
        } else {
            self.log("无法打开原生 WLAN 接口，使用 netsh 兼容模式（切换较慢）");
        }
        if BAND_POLICY_MIGRATED.load(std::sync::atomic::Ordering::SeqCst) {
            self.log("v1.1.3：频段策略已由“全局偏好频段优先”改为“仅同一网络内”（列表顺序绝对优先）——旧策略会让当前的 5G 网络排在列表更靠前的 2.4G 网络之前，导致更高优先级的网络出现时不切换。想恢复可在 设置 → 频段偏好 里改回");
        }
        if INTERNET_CHECK_MIGRATED.load(std::sync::atomic::Ordering::SeqCst) {
            self.log("v1.1.8：联网检测已默认开启（硬件链路读数 + 网关 + 公网分层检测，不会再把刚连上的热点误判成“无法上网”）。不想要可在 设置 里关闭");
        }
        // 链路监视线程（v1.1.8）：网卡硬件读数 + 绑定网卡的分层探测，判死后秒级回落
        if let Some(rx) = self.mon_rx.take() {
            let (host, sh) = (self.host.clone(), self.sh.clone());
            link::spawn_monitor(
                self.sh.clone(),
                self.cur_link.clone(),
                self.dec.no_net_handle(),
                self.dec.unusable_handle(),
                rx,
                move |m| log_line(&host, &sh, m),
            );
        }
        // 旧的联网检测线程只在 netsh 兼容模式（拿不到网卡 GUID）下工作
        self.spawn_internet_monitor();

        loop {
            let wait = self.tick();
            match rx.recv_timeout(Duration::from_millis(wait)) {
                Ok(code) => {
                    self.note(code);
                    while let Ok(c) = rx.try_recv() {
                        self.note(c);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    fn note(&mut self, code: u32) {
        if code == 7 {
            // 仅全信道扫描完成时推进 Freshness 与断线验证；定向扫描只刷新单个 SSID，绝不能把备选网络标旧
            if !self.last_scan_directed {
                self.fresh.scan_done(now_ms());
                self.dec.note_scan_done(now_ms()); // 断线后用它判断原网络是不是真的没了（热点被关）
            }
        }
        if code == 7 || code == 8 {
            self.scan_busy = false; // 扫描完成 / 失败
            self.last_scan_directed = false;
        }
        // 断线类通知（ACM disconnecting/disconnected、MSM disassociating/disconnected）：300 ms 后立刻扫描一次，
        // 马上知道刚才的网络还在不在、下一个网络是否可用。延后 300 ms 是为了不打断用户手动换网的关联过程。
        if code == 20 || code == 21 || code == native::MSM_DISASSOCIATING || code == native::MSM_DISCONNECTED {
            self.sh.scan_asap.store(now_ms() + 120, std::sync::atomic::Ordering::Relaxed);
        }
        // 断线通知打一行日志：通知到来的时刻和“判死”的时刻对比，就能知道手机关热点时有没有发断开帧
        // （通知比判死早 = 有断开帧；通知比判死晚好几秒 = 没有，Windows 靠信标丢失才发现）
        let note_name = match code {
            20 => Some("ACM 正在断开"),
            21 => Some("ACM 已断开"),
            c if c == native::MSM_DISASSOCIATING => Some("MSM 解除关联"),
            c if c == native::MSM_DISCONNECTED => Some("MSM 已断开"),
            _ => None,
        };
        if let Some(n) = note_name {
            self.log(&format!("WLAN 通知：{}", n));
        }
        if code == native::ACM_CONNECTION_ATTEMPT_FAIL {
            // 驱动已经明确告知“连接请求失败”：不再傻等 SETTLE_MS
            self.dec.note_attempt_failed(now_ms());
        }
        let _ = self.mon_tx.send(code); // ACM / MSM 事件都叫醒链路监视线程
    }

    fn start_scan_if_due(&mut self, s: &Settings) {
        let now = now_ms();
        let asap_at = self.sh.scan_asap.load(std::sync::atomic::Ordering::Relaxed);
        let asap = asap_at != 0 && now >= asap_at;
        // 链路监视线程判死当前网络后置位：先读取而不清除，避免被下方 scan_busy 提前返回时把紧急标志吞掉
        let urgent = self.sh.urgent_scan.load(std::sync::atomic::Ordering::Relaxed);
        // 仅非紧急情况下，链路监视怀疑当前连接正在断线时短暂停扫，避免干扰驱动处理断线
        if !urgent && !asap && self.sh.link_suspect.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let normal_gap = if s.scan_interval_sec <= 0 { 400 } else { s.scan_interval_sec * 1000 };
        // 猎取模式（有更高优先级的已保存网络尚未就绪，或当前不可用 / 未连接）：用更短的间隔扫描，热点一打开就能看到并连上。
        // 正在大流量（视频通话 / 下载）时不加速，免得扫描打断它。
        let busy = self.sh.busy_bps.load(std::sync::atomic::Ordering::Relaxed) > 1_500_000;
        let gap = if s.hunt_scan_ms > 0 && self.dec.hunting() && !busy {
            normal_gap.min(s.hunt_scan_ms)
        } else {
            normal_gap
        };
        if !urgent && !asap && now - self.last_scan_at < gap {
            return;
        }
        // 正在连接时不扫描：用户在 Windows 里手动连、或我们自己刚发出的连接请求。
        // 有些网卡驱动在关联过程中被扫描打断会直接报“无法连接网络”（手机热点响应慢，更容易中招）。
        if !urgent && self.connecting_seen_at != 0 && now - self.connecting_seen_at < 2000 {
            return;
        }
        if self.dec.active_target().is_some() {
            return;
        }
        if self.scan_busy && now - self.last_scan_at < 2500 {
            return; // 上一次扫描还没完成；urgent/asap 保留不清除，等 ACM 7 到达立刻补扫
        }
        self.last_scan_at = now;
        if urgent {
            self.sh.urgent_scan.store(false, std::sync::atomic::Ordering::Relaxed);
        }
        if asap {
            self.sh.scan_asap.store(0, std::sync::atomic::Ordering::Relaxed);
        }
        let mut ok = false;
        let mut directed = false;
        if let Some(c) = &self.client {
            let targets = self.dec.hunt_targets();
            if !urgent && !asap && self.dec.hunting() && !targets.is_empty() {
                let use_directed = (self.hunt_rr % 2) == 0;
                let idx = (self.hunt_rr / 2) % targets.len();
                self.hunt_rr = self.hunt_rr.wrapping_add(1);
                if use_directed {
                    ok = c.scan_directed(&targets[idx]);
                    if ok {
                        directed = true;
                    } else {
                        ok = c.scan();
                    }
                } else {
                    ok = c.scan();
                }
            } else {
                ok = c.scan();
            }
        }
        // 请求没被接受就不会有“扫描完成”通知，别把 scan_busy 挂着空等
        self.scan_busy = ok;
        self.last_scan_directed = ok && directed;
    }

    /// 一轮：读状态 → 决策 → 执行。返回下一轮前的等待毫秒数。
    fn tick(&mut self) -> u64 {
        let t0 = Instant::now();
        let s = self.sh.settings.lock().unwrap().clone();

        let mut st_opt: Option<WifiState> = None;
        let (mut ms_scan, mut ms_read) = (0u128, 0u128);
        if self.native_ok {
            let t_r = Instant::now();
            if let Some(c) = self.client.as_mut() {
                st_opt = c.read_state();
            }
            ms_read = t_r.elapsed().as_millis();
            if st_opt.is_none() {
                self.native_ok = false;
                self.sh.native_mode.store(false, std::sync::atomic::Ordering::Relaxed);
                self.log("原生 WLAN 读取校验失败，已回退到 netsh 兼容模式（切换较慢）");
            }
        }
        let mut st = match st_opt {
            Some(x) => x,
            None => {
                if let Some(c) = &self.client {
                    c.scan();
                    std::thread::sleep(Duration::from_millis(2500));
                }
                netsh::read_state()
            }
        };

        self.fresh.apply(&mut st, now_ms());
        self.sh.cur_silent.store(st.connected && self.fresh.cur_silent, std::sync::atomic::Ordering::Relaxed);
        ensure_current(&mut st);
        if st.connecting {
            self.connecting_seen_at = now_ms();
        }
        if let Ok(mut g) = self.cur_ssid.lock() {
            *g = if st.connected { Some(st.ssid.clone()) } else { None };
        }
        // 发布“当前连接”给链路监视线程（SSID 或 BSSID 变了就算新的一次连接，重新计时等 DHCP）
        let key = (st.ssid.clone(), st.cur_bssid.clone().unwrap_or_default());
        if st.connected && key != self.conn_key {
            self.conn_key = key;
            self.conn_at = now_ms();
        }
        if let Ok(mut g) = self.cur_link.lock() {
            *g = if st.connected && st.fast {
                self.client
                    .as_ref()
                    .and_then(|c| c.iface_guid(st.cur_iface))
                    .map(|guid| CurLink { ssid: st.ssid.clone(), guid, connected_at: self.conn_at })
            } else {
                None
            };
        }

        let t_d = Instant::now();
        let dec = self.dec.decide(&st, &s, now_ms(), self.sh.is_paused());
        for l in &dec.logs {
            self.log(l);
        }
        if dec.pause_minutes > 0 {
            self.sh.paused_until.store(unix_now() + dec.pause_minutes * 60, std::sync::atomic::Ordering::Relaxed);
        }
        let switched = dec.connect.is_some();
        if let Some(plan) = dec.connect {
            // 已有明确的切换/回退目标：立刻发起连接，清掉待发扫描，绝不先发 WlanScan 抢占射频阻塞 WlanConnect
            self.sh.urgent_scan.store(false, std::sync::atomic::Ordering::Relaxed);
            self.sh.scan_asap.store(0, std::sync::atomic::Ordering::Relaxed);
            self.execute(&plan, t0);
        } else if self.native_ok {
            let t_s = Instant::now();
            self.start_scan_if_due(&s);
            ms_scan = t_s.elapsed().as_millis();
        }
        // 本轮耗时异常：说明 WLAN 服务 / 驱动在阻塞（常见于热点刚关、驱动在处理断线的时候）。这段时间引擎无法决策，
        // 即使链路监视已经判死也要等这一轮结束才能回落——把每一段的耗时写出来，才能知道是哪个调用卡住了。
        if t0.elapsed().as_millis() > 1500 {
            let slow = self.client.as_mut().map(|c| c.slow.drain(..).collect::<Vec<_>>()).unwrap_or_default();
            self.log(&format!(
                "本轮处理耗时 {} ms（启动扫描 {} / 读取状态 {} / 决策与执行 {}）——WLAN 服务或驱动响应慢，这段时间无法决策{}",
                t0.elapsed().as_millis(),
                ms_scan,
                ms_read,
                t_d.elapsed().as_millis(),
                if slow.is_empty() { String::new() } else { format!("；慢调用：{}", slow.join("，")) }
            ));
        } else if let Some(c) = self.client.as_mut() {
            c.slow.clear();
        }

        self.publish(&st, switched);
        if self.native_ok {
            // 稳定状态（连着、没在切换、没有在等更高优先级的网络出现、主窗口没开）降到 500 ms：事件（通知）依然立刻唤醒
            let calm = st.connected
                && !st.connecting
                && !self.dec.hunting()
                && self.dec.active_target().is_none()
                && !self.sh.main_open.load(std::sync::atomic::Ordering::Relaxed);
            if !st.connected && !st.connecting && self.dec.active_target().is_none() {
                50
            } else if calm {
                500
            } else {
                250
            }
        } else {
            (s.scan_interval_sec.max(3) * 1000) as u64
        }
    }

    fn execute(&mut self, plan: &Plan, t0: Instant) {
        // 从现在起 3 秒内旧连接掉线是我们自己造成的：链路监视不评估、不判死（否则会把刚离开的好网络写进退避）
        self.sh.switch_until.store(now_ms() + 3000, std::sync::atomic::Ordering::Relaxed);
        self.log(&format!(
            "切换：{} → {}（{}）",
            plan.from_label.as_deref().unwrap_or("(未连接)"),
            plan.to_label,
            plan.reason
        ));

        let mut ok = false;
        if self.native_ok {
            if let Some(c) = &self.client {
                let t_c = Instant::now();
                ok = c.connect(&plan.profile, plan.bssid.as_deref(), plan.iface);
                if t_c.elapsed().as_millis() > 500 {
                    self.log(&format!("WlanConnect 调用耗时 {} ms（WLAN 服务忙）", t_c.elapsed().as_millis()));
                }
            }
        }
        if !ok {
            ok = netsh::connect(&plan.profile, &plan.ssid); // 兜底（netsh 不能指定频段）
        }

        if ok {
            self.log(&format!(
                "连接请求已发出，从读取状态到发出请求用时 {} ms（之后是路由器握手时间）",
                t0.elapsed().as_millis()
            ));
        } else {
            self.log(&format!("系统没有接受连接 {} 的请求，2 分钟后重试", plan.to_label));
        }

        self.dec.connect_result(plan, ok, now_ms());
        if ok {
            if let Ok(mut t) = self.sh.last_switch_text.lock() {
                *t = format!(
                    "{}   {} → {}   （{}）",
                    short_stamp(),
                    plan.from_label.as_deref().unwrap_or("(未连接)"),
                    plan.to_label,
                    plan.reason
                );
            }
            self.host.on_switched(plan.from_label.as_deref(), &plan.to_label, &plan.reason);
        }
    }

    // ---------- 旧的联网检测（仅 netsh 兼容模式的降级路径；原生模式见 link.rs） ----------
    // 只用来决定“刚连上的网络能不能上网，不能就回退”。不做任何冷却：离开那个网络后不留记忆，
    // 它还在、还是最优，就会再次连接。
    fn spawn_internet_monitor(&self) {
        let no_net = self.dec.no_net_handle();
        let cur = self.cur_ssid.clone();
        let sh = self.sh.clone();
        let host = self.host.clone();
        let _ = std::thread::Builder::new().name("wifi-ping".into()).spawn(move || {
            let mut fail = 0;
            let mut last: Option<String> = None;
            let mut since = now_ms();
            loop {
                std::thread::sleep(Duration::from_secs(3));
                let (enabled, is_campus) = {
                    let s = sh.settings.lock().unwrap();
                    let cur_s = cur.lock().ok().and_then(|g| g.clone());
                    let ic = cur_s.as_deref().map_or(false, |x| s.campus_auth.matches_ssid(x));
                    (s.internet_check || ic, ic)
                };
                let ssid = cur.lock().ok().and_then(|g| g.clone());
                // 原生模式下由链路监视线程负责（硬件读数 + 绑定网卡的探测），这里只在 netsh 兼容模式下工作
                let native = sh.native_mode.load(std::sync::atomic::Ordering::Relaxed);
                let ssid = match (enabled && !native, ssid) {
                    (true, Some(s)) => s,
                    _ => {
                        fail = 0;
                        last = None;
                        continue;
                    }
                };
                // 刚连上（DHCP 还没完成、路由还没通）的 12 秒内不检测，避免把正在握手的热点误判成“无法上网”
                if last.as_deref() != Some(ssid.as_str()) {
                    last = Some(ssid.clone());
                    since = now_ms();
                    fail = 0;
                    continue;
                }
                if now_ms() - since < 12_000 {
                    continue;
                }
                if netsh::has_internet() {
                    fail = 0;
                    if let Ok(mut g) = no_net.lock() {
                        if g.as_deref() == Some(ssid.as_str()) {
                            *g = None;
                        }
                    }
                } else {
                    fail += 1;
                    if fail >= 3 {
                        fail = 0;
                        if is_campus {
                            sh.send_campus_auth(crate::campus_auth::AuthReq::Auto {
                                ssid: ssid.clone(),
                                if_index: 0,
                                reason: "检测到校园网需要认证".into(),
                            });
                            continue;
                        }
                        // 连续 3 次（约 9 秒）都不通才回退
                        let mut newly = false;
                        if let Ok(mut g) = no_net.lock() {
                            if g.as_deref() != Some(ssid.as_str()) {
                                *g = Some(ssid.clone());
                                newly = true;
                            }
                        }
                        if newly {
                            log_line(&host, &sh, &format!("{} 已连接但无法上网，回退到下一个可用网络", ssid));
                            sh.wake();
                        }
                    }
                }
            }
        });
    }

    // ---------- 发布给界面（限频：状态没变化时每 2 秒一次） ----------
    fn publish(&mut self, st: &WifiState, force: bool) {
        let paused = self.sh.is_paused();
        let target = self.dec.active_target();
        let connecting = st.connecting || target.is_some();
        // 指纹用哈希算，不分配字符串（这段每 250–500 ms 就跑一次，附近网络多时拼字符串会反复分配、释放）
        let sig = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (st.connected, &st.ssid, st.cur_band, st.signal, paused, st.location_denied, connecting).hash(&mut h);
            target.as_deref().unwrap_or("").hash(&mut h);
            for n in &st.nearby {
                n.ssid.hash(&mut h);
                n.signal.hash(&mut h);
            }
            h.finish()
        };
        let now = now_ms();
        if !force && sig == self.last_sig && now - self.last_pub_at < 2000 {
            return;
        }
        self.last_sig = sig;
        self.last_pub_at = now;

        let mut nearby = st.nearby.clone();
        nearby.sort_by(|a, b| b.signal.cmp(&a.signal));
        let mut profiles: Vec<String> = st.profiles.iter().cloned().collect();
        profiles.sort();

        let status = EngineStatus {
            connected: st.connected,
            ssid: if st.connected { Some(st.ssid.clone()) } else { None },
            signal: st.signal,
            cur_band: st.cur_band,
            cur_bssid: st.cur_bssid.clone(),
            location_denied: st.location_denied,
            paused,
            paused_until: self.sh.paused_until_opt(),
            connecting,
            target,
            message: if st.location_denied {
                Some("位置服务未开启".to_string())
            } else if st.nearby.is_empty() && !st.connected {
                Some("未扫描到任何网络".to_string())
            } else {
                None
            },
            native: self.native_ok,
            nearby,
            profiles,
        };
        if let Ok(mut g) = self.sh.status.lock() {
            *g = Some(status.clone());
        }
        self.host.on_status(&status);
    }
}
