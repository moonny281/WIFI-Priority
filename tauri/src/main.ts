import './styles.css';
import logoUrl from './assets/logo.png';
import { listen } from '@tauri-apps/api/event';
import {
  api, applyTheme, barsHtml, bandName, escapeHtml, fmtBytes, fmtDuration, fmtRate, level,
  type CampusAuthConfig, type CampusAuthStatus, type Info, type Nearby, type Settings, type Status, type Traffic,
} from './common';

// ====================== 页面骨架 ======================
const TEMPLATE = `
<div class="app">
  <aside class="nav">
    <div class="brand"><img src="${logoUrl}" alt="" /><span>WiFi 优先级</span></div>
    <div class="subtitle">自动切换到最优网络</div>
    <button class="nav-item active" data-page="overview">概览</button>
    <button class="nav-item" data-page="priority">优先级</button>
    <button class="nav-item" data-page="nearby">附近网络</button>
    <button class="nav-item" data-page="campus">校园网认证</button>
    <button class="nav-item" data-page="traffic">流量</button>
    <button class="nav-item" data-page="overlay">桌面悬浮框</button>
    <button class="nav-item" data-page="settings">设置</button>
    <button class="nav-item" data-page="log">日志</button>
    <div class="nav-foot"><div class="ver" id="version"></div><button id="btn-exit">退出程序</button></div>
  </aside>

  <main class="pages">
    <div class="err-bar hidden" id="err-bar">
      <span id="err-msg">部分数据加载失败，请重试</span>
      <button id="btn-retry-init">重试加载</button>
    </div>
    <!-- 概览 -->
    <section class="page active" id="page-overview">
      <h1>概览</h1>
      <div class="card row-card">
        <div class="grow">
          <div class="sub">当前连接</div>
          <div class="big" id="cur-ssid">检测中…</div>
          <div class="sub" id="cur-detail"></div>
          <button class="mt12 hidden" id="btn-location">打开“位置服务”设置</button>
        </div>
        <div id="cur-bars"></div>
      </div>
      <div class="card">
        <h2>自动切换</h2>
        <div class="sub mt8" id="state-text"></div>
        <div class="btns mt12">
          <button class="accent" id="btn-pause">暂停自动切换</button>
          <button id="btn-scan">立即扫描</button>
        </div>
      </div>
      <div class="card">
        <h2>最近一次切换</h2>
        <div class="sub mt8" id="last-switch">尚无切换记录</div>
      </div>
    </section>

    <!-- 优先级 -->
    <section class="page" id="page-priority">
      <h1 style="margin-bottom:4px">优先级</h1>
      <div class="sub" style="margin-bottom:14px">越靠上优先级越高：可拖动条目排序，也可点 ▲ ▼。网络名称需与 Windows 里保存的配置文件名一致。</div>
      <div class="card">
        <div class="form-grid">
          <div><label class="cap">网络名称 (SSID)</label><input type="text" id="new-ssid" spellcheck="false" /></div>
          <div><label class="cap">密码（仅该网络尚未保存时填写）</label><input type="password" id="new-pwd" /></div>
          <button class="accent" id="btn-add" style="padding:8px 16px">添加到列表</button>
        </div>
        <div class="sub hint" id="add-hint"></div>
      </div>
      <div class="list" id="pri-list"></div>
      <div class="sub empty" id="pri-empty">还没有网络，请在上方添加，或到“附近网络”里一键加入。</div>
    </section>

    <!-- 附近网络 -->
    <section class="page" id="page-nearby">
      <h1 style="margin-bottom:4px">附近网络</h1>
      <div class="sub" id="near-count" style="margin-bottom:14px"></div>
      <div class="list" id="near-list"></div>
    </section>

    <!-- 校园网认证 -->
    <section class="page" id="page-campus">
      <h1 style="margin-bottom:4px">校园网认证</h1>
      <div class="sub" style="margin-bottom:14px">指定一个校园网 WiFi，未认证或使用中途掉线时自动认证并定时重试；仅当更高优先级网络（如手机热点）出现时才自动切换。</div>

      <div class="card">
        <div style="display:flex;align-items:center;flex-wrap:wrap;gap:6px">
          <span class="pill" id="ca-pill">待机</span>
          <span class="sub" id="ca-status-text">尚未触发认证</span>
        </div>
        <div class="btns mt12">
          <button class="accent" id="btn-ca-capture">内置登录并抓取凭证</button>
          <button id="btn-ca-test">立即测试认证</button>
          <button id="btn-ca-test-vis">可视化测试（弹窗观察）</button>
          <button id="btn-ca-portal">打开认证页</button>
        </div>
        <div class="sub hint">推荐使用“内置登录并抓取凭证”：在弹出的窗口里登录一次校园网，软件会自动记录账号、密码（DPAPI 加密保存）、表单选择器与 HTTP 登录请求模板。</div>
      </div>

      <div class="card">
        <label class="switch"><input type="checkbox" data-campus="Enabled" /><span>启用校园网自动认证（掉线自动重连，失败持续重试不回落低优先级）</span></label>
        <div class="mt14">
          <label class="cap">指定校园网 WiFi 名称 (SSID)</label>
          <div class="ssid-row">
            <input type="text" id="ca-ssid" data-campus="Ssid" placeholder="输入校园网名称，或从右侧选择" spellcheck="false" />
            <select id="ca-ssid-pick" style="width:190px"><option value="">从已知网络选择…</option></select>
          </div>
        </div>
        <div class="mt12">
          <label class="cap">认证页面链接（固定认证页 URL；留空则自动探测重定向地址）</label>
          <input type="text" id="ca-portal-url" data-campus="PortalUrl" placeholder="例如 http://10.0.0.1/ 或 http://login.school.edu.cn/" spellcheck="false" />
        </div>
        <div class="grid2 mt12">
          <div>
            <label class="cap">账号</label>
            <input type="text" data-campus="Username" placeholder="学号 / 校园网账号" spellcheck="false" />
          </div>
          <div>
            <label class="cap">密码（本地 DPAPI 加密存储）</label>
            <input type="password" data-campus="Password" placeholder="校园网密码" />
          </div>
        </div>
        <div class="grid2 mt12">
          <div>
            <label class="cap">运营商关键词（可选，如 移动 / 电信 / 联通）</label>
            <input type="text" data-campus="Isp" placeholder="留空表示不选择运营商" spellcheck="false" />
          </div>
          <div>
            <label class="cap">认证失败/掉线后重试间隔（秒，5–300）</label>
            <input type="number" min="5" max="300" data-campus="RetryIntervalSec" style="width:100%;text-align:left" />
          </div>
        </div>
        <div class="mt14" style="margin-bottom:8px">认证方式</div>
        <div class="seg" data-campus-seg="Mode">
          <button data-value="WebView">自动填表（WebView2，通用推荐）</button>
          <button data-value="Http">HTTP 直连（极速、零 WebView）</button>
        </div>
        <div class="sub hint" id="ca-mode-hint"></div>
      </div>

      <div class="card">
        <details class="fold" id="ca-adv">
          <summary>高级与抓取参数（表单选择器 / HTTP 直连模板）</summary>
          <div class="sub" style="margin-bottom:10px">使用“内置登录并抓取凭证”后会自动填充以下参数；HTTP 模板支持占位符 <code>{{user}}</code>、<code>{{pass}}</code>、<code>{{user_url}}</code>、<code>{{pass_url}}</code>、<code>{{ip}}</code>、<code>{{mac}}</code>。</div>
          <div class="grid2">
            <div><label class="cap">账号框 CSS 选择器</label><input type="text" data-campus="UserSelector" placeholder="自动识别或抓取填充" spellcheck="false" /></div>
            <div><label class="cap">密码框 CSS 选择器</label><input type="text" data-campus="PassSelector" placeholder="自动识别或抓取填充" spellcheck="false" /></div>
          </div>
          <div class="mt12">
            <label class="cap">登录按钮 CSS 选择器</label>
            <input type="text" data-campus="SubmitSelector" placeholder="自动识别或抓取填充" spellcheck="false" />
          </div>
          <div class="grid2 mt14">
            <div>
              <label class="cap">HTTP 请求方式</label>
              <div class="seg" data-campus-seg="HttpMethod">
                <button data-value="POST">POST</button>
                <button data-value="GET">GET</button>
              </div>
            </div>
            <div>
              <label class="cap">Content-Type</label>
              <input type="text" data-campus="HttpContentType" placeholder="application/x-www-form-urlencoded" spellcheck="false" />
            </div>
          </div>
          <div class="mt12">
            <label class="cap">HTTP 认证接口 URL</label>
            <input type="text" data-campus="HttpUrl" placeholder="例如 http://10.0.0.1/drcom/login?..." spellcheck="false" />
          </div>
          <div class="mt12">
            <label class="cap">HTTP 请求体模板（POST 时发送）</label>
            <textarea data-campus="HttpBody" placeholder="例如 DDDDD={{user_url}}&upass={{pass_url}}&0MKKey=123456"></textarea>
          </div>
          <div class="grid2 mt12">
            <div>
              <label class="cap">额外请求头（每行 Key: Value）</label>
              <textarea data-campus="HttpHeaders" placeholder="可选，例如 Referer: http://10.0.0.1/"></textarea>
            </div>
            <div>
              <label class="cap">响应成功关键字（可选）</label>
              <input type="text" data-campus="HttpSuccessKeyword" placeholder="留空则直接复测公网连通性" spellcheck="false" />
            </div>
          </div>
        </details>
      </div>
    </section>

    <!-- 桌面悬浮框 -->
    <section class="page" id="page-overlay">
      <h1 style="margin-bottom:4px">桌面悬浮框</h1>
      <div class="sub" style="margin-bottom:14px">在桌面上显示当前连接的 WiFi。直接用鼠标拖动即可移动位置；托盘图标的右键菜单里也能开关、锁定、吸附。</div>
      <div class="card">
        <label class="switch"><input type="checkbox" data-setting="OverlayEnabled" /><span>显示桌面悬浮框</span></label>
        <label class="switch"><input type="checkbox" data-setting="OverlayShowSignal" /><span>显示信号强度</span></label>
        <label class="switch"><input type="checkbox" data-setting="OverlayNative" /><span>原生悬浮框（不使用 WebView2，后台内存占用低很多，推荐；关闭则使用网页版悬浮框）</span></label>
        <label class="switch"><input type="checkbox" data-setting="OverlayShowTraffic" /><span>显示实时流量：↓↑ 速度，以及 本次连接 / 该网络今日 / 该网络累计 用量</span></label>
        <label class="switch"><input type="checkbox" data-setting="OverlayLocked" /><span>锁定位置并鼠标穿透（悬浮框不再响应点击，需在此处或托盘菜单解锁）</span></label>
      </div>
      <div class="card">
        <h2>显示层级</h2>
        <div class="sub mt8" style="margin-bottom:12px">悬浮在所有窗口之上：任何窗口都盖不住它；只显示在桌面：被其他窗口盖住，回到桌面时才看得到。</div>
        <div class="seg" data-setting="OverlayLayer">
          <button data-value="Top">悬浮在所有窗口之上</button><button data-value="Desktop">只显示在桌面</button>
        </div>
      </div>
      <div class="card">
        <div class="slider-head"><span>透明度</span><span class="sub" id="ov-opacity-text"></span></div>
        <input type="range" min="0.3" max="1" step="0.01" data-setting="OverlayOpacity" />
        <div class="slider-head mt16"><span>大小</span><span class="sub" id="ov-scale-text"></span></div>
        <input type="range" min="0.8" max="1.6" step="0.01" data-setting="OverlayScale" />
      </div>
      <div class="card">
        <h2>位置</h2>
        <div class="sub mt8" style="margin-bottom:12px">拖动悬浮框可自由摆放；也可以一键吸附到屏幕角落。</div>
        <div class="btns">
          <button data-anchor="TopLeft">左上角</button><button data-anchor="TopRight">右上角</button>
          <button data-anchor="BottomLeft">左下角</button><button data-anchor="BottomRight">右下角</button>
          <button id="btn-ov-reset">恢复默认外观</button>
        </div>
      </div>
    </section>

    <!-- 设置 -->
    <section class="page" id="page-settings">
      <h1>设置</h1>
      <div class="card">
        <h2>启动与外观</h2>
        <label class="switch mt12"><input type="checkbox" id="sw-autostart" /><span>开机自启（任务计划，最高权限，登录后后台常驻）</span></label>
        <div class="sub" id="autostart-hint" style="margin:4px 0 0 52px">首次开启需要确认一次管理员授权（UAC）。若移动了 exe 的位置，请关闭后重新开启。</div>
        <div class="mt16" style="margin-bottom:8px">主题</div>
        <div class="seg" data-setting="Theme">
          <button data-value="System">跟随系统</button><button data-value="Light">云母白</button><button data-value="Dark">墨夜</button>
        </div>
      </div>

      <div class="card">
        <h2>频段偏好（5G / 2.4G）</h2>
        <div class="sub mt8">同一个 WiFi 常同时开放 2.4G 和 5G：5G 更快但穿墙差。这里决定遇到多个频段时怎么选。</div>
        <div class="mt14" style="margin-bottom:8px">频段策略</div>
        <div class="seg" data-setting="BandPolicy">
          <button data-value="Global">全局偏好频段优先</button><button data-value="Same">仅同一网络内</button><button data-value="Off">不区分频段</button>
        </div>
        <div class="mt14" style="margin-bottom:8px">优先频段</div>
        <div class="seg" data-setting="PreferBand">
          <button data-value="5G">5G 优先（6G &gt; 5G &gt; 2.4G）</button><button data-value="2.4G">2.4G 优先</button>
        </div>
        <div class="sub hint" id="band-hint"></div>
      </div>

      <div class="card">
        <h2>切换策略</h2>
        <div class="sub mt8" style="margin-bottom:10px">信号强度是 Windows 报告的百分比（约等于 2 × (dBm + 100)，60% ≈ −70 dBm，40% ≈ −80 dBm）。</div>
        <div class="setting"><span>主动扫描间隔（秒，0 = 连续扫描，最快）</span><input type="number" min="0" max="600" data-setting="ScanIntervalSec" /></div>
        <div class="setting"><span>等待更高优先级网络（如热点）出现时的扫描间隔（毫秒，越小热点一开越快连上；0 = 不加速）</span><input type="number" min="0" max="10000" data-setting="HuntScanMs" /></div>
        <div class="setting"><span>切换到更高优先级所需的信号 ≥ (%)</span><input type="number" min="10" max="100" data-setting="UpThreshold" /></div>
        <div class="setting"><span>最低连接信号 (%)：目标网络信号达不到它就不去连（0 = 不限制）</span><input type="number" min="0" max="100" data-setting="MinConnectSignal" /></div>
        <div class="setting"><span>当前网络信号低于 (%) 视为过弱/消失，回落到次优先级</span><input type="number" min="0" max="95" data-setting="DownThreshold" /></div>
        <div class="setting"><span>确认时间（毫秒，候选保持最优这么久才切换，0 = 立即）</span><input type="number" min="0" max="10000" data-setting="ConfirmMs" /></div>
        <div class="setting"><span>两次“升级”切换的最短间隔（秒；信号丢失时的回落不受限制）</span><input type="number" min="0" max="3600" data-setting="CooldownSec" /></div>
        <div class="setting"><span>检测到手动换网后暂停自动切换（分钟，0 = 不暂停）</span><input type="number" min="0" max="1440" data-setting="ManualPauseMinutes" /></div>
        <label class="switch mt16"><input type="checkbox" data-setting="TakeoverUnlisted" /><span>当前连接的网络不在优先级列表里时，也自动切到列表中的网络</span></label>
        <label class="switch"><input type="checkbox" data-setting="InternetCheck" /><span>联网检测：网卡硬件链路 + 网关 + 公网分层检测，当前网络用不了时秒级回落到下一个网络</span></label>
        <div class="setting"><span>联网检测：入站流量停滞多久算“怀疑”并发起网关探测（毫秒）</span><input type="number" min="500" max="10000" data-setting="StallMs" /></div>
        <div class="setting"><span>联网检测：网络健康时，公网探测的间隔（秒）</span><input type="number" min="2" max="120" data-setting="WanIntervalSec" /></div>
        <div class="setting"><span>联网检测：刚连上后等待 DHCP/网关就绪的上限（毫秒）</span><input type="number" min="2000" max="30000" data-setting="IpWaitMs" /></div>
        <label class="switch"><input type="checkbox" data-setting="StaleFilter" /><span>忽略已经消失的网络：Windows 会把关掉的热点在缓存里留一阵子，开启后不再去连它（推荐）</span></label>
        <label class="switch"><input type="checkbox" data-setting="Notify" /><span>切换时弹出系统通知</span></label>
      </div>
    </section>

    <!-- 流量 -->
    <section class="page" id="page-traffic">
      <div class="page-head"><h1>流量</h1><button id="btn-traffic-reset">清零全部统计</button></div>
      <div class="sub" style="margin-bottom:14px">数据来自 WiFi 网卡驱动的硬件计数器，按“网络”和“连接”区分：一次连接 = 连上某个网络到断开 / 换网。</div>
      <div class="card" id="traf-now"></div>
      <div class="card"><h2>按网络</h2><div class="mt8" id="traf-nets"></div></div>
      <div class="card"><h2>按连接（最近 30 次）</h2><div class="mt8" id="traf-sess"></div></div>
    </section>

    <!-- 日志 -->
    <section class="page flex" id="page-log">
      <div class="page-head"><h1>日志</h1><button id="btn-clear-log">清空</button></div>
      <div class="card log" id="log-box"></div>
    </section>
  </main>
</div>
<div class="toast" id="toast" role="status" aria-live="polite"></div>`;

