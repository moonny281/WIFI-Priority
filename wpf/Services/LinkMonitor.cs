using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Linq;
using System.Net;
using System.Net.NetworkInformation;
using System.Net.Sockets;
using System.Threading;
using System.Threading.Tasks;
using WifiPriority.Models;

namespace WifiPriority.Services
{
    public enum Verdict { Pending, Healthy, LinkDead, NoInternet }

    /// <summary>引擎发布给链路监视的“当前连接”。</summary>
    public sealed class CurLink
    {
        public string Ssid;
        public Guid IfGuid;        // WLAN 接口 GUID = 网络接口 Id
        public long ConnectedAt;   // 这一次连接开始的时间（SSID 或 BSSID 变了就重新计）
    }

    /// <summary>
    /// 链路健康检测（v1.1.8），与 Tauri 版 link.rs 一一对应。分三层，目的是在“当前网络其实已经用不了”时尽快回落：
    ///  L0 事件推送：WLAN ACM/MSM 通知（由引擎转发）+ 系统网络变化事件 → 立即唤醒；这里只当唤醒信号，不当判断依据。
    ///  L1 网卡硬件读数：每 250 ms 读网卡驱动的链路状态与收发字节计数器，不发包。
    ///     链路状态非 Up → 立即判死；发了包（out 增长）却一个字节都没收到（in 不增长）→ “怀疑”。
    ///  L2 分级主动探测（只在“怀疑”或空闲心跳到期时发包，且都绑定到 WiFi 网卡）：
    ///     ① 网关 ICMP；② 公网 TCP 443（IP_UNICAST_IF 强制走该网卡，三个地址并行）。连续 2 次确认才下结论。
    /// 不使用 Windows 自带的网络状态（NCSI / NLM）：它按系统自己的节奏探测并带滞后。
    /// </summary>
    public sealed class LinkMonitor
    {
        readonly AppSettings _s;
        readonly SemaphoreSlim _wake = new SemaphoreSlim(0, 1);
        readonly Stopwatch _clock = Stopwatch.StartNew();

        /// <summary>由引擎提供：当前连接（没连上 = null）。</summary>
        public Func<CurLink> GetCurrent;
        /// <summary>引擎观察到当前接入点的帧时间戳很久没刷新（热点可能刚被关）：只用来立刻去 ping 网关，不会单独判死。</summary>
        public Func<bool> GetSilent;
        /// <summary>程序刚发出连接请求（正在切换网络）：旧连接掉线是我们自己造成的，这段时间不评估、也不判死。</summary>
        public Func<bool> IsSwitching;
        /// <summary>怀疑当前连接已经没有回音：引擎暂停扫描。</summary>
        public Action<bool> SetSuspect;
        /// <summary>慢调用日志。</summary>
        public Action<string> LogSlow;
        /// <summary>判死：(ssid, 原因, 用时说明)。里面负责写 Decider 的不可用标记/退避表、置紧急扫描、唤醒引擎。</summary>
        public Action<string, string, string> ReportUnusable;
        /// <summary>从“不可用”恢复为健康。</summary>
        public Action<string> ReportHealthy;
        /// <summary>健康满 30 秒：清零该网络的退避等级。</summary>
        public Action<string> ClearBackoff;
        /// <summary>校园网未认证或中途下线时触发自动认证（不判死、不回落低优先级）。</summary>
        public Action<string, int, string> OnCampusNoInternet;
        /// <summary>切换离开校园网时取消进行中的后台认证。</summary>
        public Action OnLeftCampus;

        public LinkMonitor(AppSettings s)
        {
            _s = s;
            try
            {
                NetworkChange.NetworkAddressChanged += (_, __) => Wake();
                NetworkChange.NetworkAvailabilityChanged += (_, __) => Wake();
            }
            catch { }
        }

        public void Wake() { try { _wake.Release(); } catch (SemaphoreFullException) { } }
        long Now => _clock.ElapsedMilliseconds;

