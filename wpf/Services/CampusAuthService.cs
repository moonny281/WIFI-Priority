using System;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Net;
using System.Net.Http;
using System.Net.NetworkInformation;
using System.Net.Security;
using System.Net.Sockets;
using System.Text;
using System.Text.Json;
using System.Threading;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
using System.Windows.Media;
using Microsoft.Web.WebView2.Core;
using Microsoft.Web.WebView2.Wpf;
using WifiPriority.Models;

namespace WifiPriority.Services
{
    /// <summary>
    /// 校园网自动认证服务（WPF 版，与 Tauri 版 campus_auth.rs 功能完全一致）：
    ///  - 默认「隐藏 WebView2 自动填表」：兼容隐藏窗口 0×0 布局、非标准按钮与协议勾选，并实时回传诊断日志；
    ///  - 可选「HTTP 直连」：原生 HttpClient 毫秒级发包，零 WebView 开销；
    ///  - 「内置浏览器登录并自动抓取凭证」与「可视化测试」：自带顶部地址栏（前进/后退/刷新/输入链接/设为认证链接）。
    /// </summary>
    public sealed class CampusAuthService
    {
        const string DefaultProbeUrl = "http://www.msftconnecttest.com/redirect";

        // 进程级复用 HttpClient（Keep-Alive 连接池 + 零代理 + 自签名证书放行），实现毫秒级直连认证
        static readonly HttpClient FastHttp = new HttpClient(new SocketsHttpHandler
        {
            UseProxy = false,
            AllowAutoRedirect = true,
            ConnectTimeout = TimeSpan.FromMilliseconds(1500),
            PooledConnectionLifetime = TimeSpan.FromMinutes(2),
            SslOptions = new SslClientAuthenticationOptions
            {
                RemoteCertificateValidationCallback = (_, __, ___, ____) => true
            }
        })
        {
            Timeout = TimeSpan.FromSeconds(4)
        };

        static readonly object _envLock = new object();
        static Task<CoreWebView2Environment> _sharedEnv;
        static Task<CoreWebView2Environment> GetWebViewEnvAsync()
        {
            lock (_envLock)
            {
                if (_sharedEnv == null || _sharedEnv.IsFaulted || _sharedEnv.IsCanceled)
                    _sharedEnv = CoreWebView2Environment.CreateAsync(null, WebViewDataDir);
                return _sharedEnv;
            }
        }

        static string FormatElapsed(long ms) => ms < 1000 ? $"{ms} ms" : $"{ms / 1000.0:0.00} 秒";

        readonly AppSettings _s;
        readonly Stopwatch _clock = Stopwatch.StartNew();
        readonly object _lk = new object();

        long _lastTryMs = -1000000;
        int _retryCount;
        volatile bool _busy;
        CancellationTokenSource _runCts;
        Window _hiddenWin;
        Window _captureWin;

        public CampusAuthStatus Status { get; private set; } = new CampusAuthStatus();
        public bool IsBusy => _busy;

        public Func<CurLink> GetCurrentLink;
        public event Action<string> Log;
        public event Action<CampusAuthStatus> StatusChanged;
        public event Action SettingsCaptured;

        public CampusAuthService(AppSettings s) { _s = s; }

        static string WebViewDataDir =>
            Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "WifiPriority", "WebView2");

        void EmitStatus(string state, string msg, int retry)
        {
            var st = new CampusAuthStatus
            {
                State = state,
                Message = msg,
                LastAt = DateTimeOffset.UtcNow.ToUnixTimeSeconds(),
                RetryCount = retry
            };
            Status = st;
            StatusChanged?.Invoke(st);
        }

        public void Cancel()
        {
            lock (_lk)
            {
                try { _runCts?.Cancel(); } catch { }
                _retryCount = 0;
            }
            CloseHiddenWindow();
        }

        void CloseHiddenWindow()
        {
            try
            {
                Application.Current?.Dispatcher.BeginInvoke(new Action(() =>
                {
                    try { _hiddenWin?.Close(); } catch { }
                    _hiddenWin = null;
                }));
            }
            catch { }
        }

        public void TriggerAuto(string ssid, int ifIndex, string reason)
        {
            CampusAuthConfig cfg;
            int retry;
            CancellationToken ct;
            lock (_lk)
            {
                cfg = _s.CampusAuth?.Clone();
                if (cfg == null || !cfg.MatchesSsid(ssid)) return;
                if (_busy) return;
                long gapMs = Math.Max(5, Math.Min(300, cfg.RetryIntervalSec)) * 1000L;
                long now = _clock.ElapsedMilliseconds;
                if (now - _lastTryMs < gapMs) return;
                _lastTryMs = now;
                _busy = true;
                _retryCount++;
                retry = _retryCount;
                _runCts?.Cancel();
                _runCts = new CancellationTokenSource();
                ct = _runCts.Token;
            }
            Task.Run(() => RunAuthAsync(cfg, ifIndex, reason, retry, manual: false, visible: false, ct));
        }

        public void TriggerManual(bool visible = false)
        {
            CampusAuthConfig cfg;
            CancellationToken ct;
            lock (_lk)
            {
                cfg = _s.CampusAuth?.Clone();
                if (cfg == null) return;
                if (_busy) return;
                _lastTryMs = _clock.ElapsedMilliseconds;
                _busy = true;
                _runCts?.Cancel();
                _runCts = new CancellationTokenSource();
                ct = _runCts.Token;
            }
            int ifIndex = GetCurrentIfIndex();
            string reason = visible ? "可视化测试认证" : "手动测试认证";
            Task.Run(() => RunAuthAsync(cfg, ifIndex, reason, 0, manual: true, visible: visible, ct));
        }