// ====================== 状态 ======================
const $ = <T extends HTMLElement>(sel: string): T => document.querySelector(sel) as T;

let settings: Settings | null = null;
let info: Info | null = null;
let status: Status | null = null;
let lastSwitch = '尚无切换记录';
let campusStatus: CampusAuthStatus = { state: 'idle', message: '尚未触发认证', lastAt: 0, retryCount: 0 };
let dragging = false;
let activePage = 'overview';
let lastTrafficHtml = '';
let toastTimer: number | null = null;

function showToast(msg: string): void {
  const el = $('#toast');
  if (!el) return;
  el.textContent = msg;
  el.classList.add('show');
  if (toastTimer !== null) window.clearTimeout(toastTimer);
  toastTimer = window.setTimeout(() => {
    el.classList.remove('show');
    toastTimer = null;
  }, 1800);
}

// ====================== 列表的“原地更新” ======================
// 不用整块重绘：重绘会让正在按下的按钮失效（点击丢失）、拖拽被打断。
function syncList<T>(
  container: HTMLElement,
  items: T[],
  key: (t: T) => string,
  create: (t: T) => HTMLElement,
  update: (el: HTMLElement, t: T) => void,
): void {
  const existing = new Map<string, HTMLElement>();
  Array.from(container.children).forEach((c) => existing.set((c as HTMLElement).dataset.key ?? '', c as HTMLElement));
  let prev: Element | null = null;
  for (const it of items) {
    const k = key(it);
    let el = existing.get(k);
    if (!el) {
      el = create(it);
      el.dataset.key = k;
    } else {
      existing.delete(k);
    }
    update(el, it);
    const next: Element | null = prev ? prev.nextElementSibling : container.firstElementChild;
    if (el !== next) container.insertBefore(el, next);
    prev = el;
  }
  existing.forEach((el) => el.remove());
}