        // ---- 每次连接一份状态 ----
        string _ssid;
        long _connAt, _lastRx, _outSinceRx, _nextHb, _nextWan, _badSince, _healthySince, _recheckAt, _downSince, _nextSeenAt;
        int _seenTries;
        long _inPrev = -1, _outPrev = -1;
        int _wanFail;
        bool _gwNoIcmp, _gwIcmpSeen, _reported;   // _gwIcmpSeen：这次连接里网关回过 ICMP，之后 ICMP 连续不通就直接判死
        IPAddress _gw;
        NetworkInterface _ni;
        long _niAt = -100000;
        string _why;
        bool _blindLogged, _suspectNow, _wasCampus;
        int _lastIfIndex;
        Task _pending;   // 上一次没完成的限时读取：它还没返回就不再发起新的（避免线程池被一个卡住的系统调用堆满）

        /// <summary>在后台任务里执行 f，限时 ms 毫秒；超时返回 (false, default)，后台任务继续跑（下次先看它完成没有）。</summary>
        async Task<(bool Ok, T Value)> TimedAsync<T>(Func<T> f, int ms)
        {
            if (_pending != null && !_pending.IsCompleted) return (false, default(T));
            var t = Task.Run(f);
            _pending = t;
            var done = await Task.WhenAny(t, Task.Delay(ms));
            if (done != t) return (false, default(T));
            _pending = null;
            try { return (true, t.Result); }
            catch { return (false, default(T)); }
        }

        void Reset(CurLink c, long now)
        {
            _ssid = c.Ssid; _connAt = c.ConnectedAt;
            _lastRx = now;
            _outSinceRx = _nextHb = _nextWan = _badSince = _healthySince = _recheckAt = _downSince = _nextSeenAt = 0;
            _seenTries = 0;
            _inPrev = _outPrev = -1;
            _wanFail = 0;
            _gwNoIcmp = _gwIcmpSeen = _reported = false;
            _gw = null; _ni = null; _niAt = -100000;
        }

        public async Task RunAsync(CancellationToken ct)
        {
            while (!ct.IsCancellationRequested)
            {
                int pollMs = (_wasCampus && _gw == null) ? 100 : 250;
                try { await _wake.WaitAsync(pollMs, ct); }
                catch (OperationCanceledException) { break; }

                try
                {
                    var cur = GetCurrent?.Invoke();
                    bool isCampus = cur != null && _s.CampusAuth != null && _s.CampusAuth.MatchesSsid(cur.Ssid);
                    if (cur == null || (!_s.InternetCheck && !isCampus))
                    {
                        if (_wasCampus) { _wasCampus = false; OnLeftCampus?.Invoke(); }
                        _ssid = null; SetSuspect?.Invoke(false); continue;
                    }
                    if (_wasCampus && !isCampus) OnLeftCampus?.Invoke();
                    _wasCampus = isCampus;
                    long now = Now;
                    // 程序刚发出连接请求（正在切换网络）：旧连接掉线是我们自己造成的，这段时间不评估、也不判死；
                    // 但已连上指定校园网时跳过 3 秒等待以实现毫秒级触发认证（下方判死逻辑仍有 stillCurrent 保护）
                    if (!isCampus && (IsSwitching?.Invoke() ?? false)) { _ssid = null; SetSuspect?.Invoke(false); continue; }
                    if (_ssid != cur.Ssid || _connAt != cur.ConnectedAt) { Reset(cur, now); SetSuspect?.Invoke(false); }

                    // 已经判死、而且仍然连着（没有别的网络可去）：降低复查频率，别每 250 ms 反复发探测包
                    if ((_reported || (isCampus && _recheckAt > now)) && now < _recheckAt)
                    {
                        if (isCampus) SetSuspect?.Invoke(false);
                        continue;
                    }

                    var v = await EvaluateAsync(cur.IfGuid, now, isCampus);
                    // 校园网未认证/重测期间绝不置位 link_suspect，否则会冻结引擎的高优先级猎取扫描
                    SetSuspect?.Invoke(!isCampus && _suspectNow && !_reported);
                    if (v == Verdict.Healthy)
                    {
                        if (_healthySince == 0) _healthySince = now;
                        if (_reported) { _reported = false; ReportHealthy?.Invoke(_ssid); }
                        if (now - _healthySince > 30000) ClearBackoff?.Invoke(_ssid);
                    }
                    else if (isCampus && v == Verdict.NoInternet)
                    {
                        SetSuspect?.Invoke(false);
                        string reason = _healthySince > 0 ? "检测到校园网已下线，自动重新认证" : "检测到校园网需要认证";
                        _healthySince = 0; _wanFail = 0; _badSince = 0;
                        _recheckAt = now + 1000;
                        OnCampusNoInternet?.Invoke(cur.Ssid, _lastIfIndex, reason);
                    }
                    else if (_s.InternetCheck && (v == Verdict.LinkDead || v == Verdict.NoInternet))
                    {
                        // 判定期间（探测可能花了一两秒）程序可能已经切走了：确认引擎当前连接仍然是这一个，才报告
                        var again = GetCurrent?.Invoke();
                        bool stillCurrent = again != null && again.Ssid == cur.Ssid && again.ConnectedAt == cur.ConnectedAt && !(IsSwitching?.Invoke() ?? false);
                        if (!_reported && stillCurrent)
                        {
                            _reported = true; _healthySince = 0;
                            string why = v == Verdict.NoInternet ? "已连接，网关可达但公网不通" : _why;
                            // 用判定完成的时刻算（探测本身要花一两秒，不能用这一轮开始的时刻）
                            // 公网不通是从“第一次公网探测失败”起算的；链路类判定才是从“最后一次收到数据”起算
                            string took = _badSince > 0
                                ? (v == Verdict.NoInternet ? $"首次公网探测失败后 {Now - _badSince} ms 判定" : $"距最后一次收到数据 {Now - _badSince} ms 判定")
                                : "即时判定";
                            ReportUnusable?.Invoke(_ssid, why, took);
                        }
                        _recheckAt = now + 2000;
                    }
                }
                catch { /* 监视线程不能因为一次异常退出 */ }
            }
        }