        async Task RunAuthAsync(CampusAuthConfig cfg, int ifIndex, string reason, int retry, bool manual, bool visible, CancellationToken ct)
        {
            bool keepVisibleOnFail = false;
            try
            {
                bool hasHttp = !string.IsNullOrWhiteSpace(cfg.HttpUrl);
                bool httpOnly = cfg.Mode == "Http" && !visible;
                if (httpOnly && !hasHttp)
                {
                    string m = "HTTP 直连模式未填写认证接口 URL，请先配置或使用“内置登录并抓取凭证”";
                    EmitStatus("failed", m, retry);
                    Log?.Invoke("校园网认证：" + m);
                    return;
                }
                if (!httpOnly && !hasHttp && (string.IsNullOrEmpty(cfg.Username) || string.IsNullOrEmpty(cfg.Password)))
                {
                    string m = "未填写校园网账号或密码";
                    EmitStatus("failed", m, retry);
                    Log?.Invoke("校园网认证：" + m);
                    return;
                }

                var sw = Stopwatch.StartNew();
                bool tryHttpFirst = !visible && hasHttp;
                string modeLabel = tryHttpFirst ? "HTTP 极速直连" : (visible ? "可视化自动填表" : "自动填表");
                string startMsg = retry > 1
                    ? $"正在进行校园网认证（{modeLabel}，第 {retry} 次重试）…"
                    : $"正在进行校园网认证（{modeLabel}，{reason}）…";
                EmitStatus("authenticating", startMsg, retry);
                Log?.Invoke("校园网认证：" + startMsg);

                (bool ok, string detail) res;
                if (tryHttpFirst)
                {
                    res = await RunHttpAuthAsync(cfg, ifIndex, ct);
                    if (!res.ok && !httpOnly && !ct.IsCancellationRequested
                        && !string.IsNullOrEmpty(cfg.Username) && !string.IsNullOrEmpty(cfg.Password))
                    {
                        Log?.Invoke($"校园网认证：HTTP 极速直连未通过（{res.detail}），自动回退至 WebView2 自动填表…");
                        res = await RunWebViewAuthAsync(cfg, ifIndex, manual, false, ct);
                    }
                }
                else
                {
                    res = await RunWebViewAuthAsync(cfg, ifIndex, manual, visible, ct);
                }

                if (res.ok)
                {
                    lock (_lk) _retryCount = 0;
                    string msg = $"认证成功（{res.detail}，用时 {FormatElapsed(sw.ElapsedMilliseconds)}）";
                    EmitStatus("ok", msg, 0);
                    Log?.Invoke("校园网认证：" + msg);
                }
                else
                {
                    if (visible) keepVisibleOnFail = true;
                    string msg = $"认证未通过：{res.detail}（保持连接，{Math.Max(5, Math.Min(300, cfg.RetryIntervalSec))} 秒后自动重试）";
                    EmitStatus("failed", msg, retry);
                    Log?.Invoke("校园网认证：" + msg);
                }
            }
            catch (Exception ex)
            {
                string msg = $"认证异常：{ex.Message}";
                EmitStatus("failed", msg, retry);
                Log?.Invoke("校园网认证：" + msg);
            }
            finally
            {
                _busy = false;
                if (!keepVisibleOnFail) CloseHiddenWindow();
            }
        }

        // ---------------- 公共浏览器窗口构建（带顶部地址栏、前进/后退/刷新/设为认证链接） ----------------