function setText(el: Element | null, text: string): void {
  if (el && el.textContent !== text) el.textContent = text;
}

function setBars(el: Element | null, signal: number): void {
  if (!el) return;
  const html = barsHtml(signal);
  if (el.innerHTML !== html) el.innerHTML = html;
}

// ====================== 渲染 ======================
function hasProfile(ssid: string): boolean {
  if (!status) return false;
  return status.profiles.includes(ssid) || status.nearby.some((n) => n.ssid === ssid && !!n.profile);
}

function renderOverview(): void {
  const st = status;
  const ssidEl = $('#cur-ssid');
  if (!st) {
    setText(ssidEl, '检测中…');
    return;
  }
  setText(ssidEl, st.locationDenied ? '需要开启位置服务' : st.connected ? (st.ssid ?? '') : '未连接');
  const band = st.curBand > 0 ? ` · ${bandName(st.curBand)} 频段` : '';
  setText(
    $('#cur-detail'),
    st.locationDenied
      ? 'Windows 需要你授权“位置服务”才允许程序读取周围的 WiFi。'
      : st.connected
        ? `信号强度 ${st.signal}%${band}`
        : (st.message ?? '当前没有连接到任何 WiFi'),
  );
  $('#btn-location').classList.toggle('hidden', !st.locationDenied);
  const bars = $('#cur-bars');
  const html = `<span class="bars xl lv${st.connected && !st.locationDenied ? level(st.signal) : 0}"><i></i><i></i><i></i><i></i></span>`;
  if (bars.innerHTML !== html) bars.innerHTML = html;

  if (!settings) return;
  const scan = settings.ScanIntervalSec <= 0 ? '连续扫描' : `每 ${settings.ScanIntervalSec} 秒扫描一次`;
  const mode = st.native ? '原生 WLAN 事件驱动' : 'netsh 兼容模式（较慢）';
  let text: string;
  if (st.locationDenied) text = '位置服务未开启，暂时无法扫描周围的 WiFi。';
  else if (st.paused) {
    text = st.pausedUntil
      ? `自动切换已暂停，将在 ${new Date(st.pausedUntil * 1000).toLocaleTimeString('zh-CN', { hour: '2-digit', minute: '2-digit' })} 自动恢复。`
      : '自动切换已暂停（手动）。';
  } else {
    text = `自动切换运行中（${mode}，${scan}）。` + (settings.Priorities.length === 0 ? ' 还没有设置优先级列表，请先到“优先级”页添加网络。' : '');
  }
  setText($('#state-text'), text);
  setText($('#btn-pause'), st.paused ? '恢复自动切换' : '暂停自动切换');
  setText($('#last-switch'), lastSwitch);
}