        async Task<Verdict> EvaluateAsync(Guid guid, long now, bool isCampus)
        {
            _suspectNow = false;
            // —— L1：网卡硬件状态与驱动计数器 ——
            // 这两个读取（枚举网卡 / 读统计）在热点刚关的几秒里可能被驱动、系统卡住：放到后台任务里并限时，
            // 监视线程不会跟着卡；读不到就进入“盲”模式——看不到收发字节，只看“距最后一次收到数据多久”，直接去 ping 网关
            bool blind = false;
            if (_ni == null || now - _niAt >= 500)
            {
                string id = guid.ToString("B");
                var (okNi, ni) = await TimedAsync(() => NetworkInterface.GetAllNetworkInterfaces()
                    .FirstOrDefault(n => string.Equals(n.Id, id, StringComparison.OrdinalIgnoreCase)), 400);
                if (okNi) { _ni = ni; _niAt = now; } else blind = true;
            }
            if (_ni == null && !blind) return Verdict.Pending;
            long inB = 0, outB = 0;
            if (!blind)
            {
                if (_ni.OperationalStatus != OperationalStatus.Up)
                {
                    // 链路断开本身不是“网络不可用”：我们自己切换网络、用户手动换网、漫游时旧连接都会短暂掉线。
                    // 真的断了 Windows 会报“已断开”，决策器走断线分支立刻处理。这里只兜底“驱动一直说已连接，但网卡链路持续断开”的异常：
                    // 持续 2 秒以上、而且引擎仍然认为连着同一个网络，才算。
                    if (_downSince == 0) _downSince = Math.Max(now, 1);
                    if (now - _downSince >= 2000) { _why = "网卡/驱动报告链路持续断开"; return Verdict.LinkDead; }
                    return Verdict.Pending;
                }
                _downSince = 0;

                var (okSt, stats) = await TimedAsync(() => _ni.GetIPStatistics(), 400);
                if (okSt) { inB = stats.BytesReceived; outB = stats.BytesSent; } else blind = true;
            }
            if (blind)
            {
                if (_ni == null) return Verdict.Pending;
                if (!_blindLogged) { _blindLogged = true; LogSlow?.Invoke("链路监视：读取网卡计数器被驱动 / 系统卡住——驱动 / 系统响应慢，监视线程改用网关 ICMP 判断"); }
            }
            else
            {
                _blindLogged = false;
                if (_inPrev >= 0)
                {
                    long dIn = inB - _inPrev, dOut = outB - _outPrev;
                    if (dIn > 0) { _lastRx = now; _outSinceRx = 0; _badSince = 0; }
                    else if (dOut > 0) _outSinceRx += dOut;
                }
                else _lastRx = now;
                _inPrev = inB; _outPrev = outB;
            }

            // —— 刚连上：等 DHCP/网关就绪（事件唤醒 + 上限），取代旧版固定的 12 秒 ——
            if (_gw == null)
            {
                _gw = _ni.GetIPProperties().GatewayAddresses
                    .Where(g => g.Address.AddressFamily == AddressFamily.InterNetwork && !g.Address.Equals(IPAddress.Any))
                    .Select(g => g.Address).FirstOrDefault();
                if (_gw == null)
                {
                    if (now - _connAt > _s.IpWaitMs) { _why = "DHCP 超时，没有拿到网关"; return Verdict.LinkDead; }
                    return Verdict.Pending;
                }
                _nextWan = now;   // 网关一就绪就立刻验一次公网
                // 顺便 ping 一次网关：回过 ICMP 的网关，之后 ICMP 不通就是真的不通（快速判死）；不回的网关走保守流程
                _seenTries = 1; _nextSeenAt = now + 1500;
                if (await PingAsync(_gw, isCampus ? 150 : 500)) { _gwIcmpSeen = true; _lastRx = now; }
            }
            // 刚连上时 ARP 还没解析好，第一次 ping 可能超时：之后再试几次（最多 3 次），这样“回过 ICMP 的网关”才能走快速判死
            if (!_gwIcmpSeen && !_gwNoIcmp && _seenTries < 3 && now >= _nextSeenAt)
            {
                _seenTries++; _nextSeenAt = now + 2000;
                if (await PingAsync(_gw, 500)) { _gwIcmpSeen = true; _lastRx = now; }
            }

            int ifIndex;
            try { ifIndex = _ni.GetIPProperties().GetIPv4Properties().Index; _lastIfIndex = ifIndex; }
            catch { return Verdict.Pending; }

            // 起点是“最后一次收到数据”（墙钟），不是“发现异常的那一拍”：真实断线到判死的时间才算得准
            long sinceRx = now - _lastRx;
            // 发了东西（>= 256 字节）却已经 StallMs 没有任何回音 → 怀疑；完全空闲时由心跳兜底
            bool suspect = sinceRx >= _s.StallMs && (blind || _outSinceRx >= 256);
            _suspectNow = suspect;
            bool silent = GetSilent?.Invoke() ?? false;
            bool probeDue = suspect || (now >= _nextHb && (sinceRx >= _s.HeartbeatMs || silent));
            bool gwAlive = false;

            // —— L2-①：网关 ICMP ——
            if (probeDue && !_gwNoIcmp)
            {
                _nextHb = now + _s.HeartbeatMs;
                gwAlive = _gwIcmpSeen
                    ? (await PingAsync(_gw, 200) || await PingAsync(_gw, 250))
                    : (await PingAsync(_gw, 400) || await PingAsync(_gw, 400));
                if (gwAlive)
                {
                    _gwIcmpSeen = true; _lastRx = now; _outSinceRx = 0; _badSince = 0;   // 网关回了应答，链路是活的
                }
                else if (_gwIcmpSeen)
                {
                    // 这个网关此前回过 ICMP，现在连续不通：直接判死，不再串行等公网复核（省约 0.9 秒）
                    _badSince = _lastRx; _why = "网关不再应答（此前应答过）"; return Verdict.LinkDead;
                }
                else if (await WanOkAsync(ifIndex, _s.WanTimeoutMs))
                {
                    // 网关不回 ICMP（部分热点 / 访客网络），但公网是通的：记住，别再用 ICMP 判死
                    _gwNoIcmp = true; _lastRx = now; _outSinceRx = 0; _badSince = 0;
                    return Verdict.Healthy;
                }
                else { _badSince = _lastRx; _why = "入站停滞且网关无响应"; return Verdict.LinkDead; }
            }

            // —— L2-②：公网（到期，或刚被怀疑过）——
            if (now >= _nextWan || (suspect && (gwAlive || _gwNoIcmp)))
            {
                // 校园网快速路径：450 ms；非校园网怀疑上游断网（网关通但入站停滞）：收紧至 600 ms
                int effTimeout = isCampus
                    ? Math.Min(Math.Max(1, _s.WanTimeoutMs), 450)
                    : (suspect ? Math.Min(Math.Max(1, _s.WanTimeoutMs), 600) : _s.WanTimeoutMs);
                if (await WanOkAsync(ifIndex, effTimeout))
                {
                    _wanFail = 0; _lastRx = now; _outSinceRx = 0; _badSince = 0;
                    bool hasFallback = !isCampus && _s.Priorities != null && _s.Priorities.Count > 1
                        && !string.Equals(_s.Priorities[_s.Priorities.Count - 1], _ssid, StringComparison.Ordinal);
                    long wanGap = hasFallback ? Math.Min(_s.WanIntervalSec * 1000L, 2500L) : _s.WanIntervalSec * 1000L;
                    _nextWan = now + wanGap;
                    return Verdict.Healthy;
                }
                _wanFail++;
                if (_badSince == 0) _badSince = now;
                if (isCampus) return Verdict.NoInternet;
                _nextWan = now + (suspect ? 250 : 400);   // 失败后快速复测，连续 2 次才下结论
                if (_wanFail >= 2) return Verdict.NoInternet;
            }

            // 两次探测之间：没有任何异常迹象 → 沿用“健康”
            if (_wanFail == 0 && _badSince == 0 && now < _nextWan) return Verdict.Healthy;
            return Verdict.Pending;
        }