        (Window Win, WebView2 Wv, TextBlock Tip) CreateBrowserWindow(string title, string initialUrl, string tipText, bool visible)
        {
            var wv = new WebView2();
            var tip = new TextBlock
            {
                Text = tipText,
                VerticalAlignment = VerticalAlignment.Center,
                Margin = new Thickness(8, 0, 0, 0),
                Foreground = new SolidColorBrush(Color.FromRgb(154, 165, 184)),
                FontSize = 12,
                TextTrimming = TextTrimming.CharacterEllipsis
            };

            Window win;
            if (!visible)
            {
                win = new Window
                {
                    Title = title,
                    Width = 960,
                    Height = 680,
                    Left = -32000,
                    Top = -32000,
                    ShowInTaskbar = false,
                    WindowStyle = WindowStyle.None,
                    ShowActivated = false,
                    Opacity = 0,
                    Content = wv
                };
                return (win, wv, tip);
            }

            var urlBox = new TextBox
            {
                Text = initialUrl,
                VerticalContentAlignment = VerticalAlignment.Center,
                Padding = new Thickness(8, 4, 8, 4),
                Height = 30,
                Background = new SolidColorBrush(Color.FromRgb(18, 22, 31)),
                Foreground = Brushes.White,
                BorderBrush = new SolidColorBrush(Color.FromRgb(64, 74, 96)),
                CaretBrush = Brushes.White
            };

            Button MakeBtn(string text, bool accent = false) => new Button
            {
                Content = text,
                Height = 30,
                Padding = new Thickness(10, 0, 10, 0),
                Margin = new Thickness(0, 0, 6, 0),
                Background = accent ? new SolidColorBrush(Color.FromRgb(10, 108, 255)) : new SolidColorBrush(Color.FromRgb(45, 52, 68)),
                Foreground = Brushes.White,
                BorderBrush = accent ? Brushes.Transparent : new SolidColorBrush(Color.FromRgb(70, 80, 102)),
                Cursor = Cursors.Hand
            };

            var btnBack = MakeBtn("←");
            var btnFwd = MakeBtn("→");
            var btnRel = MakeBtn("↻");
            var btnGo = MakeBtn("前往", accent: true);
            var btnSave = MakeBtn("设为认证链接");

            Action navigate = () =>
            {
                string u = (urlBox.Text ?? "").Trim();
                if (u.Length == 0) return;
                u = NormalizeUrl(u);
                urlBox.Text = u;
                try { wv.CoreWebView2?.Navigate(u); } catch { }
            };

            btnBack.Click += (_, __) => { try { if (wv.CoreWebView2?.CanGoBack == true) wv.CoreWebView2.GoBack(); } catch { } };
            btnFwd.Click += (_, __) => { try { if (wv.CoreWebView2?.CanGoForward == true) wv.CoreWebView2.GoForward(); } catch { } };
            btnRel.Click += (_, __) => { try { wv.CoreWebView2?.Reload(); } catch { } };
            btnGo.Click += (_, __) => navigate();
            urlBox.KeyDown += (_, e) => { if (e.Key == Key.Enter) navigate(); };
            btnSave.Click += (_, __) =>
            {
                string cur = wv.Source?.ToString() ?? urlBox.Text?.Trim() ?? "";
                if (cur.StartsWith("http", StringComparison.OrdinalIgnoreCase))
                {
                    var c = _s.CampusAuth ?? (_s.CampusAuth = new CampusAuthConfig());
                    c.PortalUrl = cur;
                    c.Sanitize();
                    SettingsStore.Save(_s);
                    tip.Text = "已保存为固定认证链接";
                    tip.Foreground = new SolidColorBrush(Color.FromRgb(61, 220, 151));
                    Log?.Invoke($"校园网认证：已将认证链接设为 {cur}");
                    SettingsCaptured?.Invoke();
                }
            };

            wv.SourceChanged += (_, __) =>
            {
                if (!urlBox.IsKeyboardFocused && wv.Source != null)
                    urlBox.Text = wv.Source.ToString();
            };

            var barGrid = new Grid { Background = new SolidColorBrush(Color.FromRgb(30, 35, 46)) };
            barGrid.Margin = new Thickness(0);
            barGrid.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
            barGrid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
            barGrid.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });

            var leftBtns = new StackPanel { Orientation = Orientation.Horizontal, Margin = new Thickness(8, 6, 4, 6) };
            leftBtns.Children.Add(btnBack);
            leftBtns.Children.Add(btnFwd);
            leftBtns.Children.Add(btnRel);
            Grid.SetColumn(leftBtns, 0);

            urlBox.Margin = new Thickness(0, 6, 6, 6);
            Grid.SetColumn(urlBox, 1);

            var rightBtns = new StackPanel { Orientation = Orientation.Horizontal, Margin = new Thickness(0, 6, 8, 6) };
            rightBtns.Children.Add(btnGo);
            rightBtns.Children.Add(btnSave);
            rightBtns.Children.Add(tip);
            Grid.SetColumn(rightBtns, 2);

            barGrid.Children.Add(leftBtns);
            barGrid.Children.Add(urlBox);
            barGrid.Children.Add(rightBtns);

            var dock = new DockPanel();
            DockPanel.SetDock(barGrid, Dock.Top);
            dock.Children.Add(barGrid);
            dock.Children.Add(wv);

            win = new Window
            {
                Title = title,
                Width = 1000,
                Height = 720,
                WindowStartupLocation = WindowStartupLocation.CenterScreen,
                Content = dock
            };
            return (win, wv, tip);
        }

        // ---------------- 模式 A：WebView2 自动填表 ----------------

        async Task<(bool, string)> RunWebViewAuthAsync(CampusAuthConfig cfg, int ifIndex, bool manual, bool visible, CancellationToken ct)
        {
            string url = string.IsNullOrWhiteSpace(cfg.PortalUrl) ? DefaultProbeUrl : NormalizeUrl(cfg.PortalUrl);
            string js = BuildAutofillJs(cfg);

            var readyTcs = new TaskCompletionSource<string>();
            var submittedTcs = new TaskCompletionSource<bool>();
            CapturePayload learned = null;
            Application.Current?.Dispatcher.BeginInvoke(new Action(async () =>
            {
                try
                {
                    try { _hiddenWin?.Close(); } catch { }
                    var (win, wv, _) = CreateBrowserWindow(
                        visible ? "校园网自动填表测试" : "校园网自动认证",
                        url,
                        "正在自动填表…",
                        visible);
                    _hiddenWin = win;
                    win.Show();
                    if (visible) win.Activate();
                    var env = await GetWebViewEnvAsync();
                    await wv.EnsureCoreWebView2Async(env);
                    wv.CoreWebView2.WebMessageReceived += (_, e) =>
                    {
                        try
                        {
                            var p = JsonSerializer.Deserialize<CapturePayload>(e.TryGetWebMessageAsString());
                            if (p == null) return;
                            if (p.kind == "submitted")
                            {
                                submittedTcs.TrySetResult(true);
                            }
                            else if (p.kind == "learn" && !string.IsNullOrWhiteSpace(p.httpUrl))
                            {
                                learned = p;
                            }
                            else if (p.kind == "log" && !string.IsNullOrWhiteSpace(p.logMsg))
                            {
                                Log?.Invoke("校园网认证[页面]：" + p.logMsg);
                            }
                        }
                        catch { }
                    };
                    await wv.CoreWebView2.AddScriptToExecuteOnDocumentCreatedAsync(js);
                    wv.CoreWebView2.Navigate(url);
                    readyTcs.TrySetResult(null);
                }
                catch (Exception ex)
                {
                    readyTcs.TrySetResult("创建 WebView2 失败（请确认已安装 Edge WebView2 运行时）：" + ex.Message);
                }
            }));

            string initErr = await readyTcs.Task;
            if (initErr != null) return (false, initErr);

            var deadline = DateTime.UtcNow.AddSeconds(15);
            try { await Task.WhenAny(submittedTcs.Task, Task.Delay(600, ct)); }
            catch { return (false, "已取消"); }
            while (DateTime.UtcNow < deadline && !ct.IsCancellationRequested)
            {
                if (!manual && !StillOnCampus(cfg)) return (false, "已切换到其他网络，取消本次认证");
                if (await CheckWanAsync(ifIndex, 450))
                {
                    if (learned != null) ApplyLearnedHttp(learned);
                    return (true, "公网已连通");
                }
                int waitMs = submittedTcs.Task.IsCompleted ? 200 : 450;
                try { await Task.Delay(waitMs, ct); } catch { return (false, "已取消"); }
            }
            return (false, visible
                ? "15 秒内公网未连通，已保留测试窗口供你查看原因"
                : "已提交表单但公网仍未连通（请点“可视化测试”查看页面情况，或检查日志）");
        }

        // ---------------- 模式 B：HTTP 直连认证 ----------------

        async Task<(bool, string)> RunHttpAuthAsync(CampusAuthConfig cfg, int ifIndex, CancellationToken ct)
        {
            var (ip, mac) = GetIfaceIpMac(ifIndex);
            string url = NormalizeUrl(ExpandTemplate(cfg.HttpUrl, cfg, ip, mac));
            string body = ExpandTemplate(cfg.HttpBody, cfg, ip, mac);
            string headers = ExpandTemplate(cfg.HttpHeaders, cfg, ip, mac);
            var method = string.Equals(cfg.HttpMethod, "GET", StringComparison.OrdinalIgnoreCase) ? HttpMethod.Get : HttpMethod.Post;

            using var req = new HttpRequestMessage(method, url);
            req.Headers.TryAddWithoutValidation("User-Agent", "WifiPriority/1.3");
            foreach (var rawLine in (headers ?? "").Split(new[] { '\r', '\n' }, StringSplitOptions.RemoveEmptyEntries))
            {
                int idx = rawLine.IndexOf(':');
                if (idx > 0)
                {
                    string k = rawLine.Substring(0, idx).Trim();
                    string v = rawLine.Substring(idx + 1).Trim();
                    if (!k.Equals("Content-Type", StringComparison.OrdinalIgnoreCase))
                        req.Headers.TryAddWithoutValidation(k, v);
                }
            }
            if (method == HttpMethod.Post)
            {
                string ctHeader = string.IsNullOrWhiteSpace(cfg.HttpContentType) ? "application/x-www-form-urlencoded" : cfg.HttpContentType.Trim();
                int semi = ctHeader.IndexOf(';');
                if (semi > 0) ctHeader = ctHeader.Substring(0, semi).Trim();
                req.Content = new StringContent(body ?? "", Encoding.UTF8, ctHeader);
            }

            HttpResponseMessage resp;
            try { resp = await FastHttp.SendAsync(req, HttpCompletionOption.ResponseContentRead, ct); }
            catch (Exception ex) { return (false, "请求失败：" + ex.Message); }

            int code;
            string respText = "";
            using (resp)
            {
                code = (int)resp.StatusCode;
                try { respText = await resp.Content.ReadAsStringAsync(); } catch { }
            }
            if (code < 200 || code >= 400) return (false, $"认证接口返回 HTTP {code}");

            string kw = (cfg.HttpSuccessKeyword ?? "").Trim();
            if (kw.Length > 0 && respText.Contains(kw, StringComparison.Ordinal))
                return (true, $"HTTP {code}，匹配关键字“{kw}”");

            // 0 ms 立即首检 + 200 ms 复检（350 ms 超时）：成功时毫秒级放行，若接口失效则 <= 0.9 秒快速回退至 WebView2
            foreach (int delayMs in new[] { 0, 200 })
            {
                if (ct.IsCancellationRequested) break;
                if (delayMs > 0)
                {
                    try { await Task.Delay(delayMs, ct); } catch { break; }
                }
                if (await CheckWanAsync(ifIndex, 350)) return (true, $"HTTP {code}，公网已连通");
            }
            return (false, kw.Length > 0 ? $"HTTP {code}，响应未包含“{kw}”且公网仍不通" : $"HTTP {code}，公网仍未连通");
        }

        // ---------------- 内置浏览器登录并自动抓取凭证 ----------------

        public void OpenCaptureWindow(string urlOverride)
        {
            var cfg = _s.CampusAuth?.Clone() ?? new CampusAuthConfig();
            string rawUrl = !string.IsNullOrWhiteSpace(urlOverride)
                ? urlOverride.Trim()
                : (!string.IsNullOrWhiteSpace(cfg.PortalUrl) ? cfg.PortalUrl.Trim() : DefaultProbeUrl);
            string url = NormalizeUrl(rawUrl);

            EmitStatus("capturing", "请在弹出的窗口中输入认证链接并登录，系统将自动抓取凭证…", 0);
            Log?.Invoke($"校园网认证：已打开内置登录抓取窗口（{url}）");

            Application.Current?.Dispatcher.BeginInvoke(new Action(async () =>
            {
                try
                {
                    try { _captureWin?.Close(); } catch { }
                    var (win, wv, tip) = CreateBrowserWindow(
                        "校园网登录 — 登录成功后自动抓取凭证",
                        url,
                        "输入网址或直接登录，自动抓取凭证",
                        visible: true);
                    _captureWin = win;
                    bool capturedAny = false;
                    var cts = new CancellationTokenSource();
                    win.Closed += (_, __) => { try { cts.Cancel(); } catch { } _captureWin = null; };
                    win.Show();
                    win.Activate();

                    var env = await GetWebViewEnvAsync();
                    await wv.EnsureCoreWebView2Async(env);
                    wv.CoreWebView2.WebMessageReceived += (_, e) =>
                    {
                        try
                        {
                            string json = e.TryGetWebMessageAsString();
                            if (ApplyCapturedJson(json))
                            {
                                capturedAny = true;
                                tip.Text = "已抓取凭证！";
                                tip.Foreground = new SolidColorBrush(Color.FromRgb(61, 220, 151));
                                _ = Task.Run(async () =>
                                {
                                    int ifIdx = GetCurrentIfIndex();
                                    for (int i = 0; i < 8 && !cts.IsCancellationRequested; i++)
                                    {
                                        await Task.Delay(900, cts.Token);
                                        if (capturedAny && await CheckWanAsync(ifIdx))
                                        {
                                            Log?.Invoke("校园网认证：检测到已联网，自动关闭抓取窗口");
                                            Application.Current?.Dispatcher.BeginInvoke(new Action(() =>
                                            {
                                                try { win.Close(); } catch { }
                                            }));
                                            break;
                                        }
                                    }
                                });
                            }
                        }
                        catch { }
                    };
                    await wv.CoreWebView2.AddScriptToExecuteOnDocumentCreatedAsync(BuildCaptureJs(cfg.Username, cfg.Password));
                    wv.CoreWebView2.Navigate(url);
                }
                catch (Exception ex)
                {
                    string msg = "打开内置登录窗口失败（请确认已安装 Edge WebView2 运行时）：" + ex.Message;
                    EmitStatus("failed", msg, 0);
                    Log?.Invoke("校园网认证：" + msg);
                }
            }));
        }

        public void OpenPortalWindow()
        {
            var cfg = _s.CampusAuth?.Clone() ?? new CampusAuthConfig();
            string url = NormalizeUrl(string.IsNullOrWhiteSpace(cfg.PortalUrl) ? DefaultProbeUrl : cfg.PortalUrl);
            Application.Current?.Dispatcher.BeginInvoke(new Action(async () =>
            {
                try
                {
                    var (win, wv, _) = CreateBrowserWindow("校园网认证页面", url, "可在顶部输入网址或点“设为认证链接”", visible: true);
                    win.Show();
                    win.Activate();
                    var env = await GetWebViewEnvAsync();
                    await wv.EnsureCoreWebView2Async(env);
                    wv.CoreWebView2.Navigate(url);
                }
                catch (Exception ex)
                {
                    Log?.Invoke("校园网认证：打开认证页失败：" + ex.Message);
                }
            }));
        }

        class CapturePayload
        {
            public string kind { get; set; }
            public string logMsg { get; set; }
            public string portalUrl { get; set; }
            public string username { get; set; }
            public string password { get; set; }
            public string userSelector { get; set; }
            public string passSelector { get; set; }
            public string submitSelector { get; set; }
            public string httpUrl { get; set; }
            public string httpMethod { get; set; }
            public string httpContentType { get; set; }
            public string httpHeaders { get; set; }
            public string httpBody { get; set; }
        }

        static bool IsProbeUrl(string u)
        {
            string low = (u ?? "").ToLowerInvariant();
            return low.Contains("msftconnecttest.com") || low.Contains("msftncsi.com") || low.Contains("generate_204");
        }

        bool ApplyCapturedJson(string json)
        {
            var p = JsonSerializer.Deserialize<CapturePayload>(json);
            if (p == null) return false;
            if (p.kind == "log")
            {
                if (!string.IsNullOrWhiteSpace(p.logMsg)) Log?.Invoke("校园网认证[页面]：" + p.logMsg);
                return false;
            }
            var (ip, _) = GetIfaceIpMac(GetCurrentIfIndex());
            var c = _s.CampusAuth ?? (_s.CampusAuth = new CampusAuthConfig());
            bool updated = false;
            var parts = new System.Collections.Generic.List<string>();

            if (!string.IsNullOrWhiteSpace(p.portalUrl)
                && p.portalUrl.StartsWith("http", StringComparison.OrdinalIgnoreCase)
                && !IsProbeUrl(p.portalUrl)
                && !string.Equals(c.PortalUrl, p.portalUrl.Trim(), StringComparison.Ordinal))
            {
                c.PortalUrl = p.portalUrl.Trim();
                updated = true;
            }
            if (!string.IsNullOrWhiteSpace(p.username))
            {
                c.Username = p.username.Trim();
                parts.Add("账号 " + c.Username);
                updated = true;
            }
            if (!string.IsNullOrEmpty(p.password))
            {
                c.Password = p.password;
                parts.Add("密码已加密保存");
                updated = true;
            }
            if (!string.IsNullOrWhiteSpace(p.userSelector)) { c.UserSelector = p.userSelector.Trim(); updated = true; }
            if (!string.IsNullOrWhiteSpace(p.passSelector)) { c.PassSelector = p.passSelector.Trim(); updated = true; }
            if (!string.IsNullOrWhiteSpace(p.submitSelector)) { c.SubmitSelector = p.submitSelector.Trim(); updated = true; }
            if (!string.IsNullOrWhiteSpace(p.httpUrl) && p.httpUrl.StartsWith("http", StringComparison.OrdinalIgnoreCase))
            {
                c.HttpUrl = Parameterize(p.httpUrl.Trim(), c.Username, c.Password, ip);
                if (!string.IsNullOrWhiteSpace(p.httpMethod))
                    c.HttpMethod = p.httpMethod.Equals("GET", StringComparison.OrdinalIgnoreCase) ? "GET" : "POST";
                if (!string.IsNullOrWhiteSpace(p.httpContentType)) c.HttpContentType = p.httpContentType.Trim();
                if (!string.IsNullOrWhiteSpace(p.httpHeaders)) c.HttpHeaders = p.httpHeaders.Trim();
                if (p.httpBody != null) c.HttpBody = Parameterize(p.httpBody, c.Username, c.Password, ip);
                parts.Add($"请求模板 {c.HttpMethod} {c.HttpUrl}（后续将自动启用毫秒级 HTTP 极速直连）");
                updated = true;
            }
            if (string.IsNullOrWhiteSpace(c.Ssid))
            {
                var cur = GetCurrentLink?.Invoke();
                if (cur != null && !string.IsNullOrWhiteSpace(cur.Ssid)) c.Ssid = cur.Ssid;
            }
            c.Sanitize();

            if (updated)
            {
                SettingsStore.Save(_s);
                string msg = "已自动抓取凭证：" + (parts.Count > 0 ? string.Join("，", parts) : "已更新认证页地址与表单信息");
                EmitStatus("ok", msg, 0);
                Log?.Invoke("校园网认证：" + msg);
                SettingsCaptured?.Invoke();
            }
            return updated;
        }

        void ApplyLearnedHttp(CapturePayload p)
        {
            if (p == null || string.IsNullOrWhiteSpace(p.httpUrl) || !p.httpUrl.StartsWith("http", StringComparison.OrdinalIgnoreCase))
                return;
            var (ip, _) = GetIfaceIpMac(GetCurrentIfIndex());
            var c = _s.CampusAuth ?? (_s.CampusAuth = new CampusAuthConfig());
            c.HttpUrl = Parameterize(p.httpUrl.Trim(), c.Username, c.Password, ip);
            if (!string.IsNullOrWhiteSpace(p.httpMethod))
                c.HttpMethod = p.httpMethod.Equals("GET", StringComparison.OrdinalIgnoreCase) ? "GET" : "POST";
            if (!string.IsNullOrWhiteSpace(p.httpContentType)) c.HttpContentType = p.httpContentType.Trim();
            if (!string.IsNullOrWhiteSpace(p.httpHeaders)) c.HttpHeaders = p.httpHeaders.Trim();
            if (p.httpBody != null) c.HttpBody = Parameterize(p.httpBody, c.Username, c.Password, ip);
            c.Sanitize();
            SettingsStore.Save(_s);
            Log?.Invoke($"校园网认证：已自动学习认证接口（{c.HttpMethod} {c.HttpUrl}），下次将自动启用毫秒级 HTTP 极速直连");
            SettingsCaptured?.Invoke();
        }

        // ---------------- 工具函数 ----------------

        bool StillOnCampus(CampusAuthConfig cfg)
        {
            var cur = GetCurrentLink?.Invoke();
            return cur != null && cfg.MatchesSsid(cur.Ssid);
        }

        int GetCurrentIfIndex()
        {
            try
            {
                var cur = GetCurrentLink?.Invoke();
                if (cur == null) return 0;
                string id = cur.IfGuid.ToString("B");
                var ni = NetworkInterface.GetAllNetworkInterfaces()
                    .FirstOrDefault(n => string.Equals(n.Id, id, StringComparison.OrdinalIgnoreCase));
                return ni?.GetIPProperties().GetIPv4Properties()?.Index ?? 0;
            }
            catch { return 0; }
        }

        static (string Ip, string Mac) GetIfaceIpMac(int ifIndex)
        {
            if (ifIndex <= 0) return ("", "");
            try
            {
                foreach (var ni in NetworkInterface.GetAllNetworkInterfaces())
                {
                    var p = ni.GetIPProperties();
                    var v4 = p.GetIPv4Properties();
                    if (v4 != null && v4.Index == ifIndex)
                    {
                        string ip = p.UnicastAddresses
                            .FirstOrDefault(u => u.Address.AddressFamily == AddressFamily.InterNetwork)?.Address.ToString() ?? "";
                        byte[] bytes = ni.GetPhysicalAddress().GetAddressBytes();
                        string mac = string.Join(":", bytes.Select(b => b.ToString("x2")));
                        return (ip, mac);
                    }
                }
            }
            catch { }
            return ("", "");
        }

        static string NormalizeUrl(string raw)
        {
            string t = (raw ?? "").Trim();
            if (t.StartsWith("http://", StringComparison.OrdinalIgnoreCase) || t.StartsWith("https://", StringComparison.OrdinalIgnoreCase))
                return t;
            return "http://" + t;
        }

        static string ExpandTemplate(string tpl, CampusAuthConfig cfg, string ip, string mac)
        {
            if (string.IsNullOrEmpty(tpl)) return "";
            return tpl
                .Replace("{{user_url}}", Uri.EscapeDataString(cfg.Username ?? ""))
                .Replace("{{pass_url}}", Uri.EscapeDataString(cfg.Password ?? ""))
                .Replace("{{user}}", cfg.Username ?? "")
                .Replace("{{pass}}", cfg.Password ?? "")
                .Replace("{{ip}}", ip ?? "")
                .Replace("{{mac}}", mac ?? "");
        }

        static string Parameterize(string raw, string user, string pass, string ip)
        {
            string s = raw ?? "";
            if (!string.IsNullOrEmpty(pass))
            {
                string ep = Uri.EscapeDataString(pass);
                if (ep != pass) s = s.Replace(ep, "{{pass_url}}");
                s = s.Replace(pass, "{{pass}}");
            }
            if (!string.IsNullOrEmpty(user))
            {
                string eu = Uri.EscapeDataString(user);
                if (eu != user) s = s.Replace(eu, "{{user_url}}");
                s = s.Replace(user, "{{user}}");
            }
            if (!string.IsNullOrEmpty(ip)) s = s.Replace(ip, "{{ip}}");
            return s;
        }

        static readonly string[] WanTargets = { "223.5.5.5", "1.1.1.1", "114.114.114.114" };
        const int IpUnicastIf = 31;

        static async Task<bool> CheckWanAsync(int ifIndex, int timeoutMs = 900)
        {
            var tasks = WanTargets.Select(async t =>
            {
                using var s = new Socket(AddressFamily.InterNetwork, SocketType.Stream, ProtocolType.Tcp);
                using var cts = new CancellationTokenSource(timeoutMs);
                try
                {
                    if (ifIndex > 0)
                        s.SetSocketOption(SocketOptionLevel.IP, (SocketOptionName)IpUnicastIf, IPAddress.HostToNetworkOrder(ifIndex));
                    await s.ConnectAsync(IPAddress.Parse(t), 443, cts.Token);
                    return true;
                }
                catch { return false; }
            }).ToList();
            while (tasks.Count > 0)
            {
                var done = await Task.WhenAny(tasks);
                tasks.Remove(done);
                if (done.Result) return true;
            }
            return false;
        }

        static string JsStr(string s) => JsonSerializer.Serialize(s ?? "");

        static string BuildAutofillJs(CampusAuthConfig cfg) => $@"(function() {{
  if (window.__wpAutofillInit) return;
  window.__wpAutofillInit = true;
  const CFG = {{
    user: {JsStr(cfg.Username)},
    pass: {JsStr(cfg.Password)},
    isp: {JsStr(cfg.Isp)},
    uSel: {JsStr(cfg.UserSelector)},
    pSel: {JsStr(cfg.PassSelector)},
    sSel: {JsStr(cfg.SubmitSelector)}
  }};
  function postBack(obj) {{
    try {{
      if (window.chrome && window.chrome.webview)
        window.chrome.webview.postMessage(JSON.stringify(obj));
    }} catch (e) {{}}
  }}
  function logPage(msg) {{ postBack({{ kind: 'log', logMsg: msg }}); }}
  function toAbs(u) {{ try {{ return new URL(u, location.href).href; }} catch (e) {{ return String(u || ''); }} }}
  function looksLikeAuth(url, body) {{
    const s = (url + ' ' + body).toLowerCase();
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
  const origFetch = window.fetch ? window.fetch.bind(window) : null;
  if (origFetch) {{
    window.fetch = function(input, init) {{
      try {{
        const url = toAbs(typeof input === 'string' ? input : (input && input.url) || '');
        const method = ((init && init.method) || (input && input.method) || 'GET').toUpperCase();
        let body = '';
        if (init && init.body != null) body = typeof init.body === 'string' ? init.body : (init.body instanceof URLSearchParams ? init.body.toString() : '');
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
  XMLHttpRequest.prototype.open = function(m, u) {{ this.__wpM = (m || 'GET').toUpperCase(); this.__wpU = toAbs(u); this.__wpCt = ''; return origOpen.apply(this, arguments); }};
  XMLHttpRequest.prototype.setRequestHeader = function(k, v) {{ if (String(k).toLowerCase() === 'content-type') this.__wpCt = String(v); return origSetHdr.apply(this, arguments); }};
  XMLHttpRequest.prototype.send = function(body) {{
    try {{
      const bStr = typeof body === 'string' ? body : (body instanceof URLSearchParams ? body.toString() : '');
      if (looksLikeAuth(this.__wpU || '', bStr)) emitLearn(this.__wpU || '', this.__wpM || 'POST', this.__wpCt, bStr);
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
  HTMLFormElement.prototype.submit = function() {{ learnForm(this); return origFormSubmit.apply(this, arguments); }};
  const origAppend = Node.prototype.appendChild;
  Node.prototype.appendChild = function(node) {{
    try {{
      if (node && node.tagName === 'SCRIPT' && node.src && looksLikeAuth(node.src, '')) emitLearn(toAbs(node.src), 'GET', '', '');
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
    if (CFG.pSel) {{ const el = document.querySelector(CFG.pSel); if (el) return el; }}
    const all = Array.from(document.querySelectorAll('input[type=""password""]'));
    return all.find(isVisuallyShown) || all.find(isNotHidden) || all[0] || null;
  }}
  function findUser(passEl) {{
    if (CFG.uSel) {{ const el = document.querySelector(CFG.uSel); if (el) return el; }}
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
    for (const el of Array.from(document.querySelectorAll('label, input[type=""radio""], button, span, a, div'))) {{
      if (el.children.length > 2 || !isNotHidden(el)) continue;
      const txt = (el.textContent || el.value || '').trim().toLowerCase();
      if (txt && txt.length <= 20 && txt.includes(kw)) {{ clickEl(el); return; }}
    }}
  }}
  function checkAgreement() {{
    for (const cb of Array.from(document.querySelectorAll('input[type=""checkbox""]'))) {{
      if (cb.checked || !isNotHidden(cb)) continue;
      const label = (cb.parentElement && cb.parentElement.textContent) || '';
      if (/同意|协议|条款|agree|terms/i.test(label)) clickEl(cb);
    }}
  }}
  function findSubmit(passEl) {{
    if (CFG.sSel) {{ const el = document.querySelector(CFG.sSel); if (el) return el; }}
    const kw = /登录|登陆|认证|连接|上网|login|sign\s*in|connect|submit/i;
    const cands = Array.from(document.querySelectorAll('button, input[type=""submit""], input[type=""button""], a, div[onclick], span[onclick], [role=""button""]')).filter(isNotHidden);
    const vis = cands.filter(isVisuallyShown);
    const pool = vis.length > 0 ? vis : cands;
    const hit = pool.find(el => {{
      const txt = (el.textContent || el.value || el.id || el.name || el.className || '').trim();
      return txt.length <= 40 && kw.test(txt);
    }});
    if (hit) return hit;
    const sub = pool.find(el => el.type === 'submit');
    if (sub) return sub;
    if (passEl && passEl.form) return passEl.form.querySelector('button, input[type=""submit""], input[type=""button""]');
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
        if (btn) clickEl(btn);
        else {{
          pEl.dispatchEvent(new KeyboardEvent('keydown', {{ key: 'Enter', code: 'Enter', keyCode: 13, bubbles: true }}));
          if (pEl.form) {{ try {{ if (pEl.form.requestSubmit) pEl.form.requestSubmit(); else pEl.form.submit(); }} catch (e) {{}} }}
        }}
        postBack({{ kind: 'submitted' }});
      }}, 50);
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
}})();";

        static string BuildCaptureJs(string preUser, string prePass) => $@"(function() {{
  if (window.__wpCaptureInit) return;
  window.__wpCaptureInit = true;
  const PRE_USER = {JsStr(preUser)};
  const PRE_PASS = {JsStr(prePass)};
  const state = {{
    kind: 'capture',
    portalUrl: location.href,
    username: PRE_USER || '',
    password: PRE_PASS || '',
    userSelector: '', passSelector: '', submitSelector: '',
    httpUrl: '', httpMethod: '', httpContentType: '', httpHeaders: '', httpBody: ''
  }};
  function cssPath(el) {{
    if (!el || el.nodeType !== 1) return '';
    if (el.id) return '#' + CSS.escape(el.id);
    if (el.name) return el.tagName.toLowerCase() + '[name=""' + el.name.replace(/""/g, '\\""') + '""]';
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
  function report() {{
    state.portalUrl = location.href;
    if (!state.httpHeaders && location.href.startsWith('http')) state.httpHeaders = 'Referer: ' + location.href;
    try {{
      if (window.chrome && window.chrome.webview) window.chrome.webview.postMessage(JSON.stringify(state));
    }} catch (e) {{}}
  }}
  function scanInputs() {{
    const p = document.querySelector('input[type=""password""]');
    if (p) {{
      if (p.value) state.password = p.value;
      state.passSelector = cssPath(p);
      const all = Array.from(document.querySelectorAll('input')).filter(i => {{
        const t = (i.type || 'text').toLowerCase();
        return (t === 'text' || t === 'tel' || t === 'email' || t === '') && !i.disabled;
      }});
      const u = all.find(i => i.value) || all[0];
      if (u) {{ if (u.value) state.username = u.value; state.userSelector = cssPath(u); }}
    }}
  }}
  document.addEventListener('input', (e) => {{
    const el = e.target;
    if (!(el instanceof HTMLInputElement)) return;
    const t = (el.type || 'text').toLowerCase();
    if (t === 'password') {{ state.password = el.value; state.passSelector = cssPath(el); }}
    else if (t === 'text' || t === 'tel' || t === 'email' || t === '') {{ state.username = el.value; state.userSelector = cssPath(el); }}
  }}, true);
  document.addEventListener('click', (e) => {{
    const el = e.target && e.target.closest ? e.target.closest('button, input[type=""submit""], input[type=""button""], a, div[onclick], span[onclick], [role=""button""]') : null;
    if (!el) return;
    const txt = (el.textContent || el.value || '').trim();
    if (/登录|登陆|认证|连接|上网|login|sign|connect|submit/i.test(txt) || el.type === 'submit') {{
      state.submitSelector = cssPath(el);
      scanInputs();
      if (state.username || state.password) report();
    }}
  }}, true);
  function toAbs(u) {{ try {{ return new URL(u, location.href).href; }} catch (e) {{ return String(u || ''); }} }}
  function looksLikeAuth(url, body) {{
    const s = (url + ' ' + body).toLowerCase();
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
        if (init && init.body != null) body = typeof init.body === 'string' ? init.body : (init.body instanceof URLSearchParams ? init.body.toString() : '');
        if (looksLikeAuth(url, body)) {{
          scanInputs();
          state.httpUrl = url; state.httpMethod = method; state.httpBody = body;
          report();
        }}
      }} catch (e) {{}}
      return origFetch.apply(this, arguments);
    }};
  }}
  const origOpen = XMLHttpRequest.prototype.open;
  const origSend = XMLHttpRequest.prototype.send;
  const origSetHdr = XMLHttpRequest.prototype.setRequestHeader;
  XMLHttpRequest.prototype.open = function(m, u) {{ this.__wpM = (m || 'GET').toUpperCase(); this.__wpU = toAbs(u); this.__wpCt = ''; return origOpen.apply(this, arguments); }};
  XMLHttpRequest.prototype.setRequestHeader = function(k, v) {{ if (String(k).toLowerCase() === 'content-type') this.__wpCt = String(v); return origSetHdr.apply(this, arguments); }};
  XMLHttpRequest.prototype.send = function(body) {{
    try {{
      const bStr = typeof body === 'string' ? body : (body instanceof URLSearchParams ? body.toString() : '');
      if (looksLikeAuth(this.__wpU || '', bStr)) {{
        scanInputs();
        state.httpUrl = this.__wpU || ''; state.httpMethod = this.__wpM || 'POST'; state.httpBody = bStr;
        if (this.__wpCt) state.httpContentType = this.__wpCt;
        report();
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
      report();
    }} catch (e) {{}}
  }}
  document.addEventListener('submit', (e) => {{ if (e.target instanceof HTMLFormElement) captureForm(e.target); }}, true);
  const origFormSubmit = HTMLFormElement.prototype.submit;
  HTMLFormElement.prototype.submit = function() {{ captureForm(this); return origFormSubmit.apply(this, arguments); }};
  const origAppend = Node.prototype.appendChild;
  Node.prototype.appendChild = function(node) {{
    try {{
      if (node && node.tagName === 'SCRIPT' && node.src && looksLikeAuth(node.src, '')) {{
        scanInputs();
        state.httpUrl = toAbs(node.src); state.httpMethod = 'GET'; state.httpBody = '';
        report();
      }}
    }} catch (e) {{}}
    return origAppend.apply(this, arguments);
  }};
  function prefill() {{
    if (!PRE_USER && !PRE_PASS) return;
    const p = document.querySelector('input[type=""password""]');
    if (p && PRE_PASS && !p.value) {{ p.value = PRE_PASS; p.dispatchEvent(new Event('input', {{ bubbles: true }})); }}
    if (PRE_USER) {{
      const u = Array.from(document.querySelectorAll('input')).find(i => {{
        const t = (i.type || 'text').toLowerCase();
        return (t === 'text' || t === 'tel' || t === 'email' || t === '') && !i.disabled && !i.value;
      }});
      if (u) {{ u.value = PRE_USER; u.dispatchEvent(new Event('input', {{ bubbles: true }})); }}
    }}
  }}
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', () => setTimeout(prefill, 400));
  else setTimeout(prefill, 400);
}})();";
    }
}