function priorityStatus(ssid: string): { text: string; signal: number } {
  const st = status;
  if (!st) return { text: '', signal: 0 };
  const n = st.nearby.find((x) => x.ssid === ssid);
  const isCur = st.connected && st.ssid === ssid;
  let text = isCur
    ? '当前连接' + (st.curBand > 0 ? ' · ' + bandName(st.curBand) : '')
    : n
      ? '可见' + (n.bandTags ? ' · ' + n.bandTags : '')
      : '不可见';
  if (!isCur && !hasProfile(ssid)) text += ' · 未保存配置';
  return { text, signal: n ? n.signal : 0 };
}

function renderPriority(): void {
  const cur = settings;
  if (dragging || !cur) return;
  const list = $('#pri-list');
  syncList(
    list,
    cur.Priorities,
    (s) => s,
    (s) => {
      const el = document.createElement('div');
      el.className = 'row';
      el.draggable = true;
      el.innerHTML = `<span class="rank"></span><span class="name"></span><span class="meta st"></span>
        <span class="bs"></span>
        <span><button class="ghost" data-act="up">▲</button><button class="ghost" data-act="down">▼</button><button class="ghost" data-act="del">✕</button></span>`;
      (el.querySelector('.name') as HTMLElement).textContent = s;
      return el;
    },
    (el, s) => {
      const i = cur.Priorities.indexOf(s);
      const p = priorityStatus(s);
      setText(el.querySelector('.rank'), String(i + 1));
      setText(el.querySelector('.st'), p.text);
      setBars(el.querySelector('.bs'), p.signal);
    },
  );
  $('#pri-empty').classList.toggle('hidden', cur.Priorities.length > 0);
}

function renderNearby(): void {
  const cur = settings;
  if (!cur) return;
  const list = $('#near-list');
  const items: Nearby[] = status ? status.nearby : [];
  syncList(
    list,
    items,
    (n) => n.ssid,
    (n) => {
      const el = document.createElement('div');
      el.className = 'row';
      el.innerHTML = `<span class="name"></span><span class="meta bands"></span><span class="meta saved"></span>
        <span class="bs"></span><span class="pct"></span><button data-act="join"></button>`;
      (el.querySelector('.name') as HTMLElement).textContent = n.ssid;
      (el.querySelector('button') as HTMLElement).dataset.ssid = n.ssid;
      return el;
    },
    (el, n) => {
      const st = status as Status;
      const inList = cur.Priorities.includes(n.ssid);
      setText(el.querySelector('.bands'), n.bands);
      setText(el.querySelector('.saved'), st.connected && st.ssid === n.ssid ? '已连接' : hasProfile(n.ssid) ? '已保存' : '未保存');
      setBars(el.querySelector('.bs'), n.signal);
      setText(el.querySelector('.pct'), `${n.signal}%`);
      const btn = el.querySelector('button') as HTMLButtonElement;
      setText(btn, inList ? '已在列表' : '加入优先级');
      btn.disabled = inList;
    },
  );
  setText($('#near-count'), `共发现 ${items.length} 个网络（实时刷新）`);
}