        // ---------------- 探测 ----------------

        static async Task<bool> PingAsync(IPAddress ip, int ms)
        {
            try
            {
                using (var p = new Ping())
                    return (await p.SendPingAsync(ip, ms)).Status == IPStatus.Success;
            }
            catch { return false; }
        }

        static readonly string[] WanTargets = { "223.5.5.5", "1.1.1.1", "114.114.114.114" };

        /// <summary>并行探测多个公网地址，任一通即可。</summary>
        static async Task<bool> WanOkAsync(int ifIndex, int timeoutMs)
        {
            var tasks = WanTargets.Select(t => TcpOnIfAsync(ifIndex, IPAddress.Parse(t), 443, timeoutMs)).ToList();
            while (tasks.Count > 0)
            {
                var t = await Task.WhenAny(tasks);
                tasks.Remove(t);
                if (t.Result) return true;
            }
            return false;
        }

        const int IpUnicastIf = 31;   // IP_UNICAST_IF

        /// <summary>
        /// 绑定到指定网卡的 TCP 连接探测。IP_UNICAST_IF 强制从该网卡发出（IPv4 要求网络字节序的接口索引），
        /// 避免“WiFi 已死、有线/VPN 还通 → 误判检测通过”。只有 connect 成功才算通。
        /// </summary>
        static async Task<bool> TcpOnIfAsync(int ifIndex, IPAddress ip, int port, int timeoutMs)
        {
            using (var s = new Socket(AddressFamily.InterNetwork, SocketType.Stream, ProtocolType.Tcp))
            using (var cts = new CancellationTokenSource(timeoutMs))
            {
                try
                {
                    s.SetSocketOption(SocketOptionLevel.IP, (SocketOptionName)IpUnicastIf, IPAddress.HostToNetworkOrder(ifIndex));
                    await s.ConnectAsync(ip, port, cts.Token);
                    return true;
                }
                catch { return false; }
            }
        }
    }
}