function bandHint(): string {
  if (!settings) return '';
  const pref = settings.PreferBand === '2.4G' ? '2.4G' : '5G（含 6G）';
  const other = settings.PreferBand === '2.4G' ? '其它频段' : '2.4G ';
  if (settings.BandPolicy === 'Off') return '不区分频段：只按优先级列表顺序，同名的双频网络由 Windows 自己选频段。';
  if (settings.BandPolicy === 'Global') return `全局：只要有可用的 ${pref} 网络，就优先于所有${other}网络，再按列表顺序。例如列表里靠后的 5G 网络会排在靠前的 2.4G 网络前面——所以当前连着靠后的 5G 网络时，列表靠前的 2.4G 网络出现也不会切换过去。`;
  return `仅同一网络内（推荐）：列表顺序绝对优先，更高优先级的网络出现就切换；同一个 WiFi 同时有多个频段时，优先连 ${pref}。`;
}

/** 把 settings 同步到所有带 data-setting 的控件上。 */

function renderCampusAuthStatus(): void {
  const pill = $('#ca-pill');
  const txt = $('#ca-status-text');
  if (!pill || !txt) return;
  const st = campusStatus;
  const map: Record<string, [string, string]> = {
    idle: ['待机', ''],
    authenticating: ['认证中', 'run'],
    capturing: ['抓取中', 'run'],
    ok: ['已就绪', 'ok'],
    failed: ['重试中', 'bad'],
  };
  const [label, cls] = map[st.state] ?? ['待机', ''];
  pill.textContent = label;
  pill.className = cls ? `pill ${cls}` : 'pill';
  const ts = st.lastAt > 0 ? `（${fmtTime(st.lastAt)}）` : '';
  setText(txt, `${st.message}${ts}`);
}

function refreshCampusSsidPicker(): void {
  const sel = $<HTMLSelectElement>('#ca-ssid-pick');
  if (!sel || !settings) return;
  const set = new Set<string>();
  if (status?.connected && status.ssid) set.add(status.ssid);
  settings.Priorities.forEach((s) => set.add(s));
  status?.nearby.forEach((n) => set.add(n.ssid));
  const list = Array.from(set);
  const curOpts = Array.from(sel.options).slice(1).map((o) => o.value);
  if (curOpts.length === list.length && curOpts.every((v, i) => v === list[i])) return;
  sel.innerHTML = '<option value="">从已知网络选择…</option>' + list.map((s) => `<option value="${escapeHtml(s)}">${escapeHtml(s)}</option>`).join('');
}

function syncCampusUi(): void {
  const c = settings?.CampusAuth;
  if (!c) return;
  document.querySelectorAll<HTMLElement>('[data-campus]').forEach((el) => {
    const key = el.dataset.campus as keyof CampusAuthConfig;
    const val = c[key];
    if (el instanceof HTMLInputElement) {
      if (el.type === 'checkbox') el.checked = Boolean(val);
      else if (document.activeElement !== el) el.value = String(val ?? '');
    } else if (el instanceof HTMLTextAreaElement) {
      if (document.activeElement !== el) el.value = String(val ?? '');
    }
  });
  document.querySelectorAll<HTMLElement>('[data-campus-seg]').forEach((seg) => {
    const key = seg.dataset.campusSeg as keyof CampusAuthConfig;
    const val = String(c[key] ?? '');
    seg.querySelectorAll<HTMLButtonElement>('button').forEach((b) => b.classList.toggle('on', b.dataset.value === val));
  });
  setText(
    $('#ca-mode-hint'),
    c.Mode === 'Http'
      ? '仅 HTTP 直连：直接向认证接口发包，毫秒级完成、零 WebView 占用；请先点击上方“内置登录并抓取凭证”或在下方填写接口参数。'
      : '智能极速（推荐）：已抓取或自动学到认证接口时优先走毫秒级 HTTP 极速直连；若直连失效或首次登录则自动回退 WebView2 自动填表并自动学习接口。',
  );
  if (c.Mode === 'Http' && !c.HttpUrl) {
    const adv = $<HTMLDetailsElement>('#ca-adv');
    if (adv) adv.open = true;
  }
}

async function patchCampus(p: Partial<CampusAuthConfig>): Promise<void> {
  try {
    settings = await api.updateSettings({ CampusAuth: p });
    syncSettingsUi();
    campusStatus = await api.getCampusAuthStatus();
    renderCampusAuthStatus();
    renderActivePage();
  } catch (err) {
    showToast('保存校园网配置失败：' + String(err));
  }
}

function syncSettingsUi(): void {
  const cur = settings;
  if (!cur) return;
  document.querySelectorAll<HTMLElement>('[data-setting]').forEach((el) => {
    const key = el.dataset.setting as keyof Settings;
    const val = cur[key];
    if (el instanceof HTMLInputElement) {
      if (el.type === 'checkbox') el.checked = Boolean(val);
      else if (document.activeElement !== el) el.value = String(val);
      if (el.type === 'range') {
        const min = Number(el.min), max = Number(el.max);
        el.style.setProperty('--p', `${((Number(val) - min) / (max - min)) * 100}%`);
      }
    } else if (el.classList.contains('seg')) {
      el.querySelectorAll<HTMLButtonElement>('button').forEach((b) => b.classList.toggle('on', b.dataset.value === String(val)));
    }
  });
  setText($('#ov-opacity-text'), `${Math.round(cur.OverlayOpacity * 100)}%`);
  setText($('#ov-scale-text'), `${Math.round(cur.OverlayScale * 100)}%`);
  setText($('#band-hint'), bandHint());
  syncCampusUi();
  applyTheme(cur.Theme);
}

let rafId: number | null = null;
function scheduleRender(): void {
  if (rafId !== null) return;
  rafId = window.requestAnimationFrame(() => {
    rafId = null;
    renderActivePage();
  });
}

function renderActivePage(): void {
  if (activePage === 'overview') renderOverview();
  else if (activePage === 'priority') renderPriority();
  else if (activePage === 'nearby') renderNearby();
  else if (activePage === 'campus') {
    refreshCampusSsidPicker();
    renderCampusAuthStatus();
  }
}

function renderAll(): void {
  renderOverview();
  renderPriority();
  renderNearby();
  refreshCampusSsidPicker();
  renderCampusAuthStatus();
}

async function patch(p: Partial<Settings>): Promise<void> {
  try {
    settings = await api.updateSettings(p);
    syncSettingsUi();
    renderActivePage();
  } catch (err) {
    showToast('保存设置失败：' + String(err));
  }
}

// ====================== 事件 ======================
function wire(): void {
  // 导航（切换页面时按需立即渲染，避免隐藏页无效重绘）
  document.querySelectorAll<HTMLButtonElement>('.nav-item').forEach((b) =>
    b.addEventListener('click', () => {
      const target = b.dataset.page ?? 'overview';
      if (target === activePage) return;
      activePage = target;
      document.querySelectorAll('.nav-item').forEach((x) => x.classList.toggle('active', x === b));
      document.querySelectorAll('.page').forEach((p) => p.classList.toggle('active', p.id === `page-${target}`));
      renderActivePage();
      if (target === 'traffic') void refreshTrafficPage();
      if (target === 'log') {
        window.requestAnimationFrame(() => {
          const box = $('#log-box');
          if (box) box.scrollTop = box.scrollHeight;
        });
      }
    }),
  );
  $('#btn-exit').addEventListener('click', () => void api.exitApp());
  $('#btn-retry-init').addEventListener('click', () => void loadCoreState());

  // 概览
  $('#btn-location').addEventListener('click', () => void api.openLocationSettings());
  $('#btn-scan').addEventListener('click', async () => {
    const btn = $<HTMLButtonElement>('#btn-scan');
    btn.disabled = true;
    try {
      await api.scanNow();
      showToast('已触发立即扫描');
    } catch (err) {
      showToast('扫描失败：' + String(err));
    } finally {
      window.setTimeout(() => { btn.disabled = false; }, 300);
    }
  });
  $('#btn-pause').addEventListener('click', async () => {
    try {
      const next = !(status?.paused ?? false);
      await api.setPaused(next);
      showToast(next ? '已暂停自动切换' : '已恢复自动切换');
    } catch (err) {
      showToast('操作失败：' + String(err));
    }
  });

  // 带 data-setting 的通用控件
  document.addEventListener('change', (e) => {
    const t = e.target;
    if (!(t instanceof HTMLInputElement)) return;
    const key = t.dataset.setting;
    if (!key || t.type === 'range') return;
    const value: unknown = t.type === 'checkbox' ? t.checked : t.type === 'number' ? Number(t.value) : t.value;
    void patch({ [key]: value } as Partial<Settings>);
  });
  let rangeTimer: number | null = null;
  document.addEventListener('input', (e) => {
    const t = e.target;
    if (!(t instanceof HTMLInputElement) || t.type !== 'range' || !t.dataset.setting) return;
    const key = t.dataset.setting;
    const value = Number(t.value);
    t.style.setProperty('--p', `${((value - Number(t.min)) / (Number(t.max) - Number(t.min))) * 100}%`);
    if (rangeTimer !== null) window.clearTimeout(rangeTimer);
    rangeTimer = window.setTimeout(() => void patch({ [key]: value } as Partial<Settings>), 60);
  });
  document.addEventListener('click', (e) => {
    const t = e.target as HTMLElement;
    const seg = t.closest<HTMLElement>('.seg[data-setting]');
    const btn = t.closest<HTMLButtonElement>('.seg button[data-value]');
    if (seg && btn) void patch({ [seg.dataset.setting as string]: btn.dataset.value } as Partial<Settings>);
    const anchor = t.closest<HTMLButtonElement>('button[data-anchor]');
    if (anchor) void patch({ OverlayEnabled: true, OverlayAnchor: anchor.dataset.anchor });
  });
  $('#btn-ov-reset').addEventListener('click', () =>
    void patch({ OverlayOpacity: 0.95, OverlayScale: 1.0, OverlayAnchor: 'TopRight', OverlayLocked: false }),
  );

  // 开机自启
  const sw = $<HTMLInputElement>('#sw-autostart');
  sw.addEventListener('change', async () => {
    const want = sw.checked;
    sw.disabled = true;
    $('#autostart-hint').textContent = '正在请求管理员授权…';
    try {
      const r = await api.autostartSet(want);
      sw.checked = r.enabled;
      $('#autostart-hint').textContent = r.ok
        ? want ? '已创建开机自启任务：登录后自动以最高权限在后台运行。' : '已移除开机自启任务。'
        : '操作未完成（可能取消了管理员授权）。';
    } finally {
      sw.disabled = false;
    }
  });

  // 优先级：添加
  const hint = (t: string) => setText($('#add-hint'), t);
  $('#btn-add').addEventListener('click', async () => {
    const ssid = $<HTMLInputElement>('#new-ssid').value.trim();
    const pwd = $<HTMLInputElement>('#new-pwd').value;
    if (!ssid) return hint('请先输入网络名称。');
    const cur = settings;
    if (!cur) return;
    if (cur.Priorities.includes(ssid)) return hint('该网络已在列表中。');
    if (pwd) {
      hint('正在保存网络配置…');
      try {
        await api.addProfile(ssid, pwd);
      } catch (err) {
        return hint(String(err));
      }
    }
    await patch({ Priorities: [...(settings?.Priorities ?? cur.Priorities), ssid] });
    $<HTMLInputElement>('#new-ssid').value = '';
    $<HTMLInputElement>('#new-pwd').value = '';
    hint(pwd ? '已保存并加入优先级列表。' : '已加入优先级列表。');
  });

  // 优先级：上移 / 下移 / 删除
  $('#pri-list').addEventListener('click', (e) => {
    const btn = (e.target as HTMLElement).closest<HTMLButtonElement>('button[data-act]');
    const row = (e.target as HTMLElement).closest<HTMLElement>('.row');
    if (!btn || !row) return;
    const ssid = row.dataset.key ?? '';
    if (!settings) return;
    const arr = [...settings.Priorities];
    const i = arr.indexOf(ssid);
    if (i < 0) return;
    if (btn.dataset.act === 'up' && i > 0) [arr[i - 1], arr[i]] = [arr[i], arr[i - 1]];
    else if (btn.dataset.act === 'down' && i < arr.length - 1) [arr[i + 1], arr[i]] = [arr[i], arr[i + 1]];
    else if (btn.dataset.act === 'del') arr.splice(i, 1);
    else return;
    void patch({ Priorities: arr });
  });

  // 优先级：拖拽排序
  const pri = $('#pri-list');
  let dragKey = '';
  pri.addEventListener('dragstart', (e) => {
    const row = (e.target as HTMLElement).closest<HTMLElement>('.row');
    if (!row) return;
    dragging = true;
    dragKey = row.dataset.key ?? '';
    row.classList.add('dragging');
    e.dataTransfer?.setData('text/plain', dragKey);
    if (e.dataTransfer) e.dataTransfer.effectAllowed = 'move';
  });
  pri.addEventListener('dragover', (e) => {
    e.preventDefault();
    pri.querySelectorAll('.row.drop').forEach((r) => r.classList.remove('drop'));
    (e.target as HTMLElement).closest<HTMLElement>('.row')?.classList.add('drop');
  });
  pri.addEventListener('drop', (e) => {
    e.preventDefault();
    if (!settings) return;
    const target = (e.target as HTMLElement).closest<HTMLElement>('.row');
    const arr = [...settings.Priorities];
    const from = arr.indexOf(dragKey);
    const to = target ? arr.indexOf(target.dataset.key ?? '') : arr.length - 1;
    if (from >= 0 && to >= 0 && from !== to) {
      const [moved] = arr.splice(from, 1);
      arr.splice(to, 0, moved);
      void patch({ Priorities: arr });
    }
  });
  pri.addEventListener('dragend', () => {
    dragging = false;
    pri.querySelectorAll('.row').forEach((r) => r.classList.remove('drop', 'dragging'));
    renderPriority();
  });

  // 附近网络：加入
  $('#near-list').addEventListener('click', (e) => {
    const btn = (e.target as HTMLElement).closest<HTMLButtonElement>('button[data-act="join"]');
    const ssid = btn?.dataset.ssid;
    if (!ssid || btn?.disabled) return;
    if (!settings) return;
    if (hasProfile(ssid)) {
      void patch({ Priorities: [...settings.Priorities, ssid] });
      showToast(`已将 ${ssid} 加入优先级`);
    } else {
      // 没有保存过密码：跳到“优先级”页，让用户输入密码
      document.querySelector<HTMLButtonElement>('.nav-item[data-page="priority"]')?.click();
      $<HTMLInputElement>('#new-ssid').value = ssid;
      $<HTMLInputElement>('#new-pwd').value = '';
      hint('这个网络还没有保存过配置，请输入密码后点“添加到列表”（仅支持 WPA2 个人版）。');
      $<HTMLInputElement>('#new-pwd').focus();
    }
  });


  // 校园网认证控件
  document.addEventListener('change', (e) => {
    const t = e.target;
    if (!(t instanceof HTMLInputElement || t instanceof HTMLTextAreaElement)) return;
    const key = t.dataset.campus as keyof CampusAuthConfig | undefined;
    if (!key) return;
    const value: unknown = t instanceof HTMLInputElement && t.type === 'checkbox'
      ? t.checked
      : t instanceof HTMLInputElement && t.type === 'number'
        ? Number(t.value)
        : t.value;
    void patchCampus({ [key]: value } as Partial<CampusAuthConfig>);
  });
  document.addEventListener('click', (e) => {
    const t = e.target as HTMLElement;
    const cseg = t.closest<HTMLElement>('.seg[data-campus-seg]');
    const cbtn = t.closest<HTMLButtonElement>('.seg button[data-value]');
    if (cseg && cbtn) {
      const key = cseg.dataset.campusSeg as keyof CampusAuthConfig;
      void patchCampus({ [key]: cbtn.dataset.value } as Partial<CampusAuthConfig>);
    }
  });
  $('#ca-ssid-pick').addEventListener('change', (e) => {
    const v = (e.target as HTMLSelectElement).value;
    if (v) {
      $<HTMLInputElement>('#ca-ssid').value = v;
      void patchCampus({ Ssid: v });
      (e.target as HTMLSelectElement).value = '';
    }
  });
  $('#btn-ca-capture').addEventListener('click', async () => {
    const url = $<HTMLInputElement>('#ca-portal-url').value.trim();
    try {
      await api.campusAuthCapture(url || undefined);
    } catch (err) {
      campusStatus = { state: 'failed', message: String(err), lastAt: Math.floor(Date.now() / 1000), retryCount: 0 };
      renderCampusAuthStatus();
    }
  });
  $('#btn-ca-test').addEventListener('click', async () => {
    try {
      await api.campusAuthTest(false);
      showToast('已发起极速认证测试');
    } catch (err) {
      showToast('测试认证失败：' + String(err));
    }
  });
  $('#btn-ca-test-vis').addEventListener('click', async () => {
    try {
      await api.campusAuthTest(true);
      showToast('已打开可视化测试窗口');
    } catch (err) {
      showToast('打开测试窗口失败：' + String(err));
    }
  });
  $('#btn-ca-portal').addEventListener('click', async () => {
    try {
      await api.campusAuthOpenPortal();
    } catch (err) {
      campusStatus = { state: 'failed', message: String(err), lastAt: Math.floor(Date.now() / 1000), retryCount: 0 };
      renderCampusAuthStatus();
    }
  });

  // 日志
  $('#btn-clear-log').addEventListener('click', async () => {
    await api.clearLogs();
    $('#log-box').innerHTML = '';
  });
}

function addLog(line: string): void {
  const box = $('#log-box');
  if (!box) return;
  const nearBottom = activePage === 'log' && (box.scrollHeight - box.scrollTop - box.clientHeight < 48);
  const d = document.createElement('div');
  d.textContent = line;
  box.appendChild(d);
  while (box.children.length > 500) box.firstElementChild?.remove();
  if (nearBottom) box.scrollTop = box.scrollHeight;
}

function loadLogsBatch(lines: string[]): void {
  const box = $('#log-box');
  if (!box) return;
  const frag = document.createDocumentFragment();
  const slice = lines.length > 500 ? lines.slice(-500) : lines;
  for (const line of slice) {
    const d = document.createElement('div');
    d.textContent = line;
    frag.appendChild(d);
  }
  box.innerHTML = '';
  box.appendChild(frag);
  if (activePage === 'log') box.scrollTop = box.scrollHeight;
}

// ====================== 流量页 ======================
function renderTrafficNow(t: Traffic | null): void {
  const box = $('#traf-now');
  if (!box) return;
  const html = !t || !t.connected
    ? '<div class="sub">当前未连接 WiFi</div>'
    : `<div class="sub">当前连接</div><div class="big">${escapeHtml(t.ssid)}</div>` +
      `<div class="sub mt8">实时 ↓ ${fmtRate(t.rxBps)}　↑ ${fmtRate(t.txBps)}</div>` +
      `<div class="sub">本次连接 ${fmtBytes(t.sessRx + t.sessTx)}（↓ ${fmtBytes(t.sessRx)} ↑ ${fmtBytes(t.sessTx)}），已连接 ${fmtDuration(t.sessSecs)}</div>` +
      `<div class="sub">该网络 今日 ${fmtBytes(t.todayRx + t.todayTx)} · 累计 ${fmtBytes(t.totalRx + t.totalTx)}</div>`;
  if (html !== lastTrafficHtml) {
    lastTrafficHtml = html;
    box.innerHTML = html;
  }
}

function fmtTime(unix: number): string {
  const d = new Date(unix * 1000);
  const p = (n: number) => String(n).padStart(2, '0');
  return `${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`;
}

async function refreshTrafficPage(): Promise<void> {
  const st = await api.getTrafficStats();
  $('#traf-nets').innerHTML = st.nets.length
    ? `<table class="tbl"><tr><th>网络</th><th class="num">今日</th><th class="num">累计</th><th class="num">连接次数</th><th>最近使用</th><th></th></tr>` +
      st.nets
        .map(
          (n) =>
            `<tr class="${n.current ? 'cur' : ''}"><td>${escapeHtml(n.ssid)}${n.current ? '（当前）' : ''}</td>` +
            `<td class="num">${fmtBytes(n.todayRx + n.todayTx)}</td>` +
            `<td class="num">${fmtBytes(n.totalRx + n.totalTx)}（↓ ${fmtBytes(n.totalRx)} ↑ ${fmtBytes(n.totalTx)}）</td>` +
            `<td class="num">${n.sessions}</td><td>${n.lastSeen ? fmtTime(n.lastSeen) : ''}</td>` +
            `<td><button data-reset="${escapeHtml(n.ssid)}">清零</button></td></tr>`,
        )
        .join('') +
      '</table>'
    : '<div class="sub">还没有统计数据，连上 WiFi 后开始记录。</div>';
  $('#traf-sess').innerHTML = st.sessions.length
    ? `<table class="tbl"><tr><th>网络</th><th>开始时间</th><th class="num">时长</th><th class="num">↓ 下行</th><th class="num">↑ 上行</th><th class="num">合计</th></tr>` +
      st.sessions
        .map(
          (r) =>
            `<tr class="${r.active ? 'cur' : ''}"><td>${escapeHtml(r.ssid)}${r.active ? '（进行中）' : ''}</td><td>${fmtTime(r.start)}</td>` +
            `<td class="num">${fmtDuration(r.secs)}</td><td class="num">${fmtBytes(r.rx)}</td><td class="num">${fmtBytes(r.tx)}</td>` +
            `<td class="num">${fmtBytes(r.rx + r.tx)}</td></tr>`,
        )
        .join('') +
      '</table>'
    : '<div class="sub">暂无连接记录。</div>';
}

// ====================== 启动（首屏零阻塞 + 容错恢复） ======================
async function loadCoreState(): Promise<void> {
  const errBar = $('#err-bar');
  const [sRes, iRes, stRes, caRes] = await Promise.allSettled([
    api.getSettings(),
    api.getInfo(),
    api.getStatus(),
    api.getCampusAuthStatus(),
  ]);
  const failed: string[] = [];
  if (sRes.status === 'fulfilled') settings = sRes.value;
  else failed.push('设置');
  if (iRes.status === 'fulfilled') {
    info = iRes.value;
    document.documentElement.classList.toggle('mica', info.mica);
    lastSwitch = info.lastSwitch;
    setText($('#version'), `v${info.version}`);
  } else {
    failed.push('版本信息');
  }
  if (stRes.status === 'fulfilled') status = stRes.value;
  else failed.push('网络状态');
  if (caRes.status === 'fulfilled') campusStatus = caRes.value;

  if (failed.length > 0) {
    setText($('#err-msg'), `初始化加载异常（${failed.join('、')}），请点右侧重试`);
    errBar?.classList.remove('hidden');
  } else {
    errBar?.classList.add('hidden');
  }

  syncSettingsUi();
  renderAll();
}

async function init(): Promise<void> {
  // 立即挂载骨架并绑定交互事件，确保窗口打开瞬间即可响应点击
  $('#app').innerHTML = TEMPLATE;
  wire();

  await loadCoreState();

  // 非关键首屏数据异步并行加载，不阻塞首帧交互
  void api.getLogs().then(loadLogsBatch).catch(() => {});
  void api.autostartGet().then((en) => {
    const sw = $<HTMLInputElement>('#sw-autostart');
    if (sw) sw.checked = en;
  }).catch(() => {});
  void api.getTraffic().then(renderTrafficNow).catch(() => {});

  // 并发订阅后端推送事件
  await Promise.allSettled([
    listen<Status>('status', (e) => {
      status = e.payload;
      scheduleRender();
    }),
    listen<Settings>('settings', (e) => {
      settings = e.payload;
      syncSettingsUi();
      scheduleRender();
    }),
    listen<string>('log', (e) => addLog(e.payload)),
    listen<CampusAuthStatus>('campus-auth-status', (e) => {
      campusStatus = e.payload;
      renderCampusAuthStatus();
    }),
    listen<Traffic>('traffic', (e) => {
      if (activePage === 'traffic') renderTrafficNow(e.payload);
    }),
    listen<string>('switched', (e) => {
      lastSwitch = e.payload;
      if (activePage === 'overview') scheduleRender();
    }),
  ]);

  $('#btn-traffic-reset').addEventListener('click', async () => {
    if (confirm('清零全部网络的流量统计？（当前连接的“本次用量”不受影响）')) {
      try {
        await api.resetTraffic();
        await refreshTrafficPage();
        showToast('已清零全部流量统计');
      } catch (err) {
        showToast('清零失败：' + String(err));
      }
    }
  });
  $('#traf-nets').addEventListener('click', async (e) => {
    const b = (e.target as HTMLElement).closest('button[data-reset]') as HTMLElement | null;
    if (b) {
      try {
        await api.resetTraffic(b.dataset.reset);
        await refreshTrafficPage();
        showToast('已清零该网络统计');
      } catch (err) {
        showToast('清零失败：' + String(err));
      }
    }
  });
  setInterval(() => {
    if (activePage === 'traffic') void refreshTrafficPage().catch(() => {});
  }, 2000);
}

void init();

// 屏蔽默认右键菜单（保持原生应用的观感）；输入框里仍可用
document.addEventListener('contextmenu', (e) => {
  if (!(e.target instanceof HTMLInputElement || e.target instanceof HTMLTextAreaElement)) e.preventDefault();
});
